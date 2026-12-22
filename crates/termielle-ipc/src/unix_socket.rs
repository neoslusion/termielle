//! Byte-stream Unix-domain socket client and server.
//!
//! This backend mirrors the Windows named-pipe contract exactly: one
//! connection carries one newline-terminated event line and is then torn down.
//! Where Windows expresses "current user only" through a DACL, Unix expresses
//! it through an owner-only socket mode, and where Windows reclaims nothing
//! (pipe names vanish with the last handle), Unix reclaims a crashed app's
//! leftover socket file at bind time — and only when no live listener answers
//! on it, so a squatter's live socket is never stolen.
//!
//! A stalled or hostile writer can occupy the single accept loop, exactly as
//! it can occupy the Windows server's current pipe instance; local writes are
//! buffered by the kernel, so a wedged app still cannot stall an agent.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use termielle_core::MAX_EVENT_BYTES;

use crate::IpcError;

/// How long a client pauses before retrying while the server is between
/// connections. Short enough to be invisible against a 20 ms budget, long
/// enough not to spin a core.
const RETRY_INTERVAL: Duration = Duration::from_millis(1);

/// Stand-in deadline for a timeout so large that `Instant + timeout` would
/// overflow. Effectively "never expires", which is the honest reading of such a
/// budget and, crucially, is not a panic: the emitter's fail-open contract
/// forbids taking down the agent over a bad configuration value.
const FAR_FUTURE: Duration = Duration::from_secs(60 * 60 * 24);

/// One byte past the ceiling, so an overlong line is detected rather than
/// silently truncated at the limit.
const READ_CEILING: usize = MAX_EVENT_BYTES + 1;

/// Owner-only socket mode: the app's event stream is user-scoped, the
/// socket-path analogue of the Windows owner-only DACL.
const SOCKET_MODE: u32 = 0o600;

/// Sends a single event line to a listening app.
///
/// The client never blocks longer than its timeout and never waits for the
/// reader to consume the bytes, so a wedged app cannot stall an agent.
pub struct EventClient {
    endpoint: String,
    timeout: Duration,
}

impl EventClient {
    pub fn new(endpoint: &str, timeout: Duration) -> Self {
        Self {
            endpoint: endpoint.to_owned(),
            timeout,
        }
    }

    /// Delivers `line` over one connection, then closes it.
    ///
    /// Returns [`IpcError::NotFound`] when no app is listening, which
    /// callers treat as a fail-open success.
    pub fn send(&self, line: &[u8]) -> Result<(), IpcError> {
        // Checked before any syscall, so an oversized line is rejected the
        // same way whether or not an app happens to be running.
        if line.len() > MAX_EVENT_BYTES {
            return Err(IpcError::TooLarge);
        }

        let mut stream = self.open()?;
        stream.write_all(line).map_err(|error| os_error(&error))?;

        // No explicit shutdown: dropping the stream closes the write end, and
        // the server sees EOF once it has consumed the bytes — the same
        // delivery model as the Windows pipe.
        Ok(())
    }

    /// Connects to the endpoint, retrying while the server is between
    /// connections and never exceeding the caller's budget.
    fn open(&self) -> Result<UnixStream, IpcError> {
        let now = Instant::now();
        // A `Duration` large enough to overflow the clock would panic here, and
        // an emitter that panics is exactly what the fail-open contract rules
        // out. Such a budget means "wait indefinitely", so a far-future deadline
        // is the faithful substitute.
        let deadline = now
            .checked_add(self.timeout)
            .unwrap_or_else(|| now + FAR_FUTURE);

        loop {
            let expired = deadline.saturating_duration_since(Instant::now()).is_zero();

            match UnixStream::connect(&self.endpoint) {
                Ok(stream) => return Ok(stream),
                // A missing or dead socket file: the app is between
                // connections or not running at all. Yield rather than spin,
                // and keep retrying only within the budget.
                Err(error) if is_absent(&error) && !expired => {
                    std::thread::sleep(RETRY_INTERVAL);
                }
                Err(error) => return Err(classify_connect(&error)),
            }
        }
    }
}

/// Whether the connect failure means "nothing is listening": the socket file
/// is gone, or it is a stale leftover of a crashed app.
fn is_absent(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

/// Classifies a connect failure for the caller. Absent endpoints are
/// [`IpcError::NotFound`], the same fail-open signal the Windows backend
/// produces for `ERROR_FILE_NOT_FOUND`; everything else carries its errno.
fn classify_connect(error: &std::io::Error) -> IpcError {
    if is_absent(error) {
        IpcError::NotFound
    } else {
        os_error(error)
    }
}

/// Listens for single-event connections on an owner-only socket.
pub struct EventServer {
    listener: UnixListener,
    /// The bound socket file. A Unix socket does not vanish with its handle
    /// the way a named pipe does, so `Drop` removes it after a clean exit;
    /// `bind` reclaims the leftover of a crashed app.
    endpoint: PathBuf,
}

impl EventServer {
    /// Claims `endpoint` and prepares to listen on it.
    ///
    /// The claim mirrors the Windows `FILE_FLAG_FIRST_PIPE_INSTANCE` contract:
    /// a name some live process already holds must fail here rather than let
    /// both processes receive events. The liveness check is a connect attempt
    /// — a live listener answers into its backlog, a crashed app's leftover
    /// file refuses. Only the dead file is unlinked and reclaimed.
    pub fn bind(endpoint: &str) -> Result<Self, IpcError> {
        let path = Path::new(endpoint);

        match fs::symlink_metadata(path) {
            Ok(_) => match UnixStream::connect(endpoint) {
                Ok(_) => return Err(IpcError::PipeNameOwned),
                Err(_) => {
                    // Stale leftover: reclaim it, then bind below.
                    let _ = fs::remove_file(path);
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(os_error(&error)),
        }

        let listener = UnixListener::bind(path).map_err(|error| os_error(&error))?;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(SOCKET_MODE));
        Ok(Self {
            listener,
            endpoint: path.to_path_buf(),
        })
    }

    /// Accepts one connection and returns the bytes it carried.
    ///
    /// The returned buffer is the line exactly as sent, including its trailing
    /// newline when the writer supplied one. Anything longer than
    /// [`MAX_EVENT_BYTES`] is rejected as [`IpcError::TooLarge`] without being
    /// returned to the caller. A connection that closes without writing a byte
    /// is a ghost: it is discarded and the server keeps listening, mirroring
    /// the Windows backend's `ERROR_NO_DATA` recovery.
    pub fn receive_one(&self) -> Result<Vec<u8>, IpcError> {
        loop {
            let (mut stream, _) = self.listener.accept().map_err(|error| os_error(&error))?;
            let line = read_line(&mut stream)?;
            if line.is_empty() {
                // The client connected and closed before writing; the kernel
                // never delivered anything, so there is nothing to report.
                continue;
            }
            return Ok(line);
        }
    }
}

impl Drop for EventServer {
    fn drop(&mut self) {
        // Only removes the file if it still exists; `bind`'s liveness check
        // prevents this from ever racing a live squatter, and a clean exit is
        // the common case where the file is ours.
        let _ = fs::remove_file(&self.endpoint);
    }
}

/// Reads until a newline, EOF, or one byte past the protocol ceiling.
fn read_line(stream: &mut UnixStream) -> Result<Vec<u8>, IpcError> {
    let mut line: Vec<u8> = Vec::with_capacity(READ_CEILING);
    let mut chunk = [0u8; 256];

    loop {
        let read = stream.read(&mut chunk).map_err(|error| os_error(&error))?;

        if read == 0 {
            break;
        }

        let received = &chunk[..read];
        let boundary = received
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|index| index + 1);

        // Bytes after the newline belong to no message on a one-event-per-
        // connection socket, so they are dropped rather than merged into it.
        line.extend_from_slice(&received[..boundary.unwrap_or(received.len())]);

        if line.len() > MAX_EVENT_BYTES {
            return Err(IpcError::TooLarge);
        }

        if boundary.is_some() {
            break;
        }
    }

    Ok(line)
}

/// Carries the raw errno, falling back to a nonzero code when the OS failed
/// to record one.
fn os_error(error: &std::io::Error) -> IpcError {
    IpcError::Os(error.raw_os_error().unwrap_or(1) as u32)
}
