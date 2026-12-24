//! Windows toast forwarding: app notifications ride the island.
//!
//! A dedicated STA thread polls the notification listener (the listener
//! rejects MTA callers, so this cannot live on the media worker thread),
//! diffs Action Center contents against a bounded seen-set, and posts only
//! fresh arrivals. The first poll seeds the set so pre-existing toasts never
//! flood the island on startup. Everything fails open: denied access,
//! transient WinRT errors, or a dropped receiver just ends the thread.

use std::collections::{HashSet, VecDeque};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant, SystemTime};

use windows::UI::Notifications::Management::{
    UserNotificationListener, UserNotificationListenerAccessStatus,
};
use windows::UI::Notifications::{NotificationKinds, UserNotification};

/// How often to look for new toasts. Windows has no event for them that an
/// unpackaged app may use, and asking for the list is costly, so a look only
/// reads the time of the file Windows keeps them in ([`Changes`]).
const TOAST_POLL_MS: u64 = 1000;

/// Asks for the list anyway after this long, should that file ever move.
const FULL_CHECK: Duration = Duration::from_secs(30);

/// Budget for the consent-backed access call (once, at startup, off thread).
const ACCESS_POLL_MS: u64 = 100;
const ACCESS_BUDGET_ROUNDS: u32 = 100;

/// How many notification ids the seen-set retains; older ones may re-fire
/// after heavy churn, which is preferable to unbounded growth.
const MAX_SEEN: usize = 128;

/// Cap banners per poll so waking from sleep to 50 queued toasts shows the
/// five freshest instead of strobing the island.
const MAX_EVENTS_PER_POLL: usize = 5;

/// Title/body character budgets for the alert card layout.
const MAX_TITLE_CHARS: usize = 48;
const MAX_BODY_CHARS: usize = 96;

/// One fresh Windows toast, ready for an alert banner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToastEvent {
    pub id: u32,
    pub app: String,
    pub title: String,
    pub body: String,
}

impl ToastEvent {
    /// Card headline: the toast's own title, falling back to the app name.
    pub fn display_title(&self) -> &str {
        if self.title.trim().is_empty() {
            &self.app
        } else {
            &self.title
        }
    }

    /// Card subline: app plus body, trimmed to layout budget.
    pub fn display_subtitle(&self) -> String {
        if self.body.trim().is_empty() {
            trim_chars(&self.app, MAX_BODY_CHARS)
        } else {
            trim_chars(&format!("{}: {}", self.app, self.body), MAX_BODY_CHARS)
        }
    }
}

/// One watcher round: fresh toasts. Access denial ends the thread silently
/// (fail-open); there is no unavailable signal to handle.
#[derive(Clone, Debug, Default)]
pub struct ToastBatch {
    pub events: Vec<ToastEvent>,
}

impl ToastBatch {
    pub fn events(events: Vec<ToastEvent>) -> Self {
        Self { events }
    }
}

/// Decides whether a look at Windows' notification list is worth its cost.
#[derive(Default)]
struct Changes {
    stamp: Option<(SystemTime, u64)>,
    asked: Option<Instant>,
    /// The file changed at the last look; the list may lag behind it.
    again: bool,
}

impl Changes {
    fn should_ask(&mut self, stamp: Option<(SystemTime, u64)>, now: Instant) -> bool {
        let changed = stamp.is_none() || stamp != self.stamp;
        let due = self.asked.is_none_or(|t| now - t >= FULL_CHECK);
        let ask = changed || self.again || due;
        self.again = changed;
        self.stamp = stamp;
        if ask {
            self.asked = Some(now);
        }
        ask
    }
}

/// Time and size of the file Windows writes every new notification to.
fn list_stamp() -> Option<(SystemTime, u64)> {
    let file = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
        .join(r"Microsoft\Windows\Notifications\wpndatabase.db-wal");
    let meta = std::fs::metadata(file).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Bounded seen-set of notification ids.
#[derive(Debug, Default)]
struct SeenIds {
    set: HashSet<u32>,
    order: VecDeque<u32>,
}

impl SeenIds {
    /// Marks every id seen, returning the fresh subset in arrival order
    /// (capped). The cap keeps a wake-from-sleep flood to a few banners.
    fn take_new(&mut self, ids: &[u32]) -> Vec<u32> {
        let mut fresh = Vec::new();
        for &id in ids {
            if self.set.insert(id) {
                self.order.push_back(id);
                if fresh.len() < MAX_EVENTS_PER_POLL {
                    fresh.push(id);
                }
            }
        }
        while self.order.len() > MAX_SEEN {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        fresh
    }
}

/// Truncates to a character budget on a char boundary.
fn trim_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    s.chars().take(max).collect()
}

/// Blocks a WinRT async operation by polling status (Startup/access path;
/// never the GUI thread).
fn block_async<T, Op>(
    op: &Op,
    status: impl Fn(&Op) -> windows::core::Result<windows_future::AsyncStatus>,
    results: impl FnOnce() -> windows::core::Result<T>,
    rounds: u32,
    wait_ms: u64,
) -> windows::core::Result<T> {
    use windows_future::AsyncStatus;
    for _ in 0..rounds {
        match status(op)? {
            AsyncStatus::Completed => return results(),
            AsyncStatus::Canceled | AsyncStatus::Error => return Err(windows::core::Error::empty()),
            _ => std::thread::sleep(Duration::from_millis(wait_ms)),
        }
    }
    Err(windows::core::Error::empty())
}

/// Starts the toast watcher. It exits when the receiver is dropped, or
/// silently after one access denial (fail-open: the island is unaffected).
/// `wake` runs after each batch is sent, so the receiver can paint promptly.
pub fn spawn_toast_watcher(
    sender: Sender<ToastBatch>,
    wake: impl Fn() + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        use windows::Win32::System::WinRT::RO_INIT_SINGLETHREADED;
        // Toasts from before this start are not news; ones that arrive while
        // access is being granted are.
        let started = now_ticks();
        // STA: the listener rejects MTA callers with RPC_E_WRONG_THREAD.
        let Ok(_apartment) = crate::apartment::Apartment::new(RO_INIT_SINGLETHREADED) else {
            eprintln!("toast watcher: Windows Runtime initialization failed");
            return;
        };
        let listener = match UserNotificationListener::Current() {
            Ok(l) => l,
            Err(_) => return,
        };
        let access = listener.RequestAccessAsync().ok().and_then(|op| {
            block_async(
                &op,
                |o| o.Status(),
                || op.GetResults(),
                ACCESS_BUDGET_ROUNDS,
                ACCESS_POLL_MS,
            )
            .ok()
        });
        if access != Some(UserNotificationListenerAccessStatus::Allowed) {
            return;
        }
        let mut seen = SeenIds::default();
        let mut seeded = false;
        let mut changes = Changes::default();
        loop {
            let ask = changes.should_ask(list_stamp(), Instant::now());
            if let Some(ids) = ask.then(|| current_toast_ids(&listener)).flatten() {
                if !seeded {
                    let old: Vec<u32> = ids
                        .iter()
                        .copied()
                        .filter(|id| created_ticks(&listener, *id).is_none_or(|t| t < started))
                        .collect();
                    seen.take_new(&old);
                    seeded = true;
                }
                let fresh = seen.take_new(&ids);
                if !fresh.is_empty() {
                    let events: Vec<ToastEvent> = fresh
                        .iter()
                        .filter_map(|id| read_toast(&listener, *id))
                        .collect();
                    if !events.is_empty() {
                        if sender.send(ToastBatch::events(events)).is_err() {
                            break;
                        }
                        wake();
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(TOAST_POLL_MS));
        }
    })
}

/// Ids currently in Action Center; `None` on transient failure (keeps the
/// old seen-set and retries next poll).
fn current_toast_ids(listener: &UserNotificationListener) -> Option<Vec<u32>> {
    let op = listener
        .GetNotificationsAsync(NotificationKinds::Toast)
        .ok()?;
    let list = block_async(&op, |o| o.Status(), || op.GetResults(), 50, 50).ok()?;
    Some(list.into_iter().filter_map(|n| n.Id().ok()).collect())
}

/// Now, in the 100 ns ticks since 1601 that Windows Runtime times use.
fn now_ticks() -> i64 {
    let ft = unsafe { windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime() };
    (i64::from(ft.dwHighDateTime) << 32) | i64::from(ft.dwLowDateTime)
}

fn created_ticks(listener: &UserNotificationListener, id: u32) -> Option<i64> {
    listener
        .GetNotification(id)
        .ok()?
        .CreationTime()
        .ok()
        .map(|t| t.UniversalTime)
}

/// Reads one toast's app name plus title/body text. Anything unreadable
/// yields `None` (a removed toast); the id stays marked seen.
fn read_toast(listener: &UserNotificationListener, id: u32) -> Option<ToastEvent> {
    let n = listener.GetNotification(id).ok()?;
    let app = n
        .AppInfo()
        .and_then(|a| a.DisplayInfo())
        .and_then(|d| d.DisplayName())
        .map(|s| s.to_string())
        .unwrap_or_else(|_| "Notification".to_string());
    let lines = toast_lines(&n);
    let mut lines = lines.into_iter();
    let title = trim_chars(&lines.next().unwrap_or_default(), MAX_TITLE_CHARS);
    let body = trim_chars(&lines.collect::<Vec<_>>().join(" "), MAX_BODY_CHARS);
    Some(ToastEvent {
        id,
        app,
        title,
        body,
    })
}

/// Toast text lines in layout order, skipping blanks.
fn toast_lines(n: &UserNotification) -> Vec<String> {
    let template = windows::core::HSTRING::from("ToastGeneric");
    n.Notification()
        .and_then(|n| n.Visual())
        .and_then(|v| v.GetBinding(&template))
        .and_then(|b| b.GetTextElements())
        .map(|elements| {
            elements
                .into_iter()
                .filter_map(|t| t.Text().ok().map(|s| s.to_string()))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_read_only_after_a_change_and_once_more() {
        let mut c = Changes::default();
        let start = Instant::now();
        let (old, new) = (SystemTime::UNIX_EPOCH, SystemTime::now());
        let mut at = |s: u64, time| c.should_ask(Some((time, 1)), start + Duration::from_secs(s));
        assert_eq!([at(0, old), at(1, old)], [true, true]);
        assert_eq!([at(2, old), at(3, old)], [false, false]);
        assert_eq!([at(4, new), at(5, new), at(6, new)], [true, true, false]);
        assert!(at(35, new), "still checked now and then");
        assert!(c.should_ask(None, start), "no file: always ask");
    }
}
