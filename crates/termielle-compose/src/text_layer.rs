//! Texts kept on their own layer above a panel's picture, so a changed text
//! can fade out and the new one in without redrawing the panel.

use std::hash::{DefaultHasher, Hasher};
use std::time::Instant;

use windows::Foundation::Size;
use windows::Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat};
use windows::UI::Composition::{CompositionStretch, SpriteVisual, VisualCollection};
use windows::core::Result;
use windows_numerics::{Vector2, Vector3};

use crate::FrameBuffer;
use crate::panel::{ComposeGfx, fade_from, fade_in_after, upload_surface_pixels};
use termielle_motion::current_motion;

/// One text drawn on a transparent picture of its own.
pub struct TextStrip {
    /// The place this text has in the panel, such as the song title.
    pub slot: &'static str,
    /// Names the text. A new key in the same slot fades.
    pub key: u64,
    /// Top-left in physical pixels, relative to the panel's picture.
    pub pos: (i32, i32),
    pub strip: FrameBuffer,
}

impl TextStrip {
    /// Names the drawn pixels: a new colour changes them, but not the key.
    fn look(&self) -> u64 {
        let mut h = DefaultHasher::new();
        h.write_u32(self.strip.width);
        h.write(&self.strip.pixels_pbgra);
        h.finish()
    }
}

struct Shown {
    slot: &'static str,
    key: u64,
    look: u64,
    visual: SpriteVisual,
}

#[derive(Default)]
pub(crate) struct TextLayer {
    shown: Vec<Shown>,
    /// Fading out, with the time at which each is gone.
    leaving: Vec<(SpriteVisual, Instant)>,
}

impl TextLayer {
    pub(crate) fn has(&self, slot: &str) -> bool {
        self.shown.iter().any(|t| t.slot == slot)
    }

    /// Shows exactly `texts` in `kids`. A text fades only when its slot showed
    /// another one before; `marquee_was` and `marquee_is` name the slot whose
    /// text scrolled before and scrolls now.
    pub(crate) fn set(
        &mut self,
        gfx: &ComposeGfx,
        kids: &VisualCollection,
        texts: &[TextStrip],
        marquee_was: Option<&str>,
        marquee_is: Option<&str>,
    ) -> Result<()> {
        let now = Instant::now();
        self.leaving.retain(|(visual, gone)| {
            let keep = now < *gone;
            if !keep {
                detach(visual);
            }
            keep
        });
        let mut before = std::mem::take(&mut self.shown);
        for text in texts {
            let look = text.look();
            let old = before
                .iter()
                .position(|t| t.slot == text.slot)
                .map(|i| before.swap_remove(i));
            let fades = match &old {
                Some(old) => old.key != text.key,
                None => marquee_was == Some(text.slot),
            };
            let visual = match old {
                Some(old) if !fades && old.look == look => old.visual,
                old => {
                    if let Some(old) = old {
                        if fades {
                            self.leave(old.visual);
                        } else {
                            detach(&old.visual);
                        }
                    }
                    let visual = sprite(gfx, &text.strip)?;
                    if fades {
                        arrive(&visual)?;
                    }
                    kids.InsertAtTop(&visual)?;
                    visual
                }
            };
            visual.SetOffset(Vector3 {
                X: text.pos.0 as f32,
                Y: text.pos.1 as f32,
                Z: 0.0,
            })?;
            self.shown.push(Shown {
                slot: text.slot,
                key: text.key,
                look,
                visual,
            });
        }
        for old in before {
            if marquee_is == Some(old.slot) {
                self.leave(old.visual);
            } else {
                detach(&old.visual);
            }
        }
        Ok(())
    }

    /// Fades `visual` out and removes it at a later [`Self::set`].
    pub(crate) fn leave(&mut self, visual: SpriteVisual) {
        let time = current_motion().text_out();
        if time.is_zero() || fade_from(&visual, None, 0.0, time).is_err() {
            detach(&visual);
        } else {
            self.leaving.push((visual, Instant::now() + time));
        }
    }

    /// Hands the texts to `kids`, for a picture that moves away with them.
    pub(crate) fn move_to(&mut self, kids: &VisualCollection) -> Result<()> {
        for (visual, _) in self.leaving.drain(..) {
            detach(&visual);
        }
        for text in self.shown.drain(..) {
            detach(&text.visual);
            kids.InsertAtTop(&text.visual)?;
        }
        Ok(())
    }

    pub(crate) fn clear(&mut self) {
        for text in self.shown.drain(..) {
            detach(&text.visual);
        }
        for (visual, _) in self.leaving.drain(..) {
            detach(&visual);
        }
    }
}

/// Fades a new text in once the old one has left.
pub(crate) fn arrive(visual: &SpriteVisual) -> Result<()> {
    let motion = current_motion();
    fade_in_after(visual, motion.text_out(), motion.text_in())
}

pub(crate) fn detach(visual: &SpriteVisual) {
    if let Ok(kids) = visual.Parent().and_then(|p| p.Children()) {
        let _ = kids.Remove(visual);
    }
}

fn sprite(gfx: &ComposeGfx, strip: &FrameBuffer) -> Result<SpriteVisual> {
    let (w, h) = (strip.width.max(1), strip.height.max(1));
    let visual = gfx.compositor.CreateSpriteVisual()?;
    let surface = gfx.surfaces.CreateDrawingSurface(
        Size {
            Width: w as f32,
            Height: h as f32,
        },
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        DirectXAlphaMode::Premultiplied,
    )?;
    if !strip.pixels_pbgra.is_empty() {
        upload_surface_pixels(&surface, w as i32, h as i32, &strip.pixels_pbgra)?;
    }
    let brush = gfx.compositor.CreateSurfaceBrushWithSurface(&surface)?;
    brush.SetStretch(CompositionStretch::None)?;
    brush.SetHorizontalAlignmentRatio(0.0)?;
    brush.SetVerticalAlignmentRatio(0.0)?;
    visual.SetSize(Vector2 {
        X: w as f32,
        Y: h as f32,
    })?;
    visual.SetBrush(&brush)?;
    Ok(visual)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panel::{ComposeThreadGuard, current_gfx};

    fn text(slot: &'static str, key: u64, ink: u8) -> TextStrip {
        TextStrip {
            slot,
            key,
            pos: (3, 4),
            strip: FrameBuffer {
                width: 2,
                height: 2,
                pixels_pbgra: vec![ink; 16],
                scale: 1.0,
            },
        }
    }

    #[test]
    fn only_a_new_text_in_the_same_slot_fades() {
        let guard = ComposeThreadGuard::new();
        let Some(gfx) = current_gfx() else {
            eprintln!("skipped, no compositor here: {:?}", guard.init_error());
            return;
        };
        let kids = gfx
            .compositor
            .CreateContainerVisual()
            .unwrap()
            .Children()
            .unwrap();
        let mut layer = TextLayer::default();
        let mut show = |texts: &[TextStrip], was, is| {
            layer.set(&gfx, &kids, texts, was, is).unwrap();
            let state = (layer.shown.len(), layer.leaving.len());
            assert_eq!(kids.Count().unwrap() as usize, state.0 + state.1);
            layer.leaving.iter().for_each(|(v, _)| detach(v));
            layer.leaving.clear();
            state
        };
        let fading = usize::from(!current_motion().text_out().is_zero());
        assert_eq!(show(&[text("title", 1, 9)], None, None), (1, 0), "opened");
        assert_eq!(show(&[text("title", 1, 9)], None, None), (1, 0), "same");
        assert_eq!(show(&[text("title", 1, 5)], None, None), (1, 0), "recolour");
        assert_eq!(show(&[text("title", 2, 5)], None, None), (1, fading), "new");
        assert_eq!(show(&[text("other", 3, 5)], None, None), (1, 0), "tab");
        assert_eq!(show(&[], None, Some("other")), (0, fading), "scrolls now");
    }
}
