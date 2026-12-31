//! Whole-PC CPU use, counted as Task Manager counts it.
//!
//! Windows has two numbers. "Processor Time" is how long the CPU was busy;
//! "Processor Utility" also weighs how fast it ran, and is the one Task
//! Manager shows. With turbo speeds the first reads about half the second.

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PdhAddEnglishCounterW,
    PdhCollectQueryData, PdhGetFormattedCounterValue, PdhOpenQueryW,
};
use windows::core::{PCWSTR, w};

/// Shortest time between two readings; a little under the shell's one-second
/// tick, so a tick that comes early still counts.
const INTERVAL: Duration = Duration::from_millis(900);
/// Readings averaged into the shown number.
const READINGS: usize = 3;

/// CPU use averaged over the last few seconds. Readings are spaced out however
/// often the dashboard redraws: over a few milliseconds, one short burst of
/// work would show as a huge number.
#[derive(Default)]
pub(super) struct CpuMeter {
    last: Option<Instant>,
    readings: VecDeque<f64>,
    /// `None` until a full interval was measured, about a second after opening.
    pub(super) pct: Option<u32>,
}

impl CpuMeter {
    pub(super) fn update(&mut self, now: Instant) {
        if let Some(counter) = COUNTER.get().and_then(Option::as_ref) {
            self.update_with(now, || counter.read());
        }
    }

    /// `read` gives the CPU use since the call before it.
    fn update_with(&mut self, now: Instant, read: impl FnOnce() -> Option<f64>) {
        if self
            .last
            .is_some_and(|at| now.duration_since(at) < INTERVAL)
        {
            return;
        }
        let value = read();
        // The first reading reaches back to before the dashboard opened.
        if self.last.replace(now).is_none() {
            return;
        }
        let Some(value) = value else {
            return;
        };
        if self.readings.len() == READINGS {
            self.readings.pop_front();
        }
        self.readings.push_back(value);
        let mean = self.readings.iter().sum::<f64>() / self.readings.len() as f64;
        self.pct = Some(mean.round().clamp(0.0, 100.0) as u32);
    }
}

static COUNTER: OnceLock<Option<Counter>> = OnceLock::new();

/// Opens the counter on its own thread: the first open in a process takes
/// about 0.1 s, which would hold up the shell.
pub(super) fn prepare() {
    std::thread::spawn(|| {
        COUNTER.get_or_init(|| {
            Counter::open()
                .inspect_err(|code| eprintln!("CPU use unavailable: PDH error {code:#x}"))
                .ok()
        });
    });
}

/// Kept for the life of the process.
struct Counter {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

// SAFETY: PDH handles are not tied to a thread, and PDH locks each query.
unsafe impl Send for Counter {}
unsafe impl Sync for Counter {}

impl Counter {
    fn open() -> Result<Self, u32> {
        let check = |code: u32| if code == 0 { Ok(()) } else { Err(code) };
        let mut query = PDH_HQUERY::default();
        let mut counter = PDH_HCOUNTER::default();
        unsafe {
            check(PdhOpenQueryW(PCWSTR::null(), 0, &raw mut query))?;
            check(PdhAddEnglishCounterW(
                query,
                w!(r"\Processor Information(_Total)\% Processor Utility"),
                0,
                &raw mut counter,
            ))?;
            check(PdhCollectQueryData(query))?;
        }
        Ok(Self { query, counter })
    }

    fn read(&self) -> Option<f64> {
        let mut value = PDH_FMT_COUNTERVALUE::default();
        unsafe {
            if PdhCollectQueryData(self.query) != 0
                || PdhGetFormattedCounterValue(self.counter, PDH_FMT_DOUBLE, None, &raw mut value)
                    != 0
            {
                return None;
            }
            Some(value.Anonymous.doubleValue)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redraws_do_not_disturb_the_cpu_average() {
        let start = Instant::now();
        let mut meter = CpuMeter::default();
        let mut at = |ms: u64, use_pct: f64| {
            meter.update_with(start + Duration::from_millis(ms), || Some(use_pct));
            meter.pct
        };
        assert_eq!(at(0, 90.0), None, "covers the time before opening");
        assert_eq!(at(20, 100.0), None, "a redraw 20 ms later is not a reading");
        assert_eq!(at(1000, 10.0), Some(10));
        assert_eq!(at(1030, 100.0), Some(10), "a busy 30 ms is not 100%");
        assert_eq!(at(2000, 50.0), Some(30), "averaged: 10% then 50%");
        assert_eq!(at(3000, 0.0), Some(20));
        assert_eq!(at(4000, 1.0), Some(17), "the first second has left");
    }

    #[test]
    fn windows_has_task_managers_counter() {
        let counter = Counter::open().expect("open the counter");
        std::thread::sleep(Duration::from_millis(300));
        let value = counter.read().expect("read the counter");
        assert!((0.0..=100.0).contains(&value), "{value}");
    }
}
