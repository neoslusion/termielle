//! Caelestia's "now playing" toast (`utilities.toasts.nowPlaying`, off by
//! default). Windows' media controls say when the current player or its
//! track changes; only then is the track read, so it costs nothing while the
//! music plays on.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::island::Track;

use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Sessions,
};

#[derive(Default)]
struct State {
    /// The player followed, with its track and play-state event tokens.
    session: Option<(Session, i64, i64)>,
    /// Title and artist last seen; `None` until the first look.
    last: Option<(String, String)>,
}

struct Inner {
    manager: Sessions,
    state: Mutex<State>,
    /// Toast each new track (`utilities.toasts.nowPlaying`).
    toast: AtomicBool,
    /// What the dynamic island shows.
    track: Mutex<Option<Track>>,
}

/// Live subscription; dropping it stops the events.
pub(super) struct NowPlaying {
    inner: Arc<Inner>,
    token: i64,
}

impl NowPlaying {
    /// Must run on a thread that may block briefly (not the shell's UI loop
    /// during input), since Windows answers the first request asynchronously.
    pub(super) fn start(toast: bool) -> Option<Self> {
        let manager = crate::tasks::block_async(
            Sessions::RequestAsync().ok()?,
            |op| op.Status(),
            |op| op.GetResults(),
        )
        .ok()?;
        let inner = Arc::new(Inner {
            manager,
            state: Mutex::new(State::default()),
            toast: AtomicBool::new(toast),
            track: Mutex::new(None),
        });
        let weak = Arc::downgrade(&inner);
        let token = inner
            .manager
            .CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
                if let Some(inner) = weak.upgrade() {
                    check_later(inner);
                }
                Ok(())
            }))
            .ok()?;
        // First look: remembers the current track without a toast.
        check(&inner);
        Some(Self { inner, token })
    }

    pub(super) fn set_toast(&self, on: bool) {
        self.inner.toast.store(on, Ordering::Relaxed);
    }

    /// The current player's track and play state.
    pub(super) fn track(&self) -> Option<Track> {
        self.inner.track.lock().ok()?.clone()
    }
}

impl Drop for NowPlaying {
    fn drop(&mut self) {
        let _ = self.inner.manager.RemoveCurrentSessionChanged(self.token);
        if let Ok(mut state) = self.inner.state.lock() {
            if let Some((session, media, playback)) = state.session.take() {
                let _ = session.RemoveMediaPropertiesChanged(media);
                let _ = session.RemovePlaybackInfoChanged(playback);
            }
        }
    }
}

/// Reads the track off the event thread, which must not block.
fn check_later(inner: Arc<Inner>) {
    let _ = std::thread::Builder::new()
        .name("caelestia-now-playing".into())
        .spawn(move || check(&inner));
}

/// Follows the current player and toasts when its track changed.
fn check(inner: &Arc<Inner>) {
    follow_current_session(inner);
    let media = crate::tasks::current_media();
    let now = media.map(|m| Track {
        title: m.title,
        artist: m.artist,
        app: m.app,
        playing: m.playing,
        art: m.thumbnail,
    });
    if let Ok(mut slot) = inner.track.lock() {
        if *slot != now {
            *slot = now.clone();
            super::notify_wm_or_theme_changed();
        }
    }
    let track = now.map(|t| (t.title, t.artist));
    let Ok(mut state) = inner.state.lock() else {
        return;
    };
    let first = state.last.is_none();
    if let Some(body) = toast_for(state.last.as_ref(), track.as_ref(), first) {
        if inner.toast.load(Ordering::Relaxed) {
            super::notifications::push_status_toast("Now playing", body);
        }
    }
    if let Some(track) = track {
        state.last = Some(track);
    } else if first {
        state.last = Some(Default::default());
    }
}

/// The toast text for a change from `last` to `now`; nothing for the first
/// look, a pause or stop, or a repeat of the same track.
fn toast_for(
    last: Option<&(String, String)>,
    now: Option<&(String, String)>,
    first: bool,
) -> Option<String> {
    let (title, artist) = now?;
    if first || last == now {
        return None;
    }
    Some(if artist.is_empty() {
        title.clone()
    } else {
        format!("{title} · {artist}")
    })
}

fn follow_current_session(inner: &Arc<Inner>) {
    let current = inner.manager.GetCurrentSession().ok();
    let Ok(mut state) = inner.state.lock() else {
        return;
    };
    let same = match (&state.session, &current) {
        (Some((old, ..)), Some(new)) => old == new,
        (None, None) => true,
        _ => false,
    };
    if same {
        return;
    }
    if let Some((old, media, playback)) = state.session.take() {
        let _ = old.RemoveMediaPropertiesChanged(media);
        let _ = old.RemovePlaybackInfoChanged(playback);
    }
    if let Some(session) = current {
        let weak = Arc::downgrade(inner);
        let weak2 = weak.clone();
        let on_track = TypedEventHandler::new(move |_, _| {
            if let Some(inner) = weak.upgrade() {
                check_later(inner);
            }
            Ok(())
        });
        let on_play_state = TypedEventHandler::new(move |_, _| {
            if let Some(inner) = weak2.upgrade() {
                check_later(inner);
            }
            Ok(())
        });
        // Track changes and play/pause both change what the island shows.
        if let (Ok(media), Ok(playback)) = (
            session.MediaPropertiesChanged(&on_track),
            session.PlaybackInfoChanged(&on_play_state),
        ) {
            state.session = Some((session, media, playback));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::toast_for;

    fn t(title: &str, artist: &str) -> (String, String) {
        (title.to_owned(), artist.to_owned())
    }

    #[test]
    fn toasts_only_for_a_new_track() {
        let a = t("Song A", "Band");
        let b = t("Song B", "");
        assert_eq!(
            toast_for(None, Some(&a), true),
            None,
            "not for what was playing at start"
        );
        assert_eq!(
            toast_for(Some(&a), Some(&a), false),
            None,
            "same track (pause, seek, art loaded)"
        );
        assert_eq!(toast_for(Some(&a), None, false), None, "stopped");
        assert_eq!(
            toast_for(Some(&a), Some(&b), false),
            Some("Song B".to_owned())
        );
        assert_eq!(
            toast_for(Some(&t("", "")), Some(&a), false),
            Some("Song A · Band".to_owned())
        );
    }
}
