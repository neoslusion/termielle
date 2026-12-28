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
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use crate::animation::FrameBuffer;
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
#[derive(Clone, Debug)]
pub struct ToastEvent {
    pub id: u32,
    pub app: String,
    pub title: String,
    pub body: String,
    pub avatar: Option<Arc<FrameBuffer>>,
    pub link: Option<String>,
}

/// Command sent from the shell thread to Windows Action Center.
#[derive(Clone, Copy, Debug)]
pub enum ToastCmd {
    Remove(u32),
    Clear,
}

type ToastCmdChannel = (Sender<ToastCmd>, Sender<()>);
static TOAST_CMD: OnceLock<Mutex<Option<ToastCmdChannel>>> = OnceLock::new();

fn cmd_slot() -> &'static Mutex<Option<ToastCmdChannel>> {
    TOAST_CMD.get_or_init(|| Mutex::new(None))
}

/// Requests removal of a Windows notification by system ID.
pub fn dismiss_system_toast(id: u32) {
    if let Ok(guard) = cmd_slot().lock()
        && let Some((cmd_tx, wake_tx)) = guard.as_ref()
    {
        let _ = cmd_tx.send(ToastCmd::Remove(id));
        let _ = wake_tx.send(());
    }
}

/// Requests clearing all Windows toast notifications from Action Center.
pub fn clear_system_toasts() {
    if let Ok(guard) = cmd_slot().lock()
        && let Some((cmd_tx, wake_tx)) = guard.as_ref()
    {
        let _ = cmd_tx.send(ToastCmd::Clear);
        let _ = wake_tx.send(());
    }
}

/// Keeps dismissed IDs suppressed until Windows stops listing them, so
/// dismissed notifications never resurrect on the next poll (Smooth's `still_gone`).
fn still_gone(gone: &mut HashSet<u32>, present: &[u32], cleared: bool) {
    if cleared {
        gone.extend(present.iter().copied());
    }
    gone.retain(|id| present.contains(id));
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
        let mut gone: HashSet<u32> = HashSet::new();
        let mut cleared_pending = false;
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<ToastCmd>();
        let (dir_tx, dir_rx) = std::sync::mpsc::channel::<()>();
        if let Ok(mut guard) = cmd_slot().lock() {
            *guard = Some((cmd_tx, dir_tx.clone()));
        }
        let _dir_watcher = notifications_dir().and_then(|dir| {
            crate::runtime::caelestia::watcher::DirChangeWatcher::start(
                vec![(dir, false)],
                move || {
                    let _ = dir_tx.send(());
                },
            )
        });
        loop {
            let mut forced = false;
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    ToastCmd::Remove(id) => {
                        let _ = listener.RemoveNotification(id);
                        gone.insert(id);
                        forced = true;
                        changes.again = true;
                    }
                    ToastCmd::Clear => {
                        let _ = listener.ClearNotifications();
                        cleared_pending = true;
                        forced = true;
                        changes.again = true;
                    }
                }
            }
            let ask = forced || changes.should_ask(list_stamp(), Instant::now());
            if let Some(ids) = ask.then(|| current_toast_ids(&listener)).flatten() {
                still_gone(&mut gone, &ids, cleared_pending);
                cleared_pending = false;
                if !seeded {
                    let old: Vec<u32> = ids
                        .iter()
                        .copied()
                        .filter(|id| created_ticks(&listener, *id).is_none_or(|t| t < started))
                        .collect();
                    seen.take_new(&old);
                    seeded = true;
                }
                let active_ids: Vec<u32> =
                    ids.into_iter().filter(|id| !gone.contains(id)).collect();
                let fresh = seen.take_new(&active_ids);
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
        if let Ok(mut guard) = cmd_slot().lock() {
            *guard = None;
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

/// Reads one toast, preferring direct `wpndatabase.db` SQLite XML (to avoid
/// Windows 11 WinRT `GetTextElements` stalls and retain avatars/protocol links)
/// and falling back to WinRT.
fn read_toast(listener: &UserNotificationListener, id: u32) -> Option<ToastEvent> {
    if let Some(ev) = read_toast_sqlite(listener, id) {
        return Some(ev);
    }
    read_toast_winrt(listener, id)
}

fn read_toast_sqlite(listener: &UserNotificationListener, id: u32) -> Option<ToastEvent> {
    const SQL: &std::ffi::CStr = c"SELECT n.Payload, h.PrimaryId FROM Notification n JOIN NotificationHandler h ON h.RecordId = n.HandlerId WHERE n.Id = ?1 ORDER BY n.ArrivalTime DESC LIMIT 1";
    let db_path = notifications_dir()?.join("wpndatabase.db");
    let db = termielle_platform::sqlite::Db::open(&db_path)?;
    let row = db.rows(SQL, i64::from(id))?.pop()?;
    let [xml, sender] = <[String; 2]>::try_from(row).ok()?;
    let mut lines = termielle_platform::toast_xml::parse_lines(&xml).into_iter();
    let title = trim_chars(&lines.next().unwrap_or_default(), MAX_TITLE_CHARS);
    let body = trim_chars(&lines.collect::<Vec<_>>().join(" "), MAX_BODY_CHARS);
    if title.is_empty() && body.is_empty() {
        return None;
    }
    let app = listener
        .GetNotification(id)
        .ok()
        .and_then(|n| n.AppInfo().ok())
        .and_then(|a| a.DisplayInfo().ok())
        .and_then(|d| d.DisplayName().ok())
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| sender_display_name(&sender));
    let avatar = termielle_platform::toast_xml::parse_face(&xml)
        .and_then(|face| decode_avatar(&face.path, face.round, 72));
    let link = termielle_platform::toast_xml::parse_link(&xml);
    Some(ToastEvent {
        id,
        app,
        title,
        body,
        avatar,
        link,
    })
}

fn sender_display_name(primary_id: &str) -> String {
    let base = primary_id
        .split('!')
        .next()
        .unwrap_or(primary_id)
        .rsplit(['\\', '.'])
        .next()
        .unwrap_or(primary_id);
    if base.trim().is_empty() {
        "Notification".to_string()
    } else {
        base.to_string()
    }
}

fn read_toast_winrt(listener: &UserNotificationListener, id: u32) -> Option<ToastEvent> {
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
        avatar: None,
        link: None,
    })
}

/// Decodes a local sender avatar image to `size_px x size_px` premultiplied BGRA
/// using WIC, optionally applying an anti-aliased circular crop mask.
fn decode_avatar(path: &str, round: bool, size_px: u32) -> Option<Arc<FrameBuffer>> {
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
        WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
        WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::core::HSTRING;

    if size_px == 0 || !std::path::Path::new(path).exists() {
        return None;
    }
    let wide = HSTRING::from(path);
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let decoder = factory
            .CreateDecoderFromFilename(&wide, None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let scaler = factory.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&frame, size_px, size_px, WICBitmapInterpolationModeFant)
            .ok()?;
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        let stride = size_px * 4;
        let mut pixels = vec![0u8; (stride * size_px) as usize];
        converter
            .CopyPixels(std::ptr::null(), stride, &mut pixels)
            .ok()?;
        if round {
            let half = size_px as f32 * 0.5;
            for y in 0..size_px {
                for x in 0..size_px {
                    let dx = x as f32 + 0.5 - half;
                    let dy = y as f32 + 0.5 - half;
                    let cov = (half - dx.hypot(dy)).clamp(0.0, 1.0);
                    let i = ((y * size_px + x) * 4) as usize;
                    for ch in &mut pixels[i..i + 4] {
                        *ch = (f32::from(*ch) * cov).round() as u8;
                    }
                }
            }
        }
        Some(Arc::new(FrameBuffer {
            width: size_px,
            height: size_px,
            pixels_pbgra: pixels,
            scale: 1.0,
        }))
    }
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

    #[test]
    fn still_gone_suppresses_until_windows_drops_id() {
        let mut gone = HashSet::new();
        gone.insert(1);
        still_gone(&mut gone, &[1, 2], false);
        assert!(gone.contains(&1), "still listed by Windows, keep hidden");
        still_gone(&mut gone, &[1, 2], true);
        assert!(gone.contains(&1) && gone.contains(&2));
        still_gone(&mut gone, &[2], false);
        assert!(!gone.contains(&1), "dropped by Windows, free for reuse");
        assert!(gone.contains(&2));
    }
}
