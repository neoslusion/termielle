//! What the user's coding agents are doing, for the notch's character.
//!
//! The agents' hooks run `termielle-emit`, which sends one event per named
//! pipe connection (see `docs/protocol.md`).

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use termielle_core::{SessionReducer, VisualState, decode_event_line};
use termielle_ipc::{EventServer, IpcError};

static SESSIONS: OnceLock<Mutex<SessionReducer>> = OnceLock::new();

/// Listens on `pipe` for the life of the process.
pub(crate) fn listen(pipe: String, ready_hold_ms: u64, busy_stall_ms: u64) {
    if SESSIONS
        .set(Mutex::new(SessionReducer::new(
            ready_hold_ms,
            busy_stall_ms,
        )))
        .is_err()
    {
        return;
    }
    let started = std::thread::Builder::new()
        .name("termielle-agents".into())
        .spawn(move || {
            let Some(server) = bind(&pipe) else { return };
            loop {
                match server.receive_one() {
                    // An invalid line is the sender's fault; there is no reply.
                    Ok(line) => {
                        if let (Ok(event), Some(Ok(mut sessions))) =
                            (decode_event_line(&line), SESSIONS.get().map(Mutex::lock))
                        {
                            let _ = sessions.apply_at(event, now_ms());
                        }
                    }
                    // One broken connection; do not spin if they all break.
                    Err(_) => std::thread::sleep(Duration::from_millis(250)),
                }
            }
        });
    if let Err(e) = started {
        eprintln!("agent events unavailable: {e}");
    }
}

/// Claims the pipe, waiting out a previous instance that is still exiting.
fn bind(pipe: &str) -> Option<EventServer> {
    for _ in 0..20 {
        match EventServer::bind(pipe) {
            Ok(server) => return Some(server),
            Err(IpcError::PipeNameOwned) => std::thread::sleep(Duration::from_millis(500)),
            Err(e) => {
                eprintln!("agent events unavailable: {e}");
                return None;
            }
        }
    }
    eprintln!("agent events unavailable: another program owns {pipe}");
    None
}

/// The state of the busiest agent; idle when none is running.
pub(super) fn state() -> VisualState {
    let Some(Ok(mut sessions)) = SESSIONS.get().map(Mutex::lock) else {
        return VisualState::Idle;
    };
    sessions.advance(now_ms());
    sessions.visible_state()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
