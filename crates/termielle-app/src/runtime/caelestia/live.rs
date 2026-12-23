//! Moving wallpaper and pictures that follow the time of day, from the files
//! in `Pictures\Wallpapers\Live`. Without that folder nothing happens.
//!
//! A video or GIF there plays on the desktop while plugged in and some desktop
//! shows. It plays in a helper process (`--live-wallpaper`), so its memory is
//! gone once that ends. Pictures named `morning`, `day`, `evening` and `night`
//! are set as the Windows wallpaper at their hours, and show on battery.

use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};
use windows::core::PCWSTR;

use super::backdrop::{LivePicture, Stamp};
use super::{push_notification, theming};
use crate::animation::FrameBuffer;
use crate::live_wallpaper::{self, Screen};

const MOVING: [&str; 8] = ["mp4", "m4v", "mov", "wmv", "webm", "mkv", "avi", "gif"];
const STILL: [&str; 5] = ["jpg", "jpeg", "png", "bmp", "webp"];
/// How long a covered player only pauses before it ends and frees its memory.
const COVERED_LIMIT: Duration = Duration::from_secs(60);

type PictureSlot = Arc<Mutex<Option<LivePicture>>>;

/// The files in the folder that are of use.
#[derive(Debug, Default, PartialEq)]
struct Files {
    /// The first video or GIF by name, and when it was last changed.
    moving: Option<Stamp>,
    stills: Vec<PathBuf>,
}

#[derive(Default)]
pub(super) struct LiveWallpaper {
    files: Files,
    player: Option<Player>,
    covered_since: Option<Instant>,
    /// A file the player gave up on; left alone until it changes.
    failed: Option<Stamp>,
    /// The time-of-day picture last set, so one picked by hand stays until
    /// the next part of the day.
    still: Option<PathBuf>,
    /// Whether the last [`sync`](Self::sync) allowed a moving wallpaper.
    allowed: bool,
    /// The player is about to go, and the bar and frame draw without it.
    ending: bool,
    /// The latest picture of the moving file, filled from other threads: a
    /// thumbnail at first, then what the player sends.
    picture: PictureSlot,
}

impl LiveWallpaper {
    /// Looks at the folder, and sets the picture for `hour`.
    pub(super) fn check_files(&mut self, hour: u16) {
        let files = folder().map(|dir| scan(&dir)).unwrap_or_default();
        if files.moving != self.files.moving {
            if let Some(moving) = files.moving.clone() {
                let slot = self.picture.clone();
                std::thread::spawn(move || {
                    let picture = thumbnail(&moving.0).map(|p| Arc::new((moving, p)));
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = picture;
                });
            }
        }
        self.files = files;
        let wanted = still_for(&self.files.stills, hour).map(Path::to_path_buf);
        if wanted != self.still {
            if let Some(image) = &wanted {
                theming::spawn_set_still(image.clone());
            }
            self.still = wanted;
        }
    }

    /// A picture of the moving wallpaper, to blur in place of Windows' own. It
    /// stays while the player rests, so colours do not jump.
    pub(super) fn picture(&self) -> Option<LivePicture> {
        let moving = self.files.moving.as_ref().filter(|_| self.allowed)?;
        if self.failed.as_ref() == Some(moving) {
            return None;
        }
        let picture = self.picture.lock().unwrap_or_else(|e| e.into_inner());
        picture.clone().filter(|p| p.0 == *moving)
    }

    /// Whether the player shows its blurred edges behind the bar and frame.
    pub(super) fn is_behind(&self) -> bool {
        !self.ending
            && self
                .player
                .as_ref()
                .is_some_and(|p| p.showing.load(Ordering::Relaxed))
    }

    /// Plays on `screens` while `allowed`; pauses while they are `covered`.
    pub(super) fn sync(&mut self, allowed: bool, covered: bool, screens: &[Screen]) {
        self.allowed = allowed;
        let covered_for = if covered {
            self.covered_since
                .get_or_insert_with(Instant::now)
                .elapsed()
        } else {
            self.covered_since = None;
            Duration::ZERO
        };
        let wanted = self.files.moving.clone().filter(|_| allowed);
        let Some(moving) = wanted.filter(|_| covered_for < COVERED_LIMIT) else {
            // One look later, once the bar and frame no longer need it.
            if self.ending || !self.is_behind() {
                self.player = None;
            }
            self.ending = self.player.is_some();
            return;
        };
        self.ending = false;
        if let Some(player) = self.player.as_mut() {
            if let Ok(Some(status)) = player.child.try_wait() {
                self.player = None;
                if !status.success() {
                    let name = moving.0.file_name().unwrap_or_default().to_string_lossy();
                    push_notification("Wallpaper Not Playable", name.into_owned());
                    self.failed = Some(moving);
                    return;
                }
            } else if player.file != moving || player.screens != screens {
                self.player = None;
            }
        }
        if let Some(player) = self.player.as_mut() {
            player.set_paused(covered);
        } else if !covered && self.failed.as_ref() != Some(&moving) {
            match Player::start(moving.clone(), screens, self.picture.clone()) {
                Ok(player) => self.player = Some(player),
                Err(error) => {
                    push_notification("Wallpaper Not Playing", error.to_string());
                    self.failed = Some(moving);
                }
            }
        }
    }
}

/// The helper process. It ends by itself once its input is closed, which
/// dropping this does, and so does the shell ending in any way.
struct Player {
    child: Child,
    file: Stamp,
    screens: Vec<Screen>,
    paused: bool,
    /// Set by the first picture it sends.
    showing: Arc<AtomicBool>,
}

impl Player {
    fn start(file: Stamp, screens: &[Screen], slot: PictureSlot) -> std::io::Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .arg("--live-wallpaper")
            .arg(&file.0)
            .args(screens.iter().flat_map(|s| s.to_args()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0 | BELOW_NORMAL_PRIORITY_CLASS.0)
            .spawn()?;
        let showing = Arc::new(AtomicBool::new(false));
        if let Some(mut output) = child.stdout.take() {
            let (showing, file) = (showing.clone(), file.clone());
            std::thread::spawn(move || {
                while let Ok(picture) = live_wallpaper::read_picture(&mut output) {
                    let picture = Arc::new((file.clone(), picture));
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(picture);
                    if !showing.swap(true, Ordering::Relaxed) {
                        super::notify_wm_or_theme_changed();
                    }
                }
            });
        }
        Ok(Self {
            child,
            file,
            screens: screens.to_vec(),
            paused: false,
            showing,
        })
    }

    fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        if let Some(input) = self.child.stdin.as_mut() {
            // A player that has ended is noticed at the next look.
            let _ = writeln!(input, "{}", if paused { "pause" } else { "play" });
        }
    }
}

/// Windows' thumbnail of a video or GIF.
fn thumbnail(path: &Path) -> Option<FrameBuffer> {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_THUMBNAILONLY,
    };
    let wide = crate::win_util::encode_wide(&path.to_string_lossy());
    let size = SIZE { cx: 512, cy: 512 };
    let bitmap = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None).ok()?;
        factory.GetImage(size, SIIGBF_THUMBNAILONLY).ok()?
    };
    crate::tasks::frame_from_bitmap(bitmap, 512).filter(|p| p.width > 0 && p.height > 0)
}

fn folder() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE")?;
    Some(PathBuf::from(home).join(r"Pictures\Wallpapers\Live"))
}

fn scan(dir: &Path) -> Files {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    paths.sort();
    let is = |path: &Path, kinds: &[&str]| {
        path.extension()
            .is_some_and(|e| kinds.iter().any(|k| e.eq_ignore_ascii_case(k)))
    };
    let moving = paths.iter().find(|p| is(p, &MOVING)).map(|p| {
        let modified = std::fs::metadata(p).and_then(|m| m.modified()).ok();
        (p.clone(), modified)
    });
    paths.retain(|p| is(p, &STILL));
    Files {
        moving,
        stills: paths,
    }
}

/// The picture for `hour`: its own part of the day, else the closest in light.
fn still_for(stills: &[PathBuf], hour: u16) -> Option<&Path> {
    let order = match hour {
        6..=9 => ["morning", "day", "evening", "night"],
        10..=16 => ["day", "morning", "evening", "night"],
        17..=18 => ["evening", "night", "morning", "day"],
        _ => ["night", "evening", "morning", "day"],
    };
    order.iter().find_map(|name| {
        stills
            .iter()
            .find(|p| p.file_stem().is_some_and(|s| s.eq_ignore_ascii_case(name)))
            .map(PathBuf::as_path)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_picture_for_the_hour_or_the_closest_one() {
        let all = ["day.jpg", "Evening.png", "morning.jpg", "night.jpg"].map(PathBuf::from);
        let pick = |s: &[PathBuf], h| still_for(s, h).map(|p| p.to_string_lossy().into_owned());
        for (hour, name) in [
            (5, "night.jpg"),
            (6, "morning.jpg"),
            (12, "day.jpg"),
            (17, "Evening.png"),
            (19, "night.jpg"),
        ] {
            assert_eq!(pick(&all, hour).as_deref(), Some(name), "{hour}h");
        }
        let two = ["day.jpg", "night.jpg"].map(PathBuf::from);
        assert_eq!(pick(&two, 7).as_deref(), Some("day.jpg"));
        assert_eq!(pick(&two, 18).as_deref(), Some("night.jpg"));
        assert_eq!(pick(&[PathBuf::from("frieren.jpg")], 12), None);
    }

    #[test]
    fn finds_the_first_moving_file_and_the_pictures() {
        let dir = std::env::temp_dir().join(format!("termielle-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["b.MP4", "a.gif", "day.jpg", "notes.txt"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        let files = scan(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(files.moving.unwrap().0, dir.join("a.gif"));
        assert_eq!(files.stills, [dir.join("day.jpg")]);
        assert_eq!(scan(&dir), Files::default(), "no folder, no files");
    }
}
