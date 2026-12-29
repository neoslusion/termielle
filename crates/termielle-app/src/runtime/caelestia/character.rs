//! The animated character in the notch: one GIF per agent state, decoded once
//! at the size it is shown.

use std::path::Path;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

use termielle_core::{AssetCatalog, VisualState};

use crate::animation::FrameBuffer;
use crate::animation::gif;

/// Time between looks for a new frame: every other one of the GIFs' 25 a
/// second, which halves the cost.
pub(super) const TICK_MS: u32 = 80;
/// Longest animation kept, in frames.
const MAX_FRAMES: usize = 120;

/// A decoded animation: each frame and when it ends, in ms from the start.
struct Clip {
    frames: Vec<(FrameBuffer, u32)>,
}

impl Clip {
    fn load(path: &Path, height: u32) -> Result<Self, gif::AnimationError> {
        let (mut frames, mut end) = (Vec::new(), 0);
        gif::decode(path, |frame, delay_ms| {
            if frames.len() < MAX_FRAMES {
                end += delay_ms.clamp(20, 1000);
                frames.push((shrink(frame, height), end));
            }
        })?;
        Ok(Self { frames })
    }

    fn index_at(&self, elapsed_ms: u128) -> usize {
        let length = u128::from(self.frames.last().map_or(1, |f| f.1).max(1));
        let at = (elapsed_ms % length) as u32;
        self.frames.partition_point(|f| f.1 <= at)
    }
}

/// `src` at `height` pixels tall, each pixel the average of those it covers.
fn shrink(src: &FrameBuffer, height: u32) -> FrameBuffer {
    let height = height.clamp(1, src.height.max(1));
    let width = (src.width * height / src.height.max(1)).max(1);
    let mut out = FrameBuffer::default();
    out.resize_cleared(width, height, 1.0);
    for y in 0..height {
        let rows = y * src.height / height..((y + 1) * src.height / height);
        for x in 0..width {
            let cols = x * src.width / width..((x + 1) * src.width / width);
            let mut sum = [0u32; 4];
            for sy in rows.clone() {
                for sx in cols.clone() {
                    let i = ((sy * src.width + sx) * 4) as usize;
                    for (s, v) in sum.iter_mut().zip(&src.pixels_pbgra[i..i + 4]) {
                        *s += u32::from(*v);
                    }
                }
            }
            let count = (rows.len() * cols.len()).max(1) as u32;
            let o = ((y * width + x) * 4) as usize;
            for (d, s) in out.pixels_pbgra[o..o + 4].iter_mut().zip(sum) {
                *d = (s / count) as u8;
            }
        }
    }
    out
}

/// A finished load: the state, the height asked for, and the clip.
type Loaded = (VisualState, u32, Option<Clip>);

pub(super) struct Character {
    height: u32,
    /// `None` while a clip loads, `Some(None)` when it cannot be shown.
    clips: Vec<(VisualState, Option<Option<Clip>>)>,
    playing: VisualState,
    started: Instant,
    index: usize,
    /// Changes whenever the playing clip or its height changes.
    key: u64,
    channel: (Sender<Loaded>, Receiver<Loaded>),
}

impl Character {
    pub(super) fn new() -> Self {
        Self {
            height: 0,
            clips: Vec::new(),
            playing: VisualState::Idle,
            started: Instant::now(),
            index: 0,
            key: 1,
            channel: channel(),
        }
    }

    /// Sets the height in device pixels, loading the idle clip at that size.
    pub(super) fn set_height(&mut self, height: u32) {
        if self.height != height {
            self.height = height;
            self.clips.clear();
            self.playing = VisualState::Idle;
            self.key = self.key.wrapping_add(1);
            self.request(VisualState::Idle);
        }
    }

    /// False once the idle animation turned out to be missing or broken.
    pub(super) fn is_available(&self) -> bool {
        !matches!(self.clips.first(), Some((_, Some(None))))
    }

    pub(super) fn frame(&self) -> Option<&FrameBuffer> {
        self.clip(self.playing)?
            .frames
            .get(self.index)
            .map(|f| &f.0)
    }

    /// All frames of the playing clip, or `None` while it loads.
    pub(super) fn frames(&self) -> Option<&[(FrameBuffer, u32)]> {
        Some(&self.clip(self.playing)?.frames)
    }

    pub(super) fn index(&self) -> usize {
        self.index
    }

    /// Changes whenever the playing clip or its height changes.
    pub(super) fn key(&self) -> u64 {
        self.key
    }

    /// Moves to the frame due now for `state`; true when the picture changed.
    /// The previous animation goes on until the one for `state` is decoded.
    pub(super) fn step(&mut self, state: VisualState) -> bool {
        let mut changed = false;
        while let Ok((state, height, clip)) = self.channel.1.try_recv() {
            if height == self.height {
                if let Some(slot) = self.clips.iter_mut().find(|c| c.0 == state) {
                    slot.1 = Some(clip);
                    changed = true;
                    if state == self.playing {
                        self.key = self.key.wrapping_add(1);
                    }
                }
            }
        }
        self.request(state);
        // A state without artwork (a failed turn) shows as idle.
        let wanted = match self.clips.iter().find(|c| c.0 == state) {
            Some((_, Some(None))) => VisualState::Idle,
            Some((_, None)) => self.playing,
            _ => state,
        };
        if wanted != self.playing {
            self.playing = wanted;
            self.started = Instant::now();
            changed = true;
            self.key = self.key.wrapping_add(1);
        }
        let index = self
            .clip(self.playing)
            .map_or(0, |c| c.index_at(self.started.elapsed().as_millis()));
        changed |= index != self.index;
        self.index = index;
        changed
    }

    fn clip(&self, state: VisualState) -> Option<&Clip> {
        self.clips
            .iter()
            .find(|c| c.0 == state)?
            .1
            .as_ref()?
            .as_ref()
    }

    /// Decodes the clip for `state` in the background, once.
    fn request(&mut self, state: VisualState) {
        if self.clips.iter().any(|c| c.0 == state) {
            return;
        }
        let (sender, height) = (self.channel.0.clone(), self.height);
        let worker = std::thread::Builder::new()
            .name("termielle-character".into())
            .spawn(move || {
                let paths = crate::paths::RuntimePaths::current();
                let clip = AssetCatalog::new(paths.asset_roots())
                    .resolve(state)
                    .and_then(|path| {
                        Clip::load(&path, height)
                            .map_err(|e| eprintln!("character animation: {e}"))
                            .ok()
                    });
                let _ = sender.send((state, height, clip.filter(|c| !c.frames.is_empty())));
            });
        self.clips
            .push((state, if worker.is_ok() { None } else { Some(None) }));
    }
}

/// The first frame of a shipped animation, for previews and tests.
#[cfg(test)]
pub(super) fn sample(file: &str, height: u32) -> FrameBuffer {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets")
        .join(file);
    Clip::load(&path, height).unwrap().frames.remove(0).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_animations_decode_and_move() {
        let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets");
        let catalog = AssetCatalog::new(vec![assets]);
        for state in [
            VisualState::Idle,
            VisualState::Thinking,
            VisualState::Working,
            VisualState::NeedsInput,
            VisualState::Ready,
        ] {
            let clip = Clip::load(&catalog.resolve(state).unwrap(), 40).unwrap();
            assert!(clip.frames.len() > 1);
            assert_eq!(clip.frames[0].0.height, 40);
            assert!(
                clip.frames[0].0.pixels_pbgra.iter().any(|v| *v > 0),
                "{state:?} is blank"
            );
            assert!(
                clip.frames.iter().any(|f| f.0 != clip.frames[0].0),
                "{state:?} stands still"
            );
            // It loops: one full length later it is back at the first frame.
            assert_eq!(clip.index_at(0), 0);
            assert_eq!(clip.index_at(u128::from(clip.frames[0].1)), 1);
            assert_eq!(clip.index_at(u128::from(clip.frames.last().unwrap().1)), 0);
        }
    }
}
