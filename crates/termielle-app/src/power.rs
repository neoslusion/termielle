//! Per-user, persistent whole-application power switch, independent of profiles.
//! No resident controller while off. The logon task can still run, but startup
//! exits cleanly before claiming IPC, creating windows or starting workers.
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    io,
    path::Path,
    thread::{self, JoinHandle},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
        System::Threading::{CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects},
    },
    core::PCWSTR,
};

pub const DISABLED_FILE: &str = "disabled";

/// Explicit owner of the per-user power preference.
///
/// Previously free functions `is_disabled(dir)` / `set_enabled(dir, …)`
/// implied the contract "missing marker = enabled". The store names the
/// directory explicitly and every branch is visible here.
#[derive(Clone, Debug)]
pub struct PowerStore {
    dir: std::path::PathBuf,
}

impl PowerStore {
    pub fn new(dir: impl Into<std::path::PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Missing marker means enabled; permission/I/O failures must not silently
    /// pretend that a deliberate off preference was absent.
    pub fn is_disabled(&self) -> io::Result<bool> {
        self.dir.join(DISABLED_FILE).try_exists()
    }

    /// Writes only the separate off marker, never config.json, hooks or task settings.
    /// Turning on clears the marker. Turning off signals every cooperating instance
    /// for this user's data directory to take its normal graceful shutdown path.
    pub fn set_enabled(&self, enabled: bool) -> io::Result<()> {
        let event = named_event(&self.dir)?;
        let marker = self.dir.join(DISABLED_FILE);
        if enabled {
            match std::fs::remove_file(&marker) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            unsafe { ResetEvent(event.0) }.map_err(io::Error::from)?;
        } else {
            std::fs::create_dir_all(&self.dir)?;
            // Empty-file presence is atomic; flush before asking a running app to
            // exit so a later normal startup will honor the persistent opt-out.
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(marker)?
                .sync_all()?;
            unsafe { SetEvent(event.0) }.map_err(io::Error::from)?;
        }
        Ok(())
    }

    /// Convenience: registers a waiter for this directory's disable signal.
    pub fn watch(&self, on_disable: impl FnOnce() + Send + 'static) -> io::Result<Watch> {
        Watch::spawn(&self.dir, on_disable)
    }
}

pub fn is_disabled(directory: &Path) -> io::Result<bool> {
    PowerStore::new(directory.to_path_buf()).is_disabled()
}

struct Event(HANDLE);
// Windows kernel event handles support operations across threads and have no
// thread affinity. The owning wrapper closes only after its waiter has joined.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}
impl Event {
    fn handle(&self) -> HANDLE {
        self.0
    }
}
impl Drop for Event {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}
fn named_event(directory: &Path) -> io::Result<Event> {
    // Per-user absolute directory separates users and isolated test profiles;
    // use Windows case-insensitive spelling for callers of the same directory.
    let mut hash = DefaultHasher::new();
    directory.to_string_lossy().to_lowercase().hash(&mut hash);
    let name: Vec<u16> = format!("Local\\TermiellePower-{:016x}", hash.finish())
        .encode_utf16()
        .chain(Some(0))
        .collect();
    unsafe { CreateEventW(None, true, false, PCWSTR(name.as_ptr())) }
        .map(Event)
        .map_err(io::Error::from)
}

/// A blocked kernel-event waiter: no polling CPU cost, no agent-event protocol
/// changes. Its private cancellation event never disables another instance.
pub struct Watch {
    stop: std::sync::Arc<Event>,
    thread: Option<JoinHandle<()>>,
}
impl Watch {
    pub fn spawn(directory: &Path, on_disable: impl FnOnce() + Send + 'static) -> io::Result<Self> {
        let power = named_event(directory)?;
        let stop = std::sync::Arc::new(Event(
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(io::Error::from)?,
        ));
        // Cover disable between the startup check and event registration.
        if is_disabled(directory)? {
            unsafe { SetEvent(power.0) }.map_err(io::Error::from)?;
        }
        let thread_stop = stop.clone();
        let thread = thread::Builder::new()
            .name("termielle-power".into())
            .spawn(move || {
                let result = unsafe {
                    WaitForMultipleObjects(&[thread_stop.handle(), power.handle()], false, u32::MAX)
                };
                if result.0 == WAIT_OBJECT_0.0 + 1 {
                    on_disable();
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        let _ = unsafe { SetEvent(self.stop.0) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
