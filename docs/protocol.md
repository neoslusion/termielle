# Event protocol

**Version 1.** This is the contract between an agent integration, which sends
events, and the Termielle app, which receives them. An integration must not rely
on anything this page doesn't promise. The app may change how it reads events
within these rules.

The code behind every rule is `crates/termielle-core/src/protocol.rs`. If the code
and this page disagree, the code is right and this page needs fixing.

## Sessions

A session is one run of an agent in one terminal. An integration names its
sessions and maps the agent's own lifecycle moments onto the eight events below.
The app tracks every session it hears about and shows the busiest one.

Events carry no content. An event says which session it's about and what just
happened, nothing more: no prompts, replies, tool data or paths. The emitter
enforces this by taking only the session ID from the hook's input.

## Transport

- **One event per connection.** Each event opens a connection, sends one line and
  closes. There's no stream and no reply.
- **One line, at most 4096 bytes** (`MAX_EVENT_BYTES`). The line is a single JSON
  object ending in a newline. A longer line is dropped.
- **Endpoints.** On Windows, the named pipe `\\.\pipe\termielle-v1`. On Unix, a
  per-user socket under `$XDG_RUNTIME_DIR`, or under the user's data folder if
  that isn't set. Only the owning user can connect. `--pipe <name>` on both the
  app and the emitter picks a different endpoint.
- **Never blocks the agent.** The emitter gives up after 20 ms. A missing, stuck
  or busy app isn't an error: the emitter still prints `{}` and exits 0.
- **Session IDs** are non-empty strings of at most 128 bytes
  (`MAX_SESSION_ID_BYTES`), with no control characters. Use any stable ID your
  agent provides.

## Message

```json
{
  "version": 1,
  "source": "claude",
  "session_id": "abc123",
  "event": "prompt_submitted",
  "timestamp_ms": 1750000000000
}
```

| Field | Type | Rules |
| --- | --- | --- |
| `version` | integer | Must be `1`. The app rejects any other version and reports it as unsupported. |
| `source` | string | A short lowercase agent name matching `[a-z0-9_-]+`, at most 32 bytes. `claude`, `codex`, `opencode` and `agy` are common, but any valid name works. The app only uses it to keep agents' sessions apart. An invalid name is rejected. |
| `session_id` | string | See the rules above. Sessions are keyed on `(source, session_id)`. |
| `event` | string | One of the eight events below. |
| `timestamp_ms` | integer | Unix time in milliseconds, not zero. The app ignores events more than four hours old or more than 60 seconds in the future. That stops old journal lines and wrong clocks from keeping a session alive forever. |

Unknown fields are rejected, so a newer integration can't pass meaning to an older
app by accident.

## Events

| Event | Face | Meaning |
| --- | --- | --- |
| `session_started` | idle | A conversation began. |
| `prompt_submitted` | thinking, then working after one second | The user asked something. The one-second switch is a guess for agents that don't report reasoning. |
| `thinking_started` | thinking | The agent started a real reasoning step. The face stays on thinking until `thinking_ended`. |
| `thinking_ended` | working | Reasoning is done. The agent is writing or running tools. |
| `needs_input` | waiting | The agent is waiting on the user, for example a permission prompt. |
| `turn_completed` | ready, then idle | An answer is on screen. |
| `turn_failed` | idle (there is no artwork for it) | The turn ended in an error. |
| `session_ended` | gone | The conversation ended, and the app forgets it. |

### Rules the app relies on

- **Order.** The app drops an event that's older than the last one it accepted
  for that session, and drops exact duplicates. Don't reorder or invent timestamps.
- **Priority.** With several sessions busy, the one needing attention wins:
  needs_input, then failed, then ready, then thinking or working, then idle. A tie
  goes to the session that was active most recently.
- **Stale sessions.** A session stuck on thinking or working with no events for
  the busy-stall time decays to idle. That's 5 minutes by default and can be set
  from 1 to 60. You don't have to send `session_ended`.
- **No reasoning signal.** Claude Code and Codex only report `prompt_submitted`,
  so they rely on the one-second switch. agy only reports model calls
  (`PreInvocation` and `PostInvocation`). Its integration sends
  `thinking_started` and `thinking_ended` around each call, so model time shows
  as thinking and tool work as working. If your agent reports real reasoning
  steps, send those events.

## Versioning

`PROTOCOL_VERSION` goes up only when an old peer would misread a new one. That
includes a new event, a new field, a changed meaning or a new validation rule.
An app that receives a newer version rejects the line with code `100 + version`
and keeps running. A new `source` name doesn't change the version.

## Adding an agent

Start from `integrations/_template/`. You don't need to change the app or the
emitter. You choose a source name, map the events and ship the hooks.

1. **Pick a source name.** Use the agent's command name if you can, such as
   `claude`, `codex`, `opencode` or `agy`.
2. **Find the session ID.** Look for the stable per-conversation ID your agent
   gives its hooks. Claude Code uses `session_id` and Codex `thread-id`. opencode
   uses `sessionID`, and agy uses `session_id` or `conversationId`. The emitter
   already reads all of these.
3. **Map the events.** Decide which agent signal becomes which event. Pay most
   attention to reasoning and to waiting on the user.
4. **Emit.** Each hook runs `termielle-emit` with `--source`, `--event`, `--input`
   and the hook's input. The `--event` value must be the exact event name.
5. **Write down the gaps.** Note every approximation in the comment block at the
   top of your integration files, like the existing integrations do.
