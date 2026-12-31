//! Pure-Rust analytical spring math and motion tokens for Termielle overlays
//! and the Dynamic Island.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::time::Duration;

pub mod drawer;
pub mod spring2d;
pub mod track;

pub use drawer::{
    AnimSample, Animated, CLOSE_SPRING, DrawerAnimator, OPEN_SPRING, Spring, SpringState,
    slide_offset_px,
};
pub use spring2d::Spring2D;
pub use track::{CubicBezier, Timing, Track};

static ANIMATIONS_ENABLED: OnceLock<fn() -> bool> = OnceLock::new();
static MOTION_STYLE: AtomicU8 = AtomicU8::new(Style::Springy as u8);
static MOTION_SPEED: AtomicU8 = AtomicU8::new(Speed::Normal as u8);
/// An `f32` as bits.
static MOTION_SCALE: AtomicU32 = AtomicU32::new(1.0_f32.to_bits());

/// Registers the host process's probe for whether animations should run
/// (for example checking Windows client-area animation settings and game mode).
pub fn set_animations_enabled_probe(probe: fn() -> bool) {
    let _ = ANIMATIONS_ENABLED.set(probe);
}

/// Returns `true` when animations should run; defaults to `true` before a probe
/// is registered.
pub fn animations_enabled() -> bool {
    ANIMATIONS_ENABLED.get().is_none_or(|probe| probe())
}

/// Overall spring character across all shell surfaces (adapted from Smooth).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Style {
    #[default]
    Springy = 0,
    Calm = 1,
}

impl Style {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Calm,
            _ => Self::Springy,
        }
    }
}

/// Global tempo multiplier for springs and durations (adapted from Smooth).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Speed {
    Relaxed = 0,
    #[default]
    Normal = 1,
    Snappy = 2,
}

impl Speed {
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Relaxed,
            2 => Self::Snappy,
            _ => Self::Normal,
        }
    }
}

/// Unified motion tokens driving every spring and transition duration in the shell.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Motion {
    pub style: Style,
    pub speed: Speed,
    /// Stretches every duration; 2 takes twice as long.
    pub scale: f32,
    pub reduced: bool,
}

impl Default for Motion {
    fn default() -> Self {
        Self {
            style: Style::default(),
            speed: Speed::default(),
            scale: 1.0,
            reduced: false,
        }
    }
}

impl Motion {
    fn k(&self) -> f32 {
        let speed = match self.speed {
            Speed::Relaxed => 0.72,
            Speed::Normal => 1.0,
            Speed::Snappy => 1.4,
        };
        speed / self.scale
    }

    fn spring(&self, omega: f32, zeta: f32) -> Option<Spring> {
        if self.reduced {
            return None;
        }
        let zeta = if self.style == Style::Calm { 1.0 } else { zeta };
        Some(Spring::new(omega * self.k(), zeta))
    }

    fn time(&self, ms: f32) -> Duration {
        if self.reduced {
            Duration::ZERO
        } else {
            Duration::from_secs_f32(ms / 1000.0 / self.k())
        }
    }

    /// Panel open / island expansion spring.
    pub fn panel(&self) -> Option<Spring> {
        self.spring(22.0, 0.84)
    }

    /// Critically damped retreat spring (never overshoots on exit).
    pub fn retreat(&self) -> Option<Spring> {
        self.spring(26.0, 1.0)
    }

    /// Gliding selection/workspace highlight spring.
    pub fn follow(&self) -> Option<Spring> {
        self.spring(30.0, 0.90)
    }

    /// Tactile hover/press/squeeze feedback spring.
    pub fn feedback(&self) -> Option<Spring> {
        self.spring(32.0, 1.0)
    }

    /// Playful impulse spring (volume/alert dip).
    pub fn bounce(&self) -> Option<Spring> {
        self.spring(25.0, 0.48)
    }

    pub fn content_in(&self) -> Duration {
        self.time(140.0)
    }

    pub fn content_out(&self) -> Duration {
        self.time(95.0)
    }

    /// A changed text leaving, then its replacement arriving.
    pub fn text_out(&self) -> Duration {
        self.time(150.0)
    }

    pub fn text_in(&self) -> Duration {
        self.time(200.0)
    }

    pub fn bloom(&self) -> Duration {
        self.time(420.0)
    }

    /// Squash-and-stretch hop duration (`ZERO` in `Calm` style).
    pub fn hop(&self) -> Duration {
        if self.style == Style::Calm {
            Duration::ZERO
        } else {
            self.time(520.0)
        }
    }

    /// Soft radial glow pulse at a screen edge touch point.
    pub fn edge_touch(&self) -> Duration {
        self.time(360.0)
    }
}

/// Sets the active global motion style, speed and duration scale (above 0).
pub fn set_motion_config(style: Style, speed: Speed, scale: f32) {
    MOTION_STYLE.store(style as u8, Ordering::Relaxed);
    MOTION_SPEED.store(speed as u8, Ordering::Relaxed);
    MOTION_SCALE.store(scale.to_bits(), Ordering::Relaxed);
}

/// Returns the active [`Motion`] token set for the current style, speed, and
/// OS reduced-motion probe.
pub fn current_motion() -> Motion {
    Motion {
        style: Style::from_u8(MOTION_STYLE.load(Ordering::Relaxed)),
        speed: Speed::from_u8(MOTION_SPEED.load(Ordering::Relaxed)),
        scale: f32::from_bits(MOTION_SCALE.load(Ordering::Relaxed)),
        reduced: !animations_enabled(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calm_clamps_overshoot_and_disables_hop() {
        let springy = Motion {
            style: Style::Springy,
            ..Default::default()
        };
        let calm = Motion {
            style: Style::Calm,
            ..Default::default()
        };
        assert!(springy.panel().unwrap().overshoot() > 0.0);
        assert_eq!(calm.panel().unwrap().overshoot(), 0.0);
        assert_eq!(calm.bounce().unwrap().overshoot(), 0.0);
        assert!(springy.hop() > Duration::ZERO);
        assert!(calm.hop().is_zero());
    }

    #[test]
    fn speed_scales_frequencies_and_durations() {
        let relaxed = Motion {
            speed: Speed::Relaxed,
            ..Default::default()
        };
        let normal = Motion::default();
        let snappy = Motion {
            speed: Speed::Snappy,
            ..Default::default()
        };
        assert!(snappy.panel().unwrap().omega > normal.panel().unwrap().omega);
        assert!(normal.panel().unwrap().omega > relaxed.panel().unwrap().omega);
        assert!(snappy.content_in() < normal.content_in());
        assert!(normal.content_in() < relaxed.content_in());
        let doubled = Motion {
            scale: 2.0,
            ..Default::default()
        };
        assert_eq!(
            doubled.content_in().as_millis(),
            (normal.content_in() * 2).as_millis()
        );
    }

    #[test]
    fn reduced_motion_returns_none_and_zero() {
        let reduced = Motion {
            reduced: true,
            ..Default::default()
        };
        assert!(reduced.panel().is_none());
        assert!(reduced.retreat().is_none());
        assert!(reduced.follow().is_none());
        assert!(reduced.feedback().is_none());
        assert!(reduced.bounce().is_none());
        assert!(reduced.content_in().is_zero());
        assert!(reduced.content_out().is_zero());
        assert!(reduced.bloom().is_zero());
        assert!(reduced.hop().is_zero());
        assert!(reduced.edge_touch().is_zero());
    }
}
