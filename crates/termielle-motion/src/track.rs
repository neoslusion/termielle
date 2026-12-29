//! A value that moves along a spring or a timed bezier curve.

use std::time::{Duration, Instant};

use crate::{Animated, Spring};

/// A CSS-style timing curve from (0, 0) to (1, 1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CubicBezier {
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
}

impl CubicBezier {
    /// `x` is time and must not run backwards, so it is kept in 0..=1.
    pub fn new([x1, y1, x2, y2]: [f32; 4]) -> Self {
        Self {
            x1: x1.clamp(0.0, 1.0),
            y1,
            x2: x2.clamp(0.0, 1.0),
            y2,
        }
    }

    /// The progress at `time` (0..=1); it may pass 1 on the way.
    pub fn ease(&self, time: f32) -> f32 {
        if time <= 0.0 {
            return 0.0;
        }
        if time >= 1.0 {
            return 1.0;
        }
        let along = |a: f32, b: f32, t: f32| {
            let u = 1.0 - t;
            3.0 * u * u * t * a + 3.0 * u * t * t * b + t * t * t
        };
        let (mut low, mut high) = (0.0_f32, 1.0_f32);
        for _ in 0..20 {
            let mid = (low + high) / 2.0;
            if along(self.x1, self.x2, mid) < time {
                low = mid;
            } else {
                high = mid;
            }
        }
        along(self.y1, self.y2, (low + high) / 2.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Timing {
    Spring(Spring),
    Curve(CubicBezier, Duration),
}

#[derive(Clone, Copy, Debug)]
pub enum Track {
    Spring(Animated),
    Curve {
        from: f32,
        to: f32,
        start: Instant,
        curve: CubicBezier,
        duration: Duration,
    },
}

impl Track {
    pub fn new(value: f32) -> Self {
        Self::Spring(Animated::new(value))
    }

    pub fn at(&self, now: Instant) -> f32 {
        match self {
            Self::Spring(spring) => spring.at(now).0,
            Self::Curve {
                from,
                to,
                start,
                curve,
                duration,
            } => {
                let gone = now.saturating_duration_since(*start).as_secs_f32();
                let time = gone / duration.as_secs_f32().max(f32::EPSILON);
                from + (to - from) * curve.ease(time)
            }
        }
    }

    /// Heads for `target` from the current position. A spring also keeps the
    /// speed of a spring it takes over from. `None` jumps there.
    pub fn go(&mut self, now: Instant, target: f32, timing: Option<Timing>) {
        let from = self.at(now);
        match timing {
            None => *self = Self::new(target),
            Some(Timing::Spring(spring)) => {
                let mut value = match self {
                    Self::Spring(value) => *value,
                    Self::Curve { .. } => Animated::new(from),
                };
                value.go(now, target, Some(spring));
                *self = Self::Spring(value);
            }
            Some(Timing::Curve(curve, duration)) => {
                *self = Self::Curve {
                    from,
                    to: target,
                    start: now,
                    curve,
                    duration,
                };
            }
        }
    }

    /// Time until the value stays within `eps` of its target.
    pub fn left(&self, now: Instant, eps: f32) -> Duration {
        match self {
            Self::Spring(spring) => spring.left(now, eps),
            Self::Curve { from, to, .. } if (from - to).abs() <= eps => Duration::ZERO,
            Self::Curve {
                start, duration, ..
            } => (*start + *duration).saturating_duration_since(now),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_curve_takes_its_time_and_can_be_redirected_without_a_jump() {
        let linear = CubicBezier::new([0.0, 0.0, 1.0, 1.0]);
        let overshoot = CubicBezier::new([0.05, 0.9, 0.1, 1.05]);
        assert!((linear.ease(0.3) - 0.3).abs() < 1e-3);
        assert!((1..100).any(|i| overshoot.ease(i as f32 / 100.0) > 1.0));

        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut track = Track::new(0.0);
        track.go(start, 1.0, Some(Timing::Curve(linear, ms(400))));
        assert_eq!(track.left(start + ms(100), 0.01), ms(300));
        let midway = start + ms(200);
        let before = track.at(midway);
        assert!((before - 0.5).abs() < 1e-3);
        track.go(midway, 0.0, Some(Timing::Spring(Spring::new(26.0, 1.0))));
        assert!((track.at(midway) - before).abs() < 1e-3, "no jump");
        assert_eq!(track.at(midway + Duration::from_secs(2)), 0.0);
    }
}
