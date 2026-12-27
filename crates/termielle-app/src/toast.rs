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

type FileStamp = (SystemTime, u64);
type DbStamp = (FileStamp, Option<FileStamp>);

/// Decides whether a look at Windows' notification list is worth its cost.
#[derive(Default)]
struct Changes {
    stamp: Option<DbStamp>,
    asked: Option<Instant>,
    /// The file changed at the last look; the list may lag behind it.
    again: bool,
}

impl Changes {
    fn should_ask(&mut self, stamp: Option<DbStamp>, now: Instant) -> bool {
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

fn open_stamp(path: &std::path::Path) -> Option<FileStamp> {
    // Open the file handle instead of calling `fs::metadata`, because NTFS
    // directory metadata can lag behind while SQLite keeps the WAL open.
    let meta = std::fs::File::open(path).ok()?.metadata().ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn notifications_dir() -> Option<std::path::PathBuf> {
    Some(
        std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join(r"Microsoft\Windows\Notifications"),
    )
}

/// Time and size of Windows' notification database and its optional WAL file.
fn list_stamp() -> Option<DbStamp> {
    let dir = notifications_dir()?;
    let db = dir.join("wpndatabase.db");
    let wal = dir.join("wpndatabase.db-wal");
    Some((open_stamp(&db)?, open_stamp(&wal)))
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
        let access = listener
            .RequestAccessAsync()
            .ok()
            .and_then(|op| op.join().ok());
        if access != Some(UserNotificationListenerAccessStatus::Allowed) {
            return;
        }
        let mut seen = SeenIds::default();
        let mut seeded = false;
        let mut changes = Changes::default();
        let (dir_tx, dir_rx) = std::sync::mpsc::channel::<()>();
        let _dir_watcher = notifications_dir().and_then(|dir| {
            crate::runtime::caelestia::watcher::DirChangeWatcher::start(
                vec![(dir, false)],
                move || {
                    let _ = dir_tx.send(());
                },
            )
        });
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
            if _dir_watcher.is_some() {
                let wait = if changes.again {
                    Duration::from_millis(350)
                } else {
                    FULL_CHECK
                };
                let _ = dir_rx.recv_timeout(wait);
                while dir_rx.try_recv().is_ok() {}
            } else {
                std::thread::sleep(Duration::from_millis(TOAST_POLL_MS));
            }
        }
    })
}

/// Ids currently in Action Center; `None` on transient failure (keeps the
/// old seen-set and retries next poll).
fn current_toast_ids(listener: &UserNotificationListener) -> Option<Vec<u32>> {
    let list = listener
        .GetNotificationsAsync(NotificationKinds::Toast)
        .ok()?
        .join()
        .ok()?;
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
        let mut at =
            |s: u64, db, wal| c.should_ask(Some((db, wal)), start + Duration::from_secs(s));
        // WAL absent: still tracks the database without polling every second.
        assert_eq!(
            [at(0, (old, 10), None), at(1, (old, 10), None)],
            [true, true]
        );
        assert_eq!(
            [at(2, (old, 10), None), at(3, (old, 10), None)],
            [false, false]
        );
        // WAL created: triggers a check and one follow-up.
        assert_eq!(
            [
                at(4, (old, 10), Some((new, 1))),
                at(5, (old, 10), Some((new, 1))),
                at(6, (old, 10), Some((new, 1))),
            ],
            [true, true, false]
        );
        // DB modified: triggers again.
        assert_eq!(
            [
                at(7, (new, 12), Some((new, 1))),
                at(8, (new, 12), Some((new, 1))),
                at(9, (new, 12), Some((new, 1))),
            ],
            [true, true, false]
        );
        assert!(
            at(40, (new, 12), Some((new, 1))),
            "still checked now and then"
        );
        assert!(c.should_ask(None, start), "no file: always ask");
    }
}
