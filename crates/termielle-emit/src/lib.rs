//! Fail-open hook emitter for any agent CLI.
//!
//! Agent hooks invoke this process with a source word, an event name, a hook
//! document on stdin or the command line, and nothing else. The document is
//! reduced to a session identifier, one event line is sent over the app
//! pipe, and the neutral hook response is always written before exit. A missing
//! app, a malformed document, or a pipe failure never delays or breaks the
//! agent: those paths exit `0` after writing [`neutral_hook_output`]. Only a
//! broken installation (an invalid command line) exits `2`.
//!
//! The source word is any short lowercase identifier (`claude`, `codex`,
//! `opencode`, `agy`, ...), so a new agent CLI needs no emitter change: pick a
//! word and wire the eight event kinds up from `integrations/_template/`.
//!
//! Nothing from the hook document ever reaches the pipe or the log except the
//! session identifier: no prompts, assistant text, tool payloads, or paths.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use termielle_core::{
    EventKind, EventMessage, MAX_EVENT_BYTES, MAX_SESSION_ID_BYTES, PROTOCOL_VERSION, Source,
    encode_event_line,
};
use termielle_ipc::{EventClient, default_endpoint};

/// Hook documents are bounded by the same ceiling as wire events: anything an
/// agent could hand us that matters fits well inside 4 KiB, and a document
/// larger than the wire ceiling could never become a valid event anyway.
pub const MAX_HOOK_INPUT_BYTES: usize = MAX_EVENT_BYTES;

/// The app must never be able to stall an agent: if it has not answered in
/// this long, the emitter gives up and fails open.
const PIPE_TIMEOUT: Duration = Duration::from_millis(20);

/// The response every agent hook API parses. Written on every path, including
/// usage errors, so a broken installation still leaves the agent running.
pub const fn neutral_hook_output() -> &'static [u8] {
    b"{}\n"
}

/// Why a hook document could not be turned into an event.
///
/// Every variant is a fixed classification with no payload, so a failure can be
/// swallowed or logged without ever leaking what the agent was doing.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum EmitError {
    /// The document has none of the accepted session identifier keys.
    #[error("hook document carries no session identifier")]
    MissingSessionId,
    /// A present session identifier is empty, overlong, or contains control
    /// characters, so it cannot be carried on the wire.
    #[error("session identifier is invalid")]
    InvalidSessionId,
    /// The document exceeds the protocol ceiling.
    #[error("hook input exceeds {MAX_HOOK_INPUT_BYTES} bytes")]
    InputTooLarge,
    /// The document is empty, not JSON, or its session identifier is not a
    /// string. Kept as one classification: none of these cases is actionable.
    #[error("hook input is not usable JSON")]
    MalformedInput,
    /// The caller supplied a zero clock reading, which the protocol forbids.
    #[error("timestamp is zero")]
    InvalidTimestamp,
    /// The hook's stdin could not be read at all.
    #[error("could not read hook input")]
    ReadFailed,
}

/// Where the hook document comes from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputSource {
    Stdin,
    Argv,
}

/// The parsed, validated command line.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EmitArgs {
    pub source: Source,
    pub event: EventKind,
    pub input: InputSource,
    pub pipe: Option<String>,
    pub document: Option<String>,
}

/// A command line that cannot be an installed hook. These are the only errors
/// that exit `2`: they mean the installation itself is wrong.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum UsageError {
    #[error("unknown flag")]
    UnknownFlag,
    #[error("a required flag is missing")]
    MissingFlag,
    #[error("a flag has an unknown value")]
    UnknownValue,
    #[error("a flag is missing its value")]
    MissingValue,
    #[error("a flag was given more than once")]
    RepeatedFlag,
    #[error("a JSON document was given without --input argv")]
    UnexpectedPositional,
    #[error("an argument is not valid UTF-8")]
    NonUtf8,
}

/// Reduces a hook document to the only information it may contribute: the
/// session identifier. Everything else in the document is ignored, and the
/// event kind comes from the command line, never from the document, so a newer
/// or hostile hook payload cannot steer the app into a state the installed
/// hook did not ask for.
pub fn normalize_hook_event(
    source: Source,
    event: EventKind,
    input: &[u8],
    now_ms: u64,
) -> Result<EventMessage, EmitError> {
    if input.len() > MAX_HOOK_INPUT_BYTES {
        return Err(EmitError::InputTooLarge);
    }
    if input.is_empty() {
        return Err(EmitError::MalformedInput);
    }

    let value: serde_json::Value =
        serde_json::from_slice(input).map_err(|_| EmitError::MalformedInput)?;

    // The clock check precedes session extraction so a zero reading is always
    // reported as the clock error, never masked by a document problem.
    if now_ms == 0 {
        return Err(EmitError::InvalidTimestamp);
    }

    let session_id = session_id_from_document(&value)?;

    Ok(EventMessage {
        version: PROTOCOL_VERSION,
        source,
        session_id,
        event,
        timestamp_ms: now_ms,
    })
}

/// Extracts the session identifier from whatever key the agent uses. The
/// preference order is: `session_id` (Claude Code, agy base input), then its
/// camelCase spellings (`sessionID` opencode, `sessionId`), then Codex's
/// thread identifiers (`thread-id`, then older spellings), then Antigravity's
/// conversation identifier (`conversation_id`, `conversationId`). A present
/// identifier must be a string and pass the wire validation; anything else is
/// unusable.
fn session_id_from_document(value: &serde_json::Value) -> Result<String, EmitError> {
    for key in [
        "session_id",
        "sessionID",
        "sessionId",
        "thread-id",
        "thread_id",
        "threadId",
        "conversation_id",
        "conversationId",
    ] {
        let Some(found) = value.get(key) else {
            continue;
        };
        let text = found.as_str().ok_or(EmitError::MalformedInput)?;
        if text.is_empty()
            || text.len() > MAX_SESSION_ID_BYTES
            || text.chars().any(char::is_control)
        {
            return Err(EmitError::InvalidSessionId);
        }
        return Ok(text.to_owned());
    }
    Err(EmitError::MissingSessionId)
}

/// Reads the hook document, stopping at the ceiling so an oversized document is
/// classified without being pulled into memory.
///
/// Reading one byte past the ceiling is deliberate: `refuses_to_read_past_the_ceiling`
/// needs that byte to tell "exactly at the limit" from "larger than the limit",
/// and agent hooks always close stdin, so the extra read returns EOF promptly.
pub fn read_bounded(source: &mut impl Read) -> Result<Vec<u8>, EmitError> {
    let mut buffer = Vec::with_capacity(MAX_HOOK_INPUT_BYTES);
    let mut chunk = [0u8; 1024];

    loop {
        let read = source.read(&mut chunk).map_err(|_| EmitError::ReadFailed)?;
        if read == 0 {
            break;
        }
        if buffer.len() + read > MAX_HOOK_INPUT_BYTES {
            return Err(EmitError::InputTooLarge);
        }
        buffer.extend_from_slice(&chunk[..read]);
    }

    Ok(buffer)
}

/// Parses the documented flag grammar, validated at the end so the positional
/// JSON document is accepted in any position alongside `--input argv`.
pub fn parse_args(args: Vec<OsString>) -> Result<EmitArgs, UsageError> {
    let mut source = None;
    let mut event = None;
    let mut input = None;
    let mut pipe = None;
    let mut document = None;

    let mut position = args.iter();
    while let Some(raw) = position.next() {
        let Some(arg) = raw.to_str() else {
            return Err(UsageError::NonUtf8);
        };

        let Some(flag) = arg.strip_prefix("--") else {
            if document.is_some() {
                return Err(UsageError::UnexpectedPositional);
            }
            document = Some(arg.to_owned());
            continue;
        };

        // The flag name is judged before its value, so an unknown flag is
        // reported even when nothing follows it.
        let value = match flag {
            "source" | "event" | "input" | "pipe" => {
                position.next().ok_or(UsageError::MissingValue)?
            }
            _ => return Err(UsageError::UnknownFlag),
        };
        let value = value.to_str().ok_or(UsageError::NonUtf8)?;

        match flag {
            "source" => {
                if source.is_some() {
                    return Err(UsageError::RepeatedFlag);
                }
                // Any valid source word is accepted, so wiring up a new agent
                // CLI never requires an emitter change. A malformed word is an
                // unknown value: the installation, not the agent, is wrong.
                source = Some(Source::parse(value).map_err(|_| UsageError::UnknownValue)?);
            }
            "event" => {
                if event.is_some() {
                    return Err(UsageError::RepeatedFlag);
                }
                event = Some(match value {
                    "session_started" => EventKind::SessionStarted,
                    "prompt_submitted" => EventKind::PromptSubmitted,
                    "thinking_started" => EventKind::ThinkingStarted,
                    "thinking_ended" => EventKind::ThinkingEnded,
                    "needs_input" => EventKind::NeedsInput,
                    "turn_completed" => EventKind::TurnCompleted,
                    "turn_failed" => EventKind::TurnFailed,
                    "session_ended" => EventKind::SessionEnded,
                    _ => return Err(UsageError::UnknownValue),
                });
            }
            "input" => {
                if input.is_some() {
                    return Err(UsageError::RepeatedFlag);
                }
                input = Some(match value {
                    "stdin" => InputSource::Stdin,
                    "argv" => InputSource::Argv,
                    _ => return Err(UsageError::UnknownValue),
                });
            }
            "pipe" => {
                if pipe.is_some() {
                    return Err(UsageError::RepeatedFlag);
                }
                pipe = Some(value.to_owned());
            }
            _ => unreachable!("flag membership checked above"),
        }
    }

    let source = source.ok_or(UsageError::MissingFlag)?;
    let event = event.ok_or(UsageError::MissingFlag)?;
    let input = input.ok_or(UsageError::MissingFlag)?;
    if document.is_some() && input != InputSource::Argv {
        return Err(UsageError::UnexpectedPositional);
    }

    Ok(EmitArgs {
        source,
        event,
        input,
        pipe,
        document,
    })
}

/// Executes one emitter run against in-memory IO, returning the process exit
/// code. The neutral hook response is written first so every path below leaves
/// the agent with a parsable hook output.
pub fn run(args: Vec<OsString>, stdin: &mut impl Read, stdout: &mut impl Write) -> i32 {
    if stdout.write_all(neutral_hook_output()).is_err() {
        return 0;
    }

    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        // A misinstalled hook is the one failure the agent should hear about.
        Err(_) => return 2,
    };

    let document: &[u8];
    let stdin_buffer: Vec<u8>;
    match parsed.input {
        InputSource::Argv => {
            // An argv hook that fired without its document is an unusable hook,
            // not a broken installation: fail open like any other bad document.
            let Some(value) = parsed.document.as_deref() else {
                return 0;
            };
            document = value.as_bytes();
        }
        InputSource::Stdin => match read_bounded(stdin) {
            Ok(bytes) => {
                stdin_buffer = bytes;
                document = &stdin_buffer;
            }
            Err(_) => return 0,
        },
    }

    let event = match normalize_hook_event(parsed.source, parsed.event, document, now_ms()) {
        Ok(event) => event,
        Err(_) => return 0,
    };
    let line = match encode_event_line(&event) {
        Ok(line) => line,
        Err(_) => return 0,
    };

    let default = default_endpoint();
    let pipe = parsed.pipe.as_deref().unwrap_or(&default);
    let client = EventClient::new(pipe, PIPE_TIMEOUT);
    // A missing app, a timeout, and every other pipe failure are all
    // fail-open outcomes: the agent must never wait on or break over the pet.
    let _ = client.send(&line);
    0
}

/// Milliseconds since the Unix epoch, or a nonzero stand-in when the clock is
/// unusable, so a normalized event always satisfies the protocol's nonzero
/// timestamp rule.
fn now_ms() -> u64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis() as u64,
        Err(_) => 1,
    }
}
