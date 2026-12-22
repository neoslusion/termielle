//! Background threads with a Win32 message loop that run while a setting is
//! on: started on demand, stopped with `WM_QUIT` and joined.

use std::sync::mpsc;
use std::thread::JoinHandle;
use windows::Win32::Foundation::{E_FAIL, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
use windows::core::{Error, Result};

/// A running thread with a message queue. Dropping it asks the thread to quit
/// and waits for it.
pub(super) struct MessageThread {
    handle: Option<JoinHandle<()>>,
    id: u32,
}

impl MessageThread {
    /// Runs `start` on a new thread. `start` sets the thread up (windows,
    /// hooks: anything that gives it a message queue) and returns the loop to
    /// run; this returns once setup has succeeded or failed.
    pub(super) fn spawn<F>(name: &str, start: F) -> Result<Self>
    where
        F: FnOnce() -> Result<Box<dyn FnOnce()>> + Send + 'static,
    {
        let (ready, started) = mpsc::channel();
        let handle = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || match start() {
                Ok(run) => {
                    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
                    run();
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            })
            .map_err(|error| Error::new(E_FAIL, error.to_string()))?;
        match started.recv() {
            Ok(Ok(id)) => Ok(Self {
                handle: Some(handle),
                id,
            }),
            Ok(Err(error)) => {
                let _ = handle.join();
                Err(error)
            }
            Err(_) => {
                let _ = handle.join();
                Err(Error::new(E_FAIL, "the thread ended during setup"))
            }
        }
    }
}

impl Drop for MessageThread {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        match unsafe { PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0)) } {
            Ok(()) => {
                let _ = handle.join();
            }
            // Joining a thread that never sees the quit would hang the app;
            // leave it detached instead.
            Err(error) => eprintln!("stopping a background thread failed: {error}"),
        }
    }
}

/// A feature thread kept running while its setting is on.
#[derive(Default)]
pub(super) struct Worker {
    thread: Option<MessageThread>,
    /// Starting failed: do not retry on every loop turn.
    failed: bool,
}

impl Worker {
    /// Starts the thread with `start` when `on` and not running yet; stops it
    /// when off. Turning the setting off and on again retries a failed start.
    pub(super) fn run_while(
        &mut self,
        on: bool,
        label: &str,
        start: impl FnOnce() -> Result<MessageThread>,
    ) {
        if !on {
            self.failed = false;
            self.thread = None;
            return;
        }
        if self.thread.is_some() || self.failed {
            return;
        }
        match start() {
            Ok(thread) => self.thread = Some(thread),
            Err(error) => {
                eprintln!("{label} unavailable: {error}");
                self.failed = true;
            }
        }
    }
}
