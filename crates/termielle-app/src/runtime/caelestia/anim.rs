//! Analytical velocity-preserving spring animator for Caelestia overlays.
//!
//! Models damped harmonic oscillators analytically (following Smooth's
//! `crates/motion`) so interrupted open/close transitions preserve both exact
//! position and velocity with zero jumps. Layered fallback surfaces sample this
//! animator on each tick; `Windows.UI.Composition` surfaces (`compose.rs`)
//! hand the exact same `(omega, zeta, initial_value, initial_velocity, target)`
//! parameters directly to DWM for native-Hz compositor animations.

use std::time::{Duration, Instant};

use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};

/// Snappy arrival with subtle (~0.8%) spring settle.
pub(crate) const OPEN_SPRING: Spring = Spring::new(22.0, 0.84);
/// Critically damped retreat: fast exit with zero overshoot.
pub(crate) const CLOSE_SPRING: Spring = Spring::new(26.0, 1.0);
/// Envelope threshold at which a spring is considered settled.
const SETTLE_EPS: f32 = 0.0005;

/// A unit-mass damped harmonic oscillator. `omega` is the undamped angular
/// frequency in rad/s; `zeta` is the damping ratio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Spring {
    pub(crate) omega: f32,
    pub(crate) zeta: f32,
}

impl Spring {
    pub(crate) const fn new(omega: f32, zeta: f32) -> Self {
        Self { omega, zeta }
    }

    /// What Windows `CreateSpringScalarAnimation::SetPeriod` calls `Period`.
    /// Despite the name, it is `1 / omega` (measured empirically by Smooth).
    pub(crate) fn period(&self) -> Duration {
        Duration::from_secs_f32(1.0 / self.omega)
    }

    /// Exact analytical position and velocity `t` seconds after starting at
    /// `x0` with velocity `v0` heading toward `target`.
    pub(crate) fn sample(&self, x0: f32, v0: f32, target: f32, t: f32) -> (f32, f32) {
        if !t.is_finite() || t <= 0.0 {
            return (x0, v0);
        }
        let w = f64::from(self.omega);
        let z = f64::from(self.zeta);
        let t = f64::from(t);
        let d = f64::from(x0 - target);
        let v0 = f64::from(v0);
        if (z - 1.0).abs() < 1e-3 {
            let c = v0 + w * d;
            let e = (-w * t).exp();
            let x = f64::from(target) + (d + c * t) * e;
            let v = (c - w * (d + c * t)) * e;
            return (x as f32, v as f32);
        }
        if z < 1.0 {
            let wd = w * (1.0 - z * z).sqrt();
            let e = (-z * w * t).exp();
            let b = (v0 + z * w * d) / wd;
            let (s, c) = (wd * t).sin_cos();
            let x = e * (d * c + b * s);
            let v = -z * w * x + e * wd * (b * c - d * s);
            return ((f64::from(target) + x) as f32, v as f32);
        }
        let q = w * (z * z - 1.0).sqrt();
        let r1 = -z * w + q;
        let r2 = -z * w - q;
        let c2 = (v0 - r1 * d) / (r2 - r1);
        let c1 = d - c2;
        let e1 = (r1 * t).exp();
        let e2 = (r2 * t).exp();
        let x = f64::from(target) + c1 * e1 + c2 * e2;
        let v = c1 * r1 * e1 + c2 * r2 * e2;
        (x as f32, v as f32)
    }

    /// Time in seconds until the exponential envelope drops within `eps`.
    pub(crate) fn settle(&self, eps: f32) -> f32 {
        let decay = if self.zeta <= 1.0 {
            self.zeta * self.omega
        } else {
            self.omega * (self.zeta - (self.zeta * self.zeta - 1.0).sqrt())
        };
        -eps.ln() / decay
    }

    /// Peak fractional overshoot of a step response from rest.
    #[cfg(test)]
    pub(crate) fn overshoot(&self) -> f32 {
        if self.zeta >= 1.0 {
            0.0
        } else {
            (-self.zeta * std::f32::consts::PI / (1.0 - self.zeta * self.zeta).sqrt()).exp()
        }
    }
}

/// A scalar value driven by an analytical spring. Mirrors what the compositor
/// runs so mid-flight retargeting preserves exact position and velocity without
/// querying the compositor.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Animated {
    pub(crate) spring: Spring,
    from: f32,
    velocity: f32,
    target: f32,
    start: Instant,
    instant: bool,
}

impl Animated {
    pub(crate) fn new(value: f32) -> Self {
        Self {
            spring: OPEN_SPRING,
            from: value,
            velocity: 0.0,
            target: value,
            start: Instant::now(),
            instant: true,
        }
    }

    pub(crate) fn target(&self) -> f32 {
        self.target
    }

    pub(crate) fn at(&self, now: Instant) -> (f32, f32) {
        if self.instant {
            return (self.target, 0.0);
        }
        let t = now.saturating_duration_since(self.start).as_secs_f32();
        if t > self.spring.settle(SETTLE_EPS) {
            return (self.target, 0.0);
        }
        self.spring.sample(self.from, self.velocity, self.target, t)
    }

    #[cfg(test)]
    pub(crate) fn value(&self, now: Instant) -> f32 {
        self.at(now).0
    }

    pub(crate) fn settled(&self, now: Instant) -> bool {
        self.instant
            || now.saturating_duration_since(self.start).as_secs_f32()
                > self.spring.settle(SETTLE_EPS)
    }

    /// Time remaining until the value stays within `eps` of its target.
    pub(crate) fn left(&self, now: Instant, eps: f32) -> Duration {
        if self.settled(now) {
            return Duration::ZERO;
        }
        let gone = now.saturating_duration_since(self.start).as_secs_f32();
        const STEP: f32 = 0.004;
        let steps = ((self.spring.settle(SETTLE_EPS) - gone) / STEP).max(0.0) as u32;
        let far = |i: &u32| {
            (self
                .spring
                .sample(
                    self.from,
                    self.velocity,
                    self.target,
                    gone + *i as f32 * STEP,
                )
                .0
                - self.target)
                .abs()
                > eps
        };
        (0..=steps).rev().find(far).map_or(Duration::ZERO, |i| {
            Duration::from_secs_f32((i + 1) as f32 * STEP)
        })
    }

    pub(crate) fn set(&mut self, value: f32) {
        *self = Self {
            target: value,
            from: value,
            velocity: 0.0,
            instant: true,
            ..*self
        };
    }

    /// Retargets toward `target`, keeping current position and velocity.
    /// Passing `None` snaps immediately (reduced motion). Returns the initial
    /// velocity used by the new motion.
    pub(crate) fn go(&mut self, now: Instant, target: f32, spring: Option<Spring>) -> f32 {
        let Some(spring) = spring else {
            self.set(target);
            return 0.0;
        };
        let (x, v) = self.at(now);
        *self = Self {
            spring,
            from: x,
            velocity: v,
            target,
            start: now,
            instant: (x - target).abs() < 1e-4 && v.abs() < 1e-3,
        };
        v
    }
}

/// Returns `true` when Windows client-area animations are enabled and Termielle
/// game mode is off.
pub(crate) fn system_animations_enabled() -> bool {
    if super::game_mode() {
        return false;
    }
    let mut enabled = windows::core::BOOL(1);
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();
    !ok || enabled.as_bool()
}

/// Snapshot of the spring for handing off to `Windows.UI.Composition`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SpringState {
    pub(crate) progress: f32,
    pub(crate) velocity: f32,
    pub(crate) target: f32,
    pub(crate) spring: Option<Spring>,
    pub(crate) remaining: Duration,
}

/// Sampled state for one animation frame (layered fallback path).
#[derive(Clone, Copy, Debug)]
pub(crate) struct AnimSample {
    /// Spring progress (`0.0` = tucked off-edge, `1.0` = resting open; may
    /// slightly overshoot on open).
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

/// Velocity-preserving analytical spring drawer animator.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DrawerAnimator {
    value: Animated,
    open_intent: bool,
    active: bool,
    generation: u64,
    reduced_motion: Option<bool>,
}

impl Default for DrawerAnimator {
    fn default() -> Self {
        Self::new()
    }
}

impl DrawerAnimator {
    pub(crate) fn new() -> Self {
        Self {
            value: Animated::new(0.0),
            open_intent: false,
            active: false,
            generation: 0,
            reduced_motion: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_reduced_motion(reduced: bool) -> Self {
        Self {
            reduced_motion: Some(reduced),
            ..Self::new()
        }
    }

    fn effective_spring(&self, spring: Spring) -> Option<Spring> {
        let reduced = self
            .reduced_motion
            .unwrap_or_else(|| !system_animations_enabled());
        (!reduced).then_some(spring)
    }

    /// Monotonic counter incremented on every state transition (`open`, `close`,
    /// `snap_closed`) so compositor surfaces only push new animations on change.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn open(&mut self) {
        self.open_at(Instant::now());
    }

    pub(crate) fn open_at(&mut self, now: Instant) {
        if self.open_intent && self.active {
            return;
        }
        let spring = self.effective_spring(OPEN_SPRING);
        self.open_intent = true;
        self.active = true;
        self.value.go(now, 1.0, spring);
        self.generation = self.generation.wrapping_add(1);
    }

    pub(crate) fn close(&mut self) {
        self.close_at(Instant::now());
    }

    pub(crate) fn close_at(&mut self, now: Instant) {
        if !self.open_intent {
            return;
        }
        let spring = self.effective_spring(CLOSE_SPRING);
        self.open_intent = false;
        self.value.go(now, 0.0, spring);
        self.generation = self.generation.wrapping_add(1);
    }

    pub(crate) fn snap_closed(&mut self) {
        self.open_intent = false;
        self.active = false;
        self.value.set(0.0);
        self.generation = self.generation.wrapping_add(1);
    }

    /// Logical open intent (`true` when opening or open).
    pub(crate) fn is_open_intent(&self) -> bool {
        self.open_intent
    }

    /// Whether the drawer is currently visible on screen (including closing glide).
    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.is_animating_at(Instant::now())
    }

    pub(crate) fn is_animating_at(&self, now: Instant) -> bool {
        self.active && !self.value.settled(now)
    }

    /// Current analytical spring state for handing off to `Windows.UI.Composition`.
    pub(crate) fn spring_state_at(&self, now: Instant) -> SpringState {
        let (progress, velocity) = self.value.at(now);
        let spring = if self.open_intent {
            self.effective_spring(OPEN_SPRING)
        } else {
            self.effective_spring(CLOSE_SPRING)
        };
        let remaining = if spring.is_some() {
            self.value.left(now, 0.002)
        } else {
            Duration::ZERO
        };
        SpringState {
            progress,
            velocity,
            target: self.value.target(),
            spring,
            remaining,
        }
    }

    pub(crate) fn sample(&mut self) -> AnimSample {
        self.sample_at(Instant::now())
    }

    pub(crate) fn sample_at(&mut self, now: Instant) -> AnimSample {
        if !self.active {
            return AnimSample {
                progress: 0.0,
                alpha: 0,
                active: false,
                animating: false,
                just_closed: false,
            };
        }
        let (progress, velocity) = self.value.at(now);
        let settled = self.value.settled(now);
        if self.open_intent {
            if settled {
                self.value.set(1.0);
                AnimSample {
                    progress: 1.0,
                    alpha: 255,
                    active: true,
                    animating: false,
                    just_closed: false,
                }
            } else {
                let alpha_p = progress.clamp(0.0, 1.0);
                AnimSample {
                    progress,
                    alpha: ((alpha_p * 255.0).round() as u8).max(16),
                    active: true,
                    animating: true,
                    just_closed: false,
                }
            }
        } else if settled || (progress <= 0.005 && velocity <= 0.0) {
            self.active = false;
            self.value.set(0.0);
            AnimSample {
                progress: 0.0,
                alpha: 0,
                active: false,
                animating: false,
                just_closed: true,
            }
        } else {
            let alpha_p = progress.clamp(0.0, 1.0);
            AnimSample {
                progress,
                alpha: ((alpha_p * 255.0).round() as u8).max(8),
                active: true,
                animating: true,
                just_closed: false,
            }
        }
    }
}

/// Computes the physical-pixel slide offset (`0` at resting open, `slide_dp * scale` at closed).
/// Permits gentle physical overshoot from the analytical spring.
#[inline]
pub(crate) fn slide_offset_px(progress: f32, slide_dp: f32, scale: f32) -> i32 {
    ((1.0 - progress.clamp(-0.1, 1.15)) * slide_dp * scale).round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn velocity_is_the_derivative() {
        for z in [0.5, 0.84, 1.0, 1.6] {
            let s = Spring::new(18.0, z);
            let h = 1e-3;
            for t in [0.03f32, 0.12, 0.35] {
                let d = (s.sample(0.2, -1.5, 1.0, t + h).0 - s.sample(0.2, -1.5, 1.0, t - h).0)
                    / (2.0 * h);
                assert!(
                    (d - s.sample(0.2, -1.5, 1.0, t).1).abs() < 0.05,
                    "zeta {z} t {t}"
                );
            }
        }
    }

    #[test]
    fn overshoot_matches_formula_and_close_never_overshoots() {
        let peak = (0..2000)
            .map(|i| OPEN_SPRING.sample(0.0, 0.0, 1.0, i as f32 / 1000.0).0)
            .fold(0.0, f32::max);
        assert!((peak - 1.0 - OPEN_SPRING.overshoot()).abs() < 1e-3);
        assert_eq!(CLOSE_SPRING.overshoot(), 0.0);
        let close_min = (0..1000)
            .map(|i| CLOSE_SPRING.sample(1.0, 0.0, 0.0, i as f32 / 1000.0).0)
            .fold(1.0, f32::min);
        assert!(close_min >= -1e-5, "close must never overshoot past 0");
    }

    #[test]
    fn drawer_animator_preserves_velocity_on_mid_flight_interrupt() {
        let t0 = Instant::now();
        let mut anim = DrawerAnimator::with_reduced_motion(false);
        assert!(!anim.is_active());
        let g0 = anim.generation();

        anim.open_at(t0);
        assert_eq!(anim.generation(), g0 + 1);
        let t_int = t0 + Duration::from_millis(45);
        let before = anim.spring_state_at(t_int);
        assert!(before.progress > 0.1 && before.progress < 0.95);
        assert!(before.velocity > 0.0);

        // Interrupt mid-open to close: position and positive velocity are preserved (C1 continuous).
        anim.close_at(t_int);
        assert_eq!(anim.generation(), g0 + 2);
        let after = anim.spring_state_at(t_int);
        assert!((after.progress - before.progress).abs() < 1e-4);
        assert!((after.velocity - before.velocity).abs() < 1e-3);
        assert_eq!(after.target, 0.0);

        let mid_close = anim.sample_at(t_int + Duration::from_millis(80));
        assert!(mid_close.active && mid_close.animating);
        assert!(mid_close.progress < before.progress);

        let done = anim.sample_at(t_int + Duration::from_millis(600));
        assert!(!done.active && !done.animating && done.just_closed);
        assert_eq!(done.alpha, 0);
        assert_eq!(done.progress, 0.0);
    }

    #[test]
    fn reduced_motion_snaps_immediately() {
        let t0 = Instant::now();
        let mut anim = DrawerAnimator::with_reduced_motion(true);
        anim.open_at(t0);
        let open = anim.sample_at(t0);
        assert!(open.active && !open.animating);
        assert_eq!(open.progress, 1.0);
        assert_eq!(open.alpha, 255);
        assert!(anim.spring_state_at(t0).spring.is_none());

        anim.close_at(t0);
        let closed = anim.sample_at(t0);
        assert!(!closed.active && !closed.animating && closed.just_closed);
        assert_eq!(closed.progress, 0.0);
    }

    #[test]
    fn left_predicts_settle_duration() {
        let t0 = Instant::now();
        for z in [0.5, 0.84, 1.0, 1.6] {
            let mut a = Animated::new(0.0);
            assert_eq!(a.left(t0, 0.002), Duration::ZERO);
            a.go(t0, 1.0, Some(Spring::new(22.0, z)));
            let there = a.left(t0, 0.002);
            assert!((a.value(t0 + there - Duration::from_millis(4)) - 1.0).abs() > 0.002);
            for ms in (0..500).step_by(10) {
                assert!(
                    (a.value(t0 + there + Duration::from_millis(ms)) - 1.0).abs() <= 0.002,
                    "zeta {z} ms {ms}"
                );
            }
        }
    }
}
