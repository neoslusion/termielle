//! Lightweight slide+fade drawer animator for Caelestia overlays.
//!
//! Renders zero extra bitmaps: drawers paint their `FrameBuffer` once on open/change,
//! and the 16ms animation tick only updates the layered window's `(x, y)` origin and
//! constant alpha via `UpdateLayeredWindow` (`present_layered`).

use std::time::{Duration, Instant};

const OPEN_MS: u64 = 160;
const CLOSE_MS: u64 = 110;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum AnimState {
    #[default]
    Closed,
    Opening {
        started: Instant,
        from: f32,
    },
    Open,
    Closing {
        started: Instant,
        from: f32,
    },
}

/// Sampled state for one animation frame.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AnimSample {
    /// Eased progress in `[0.0, 1.0]` (`0.0` = tucked off-edge, `1.0` = resting open).
    pub(crate) progress: f32,
    /// Constant layered-window alpha (`0..=255`).
    pub(crate) alpha: u8,
    /// Whether the window should remain visible on screen.
    pub(crate) active: bool,
    /// Whether the 16ms animation timer should stay armed.
    pub(crate) animating: bool,
    /// `true` on the exact frame a closing animation reaches `Closed`.
    pub(crate) just_closed: bool,
}

/// Reusable Material 3 Emphasized Decelerate / Accelerate drawer animator.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DrawerAnimator {
    state: AnimState,
}

impl DrawerAnimator {
    pub(crate) fn open(&mut self) {
        self.open_at(Instant::now());
    }

    pub(crate) fn open_at(&mut self, now: Instant) {
        let cur = self.current_progress(now);
        if matches!(self.state, AnimState::Open | AnimState::Opening { .. }) {
            return;
        }
        self.state = AnimState::Opening {
            started: now,
            from: cur,
        };
    }

    pub(crate) fn close(&mut self) {
        self.close_at(Instant::now());
    }

    pub(crate) fn close_at(&mut self, now: Instant) {
        let cur = self.current_progress(now);
        if matches!(self.state, AnimState::Closed | AnimState::Closing { .. }) {
            return;
        }
        self.state = AnimState::Closing {
            started: now,
            from: cur,
        };
    }

    pub(crate) fn snap_closed(&mut self) {
        self.state = AnimState::Closed;
    }

    /// Logical open intent (`true` when `Opening` or `Open`).
    pub(crate) fn is_open_intent(&self) -> bool {
        matches!(self.state, AnimState::Open | AnimState::Opening { .. })
    }

    /// Whether the drawer is currently visible on screen (including closing glide).
    pub(crate) fn is_active(&self) -> bool {
        !matches!(self.state, AnimState::Closed)
    }

    pub(crate) fn is_animating(&self) -> bool {
        matches!(
            self.state,
            AnimState::Opening { .. } | AnimState::Closing { .. }
        )
    }

    pub(crate) fn sample(&mut self) -> AnimSample {
        self.sample_at(Instant::now())
    }

    pub(crate) fn sample_at(&mut self, now: Instant) -> AnimSample {
        match self.state {
            AnimState::Closed => AnimSample {
                progress: 0.0,
                alpha: 0,
                active: false,
                animating: false,
                just_closed: false,
            },
            AnimState::Open => AnimSample {
                progress: 1.0,
                alpha: 255,
                active: true,
                animating: false,
                just_closed: false,
            },
            AnimState::Opening { started, from } => {
                let raw = (now.saturating_duration_since(started).as_secs_f32()
                    / Duration::from_millis(OPEN_MS).as_secs_f32())
                .clamp(0.0, 1.0);
                let eased = emphasized_decelerate(raw);
                let progress = (from + (1.0 - from) * eased).clamp(0.0, 1.0);
                if raw >= 1.0 {
                    self.state = AnimState::Open;
                    AnimSample {
                        progress: 1.0,
                        alpha: 255,
                        active: true,
                        animating: false,
                        just_closed: false,
                    }
                } else {
                    AnimSample {
                        progress,
                        alpha: ((progress * 255.0).round() as u8).max(16),
                        active: true,
                        animating: true,
                        just_closed: false,
                    }
                }
            }
            AnimState::Closing { started, from } => {
                let raw = (now.saturating_duration_since(started).as_secs_f32()
                    / Duration::from_millis(CLOSE_MS).as_secs_f32())
                .clamp(0.0, 1.0);
                let eased = emphasized_accelerate(raw);
                let progress = (from * (1.0 - eased)).clamp(0.0, 1.0);
                if raw >= 1.0 {
                    self.state = AnimState::Closed;
                    AnimSample {
                        progress: 0.0,
                        alpha: 0,
                        active: false,
                        animating: false,
                        just_closed: true,
                    }
                } else {
                    AnimSample {
                        progress,
                        alpha: ((progress * 255.0).round() as u8).max(8),
                        active: true,
                        animating: true,
                        just_closed: false,
                    }
                }
            }
        }
    }

    fn current_progress(&self, now: Instant) -> f32 {
        match self.state {
            AnimState::Closed => 0.0,
            AnimState::Open => 1.0,
            AnimState::Opening { started, from } => {
                let raw = (now.saturating_duration_since(started).as_secs_f32()
                    / Duration::from_millis(OPEN_MS).as_secs_f32())
                .clamp(0.0, 1.0);
                (from + (1.0 - from) * emphasized_decelerate(raw)).clamp(0.0, 1.0)
            }
            AnimState::Closing { started, from } => {
                let raw = (now.saturating_duration_since(started).as_secs_f32()
                    / Duration::from_millis(CLOSE_MS).as_secs_f32())
                .clamp(0.0, 1.0);
                (from * (1.0 - emphasized_accelerate(raw))).clamp(0.0, 1.0)
            }
        }
    }
}

/// Computes the physical-pixel slide offset (`0` at resting open, `slide_dp * scale` at closed).
#[inline]
pub(crate) fn slide_offset_px(progress: f32, slide_dp: f32, scale: f32) -> i32 {
    ((1.0 - progress.clamp(0.0, 1.0)) * slide_dp * scale).round() as i32
}

/// Material 3 Emphasized Decelerate approximation: snappy arrival with smooth settle.
#[inline]
fn emphasized_decelerate(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

/// Material 3 Emphasized Accelerate approximation: clean exit glide.
#[inline]
fn emphasized_accelerate(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    c * c * c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawer_animator_eases_smoothly_and_handles_mid_flight_interrupt() {
        let t0 = Instant::now();
        let mut anim = DrawerAnimator::default();
        assert!(!anim.is_active());

        anim.open_at(t0);
        let mid = anim.sample_at(t0 + Duration::from_millis(60));
        assert!(mid.active && mid.animating);
        assert!(mid.progress > 0.3 && mid.progress < 0.99);
        assert!(mid.alpha > 80 && mid.alpha < 255);

        // Interrupt mid-open to close: progress must never jump above `mid.progress`.
        let t_int = t0 + Duration::from_millis(60);
        anim.close_at(t_int);
        let closing = anim.sample_at(t_int + Duration::from_millis(40));
        assert!(closing.active && closing.animating);
        assert!(closing.progress <= mid.progress);

        let done = anim.sample_at(t_int + Duration::from_millis(120));
        assert!(!done.active && !done.animating && done.just_closed);
        assert_eq!(done.alpha, 0);
    }
}
