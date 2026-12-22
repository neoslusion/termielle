//! Synced song lyrics for the dashboard's media tab, as Caelestia shows them.
//! They come from LRCLIB (lrclib.net, free, no account): only the track's
//! artist, title and length are sent, and only while the media tab is open.
//! One track's lyrics are kept, the one playing.

use std::sync::{Arc, Mutex};

use serde_json::Value;

const HOST: &str = "lrclib.net";

/// Timed lines, in order.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Lyrics {
    pub(crate) lines: Vec<(u64, String)>,
}

impl Lyrics {
    /// The line sung at `position_ms`; `None` before the first one.
    pub(crate) fn line_at(&self, position_ms: u64) -> Option<usize> {
        self.lines.iter().rposition(|(at, _)| *at <= position_ms)
    }
}

struct State {
    /// The track asked for: (artist, title).
    track: Option<(String, String)>,
    /// What was found for it; `None` while fetching or when it has none.
    lyrics: Option<Arc<Lyrics>>,
}

static STATE: Mutex<State> = Mutex::new(State {
    track: None,
    lyrics: None,
});

/// The lyrics of the given track, fetching them in the background the first
/// time it is asked for. The open dashboard redraws every second, so it
/// picks the result up by itself.
pub(crate) fn for_track(
    artist: &str,
    title: &str,
    duration_ms: Option<u64>,
) -> Option<Arc<Lyrics>> {
    if title.is_empty() {
        return None;
    }
    let key = (artist.to_owned(), title.to_owned());
    let Ok(mut s) = STATE.lock() else { return None };
    if s.track.as_ref() == Some(&key) {
        return s.lyrics.clone();
    }
    s.track = Some(key.clone());
    s.lyrics = None;
    drop(s);
    std::thread::spawn(move || {
        let found = fetch(&key.0, &key.1, duration_ms)
            .ok()
            .flatten()
            .map(Arc::new);
        if let Ok(mut s) = STATE.lock() {
            // The track may have changed while this ran.
            if s.track.as_ref() == Some(&key) {
                s.lyrics = found;
            }
        }
    });
    None
}

fn fetch(artist: &str, title: &str, duration_ms: Option<u64>) -> Result<Option<Lyrics>, String> {
    use super::weather::{https_get, url_encode};
    let mut path = format!(
        "/api/get?artist_name={}&track_name={}",
        url_encode(artist),
        url_encode(title)
    );
    if let Some(ms) = duration_ms {
        path.push_str(&format!("&duration={}", ms / 1000));
    }
    let body: Value = serde_json::from_str(&https_get(HOST, &path)?).map_err(|e| e.to_string())?;
    Ok(body
        .get("syncedLyrics")
        .and_then(Value::as_str)
        .map(parse_lrc)
        .filter(|l| !l.lines.is_empty()))
}

/// Reads LRC text: `[mm:ss.xx] words`, a line may carry several stamps.
fn parse_lrc(text: &str) -> Lyrics {
    let mut lines = Vec::new();
    for raw in text.lines() {
        let mut rest = raw.trim();
        let mut stamps = Vec::new();
        while let Some(inner) = rest.strip_prefix('[') {
            let Some((stamp, after)) = inner.split_once(']') else {
                break;
            };
            match parse_stamp(stamp) {
                Some(ms) => stamps.push(ms),
                None => break,
            }
            rest = after;
        }
        let words = rest.trim();
        for ms in stamps {
            lines.push((ms, words.to_owned()));
        }
    }
    lines.sort_by_key(|(ms, _)| *ms);
    Lyrics { lines }
}

fn parse_stamp(stamp: &str) -> Option<u64> {
    let (min, sec) = stamp.split_once(':')?;
    let min: u64 = min.trim().parse().ok()?;
    let sec: f64 = sec.trim().parse().ok()?;
    (sec >= 0.0).then(|| min * 60_000 + (sec * 1000.0).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_timed_lines_in_order_and_finds_the_current_one() {
        let l = parse_lrc(
            "[ar: someone]\n[00:12.50] second\n[00:01.00][00:20.00] chorus\n[00:15.00]\nnot timed",
        );
        assert_eq!(
            l.lines,
            vec![
                (1_000, "chorus".into()),
                (12_500, "second".into()),
                (15_000, String::new()),
                (20_000, "chorus".into())
            ]
        );
        assert_eq!(l.line_at(500), None);
        assert_eq!(l.line_at(12_500), Some(1));
        assert_eq!(l.line_at(99_000), Some(3));
    }
}
