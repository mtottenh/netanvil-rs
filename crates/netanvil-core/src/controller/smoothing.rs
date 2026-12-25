//! Per-signal smoothing.
//!
//! Smoothing is a property of the signal, not of the controller using it.
//! Latency percentiles have outliers: use a median. Error rates are roughly
//! Gaussian: use an EMA.

use std::collections::VecDeque;
use std::time::Duration;

use netanvil_types::SmootherConfig;

use super::policy_ticks;

#[derive(Debug, Clone)]
enum Filter {
    None,
    Ema { alpha: f64 },
    Median { window: VecDeque<f64>, size: usize },
}

impl Filter {
    fn new(config: &SmootherConfig, interval: f64) -> Self {
        let ticks = policy_ticks(interval);
        match config {
            SmootherConfig::None => Filter::None,
            SmootherConfig::Ema { alpha } => Filter::Ema {
                alpha: 1.0 - (1.0 - alpha).powf(ticks),
            },
            SmootherConfig::Median { size } => {
                let span = ((*size as f64 - 1.0) / ticks).round() as usize + 1;
                Filter::Median {
                    window: VecDeque::new(),
                    size: span.max(*size),
                }
            }
        }
    }
}

/// Filters a signal that is sampled at about regular intervals.
#[derive(Debug, Clone)]
pub struct Smoother {
    config: SmootherConfig,
    filter: Filter,
    interval: f64,
    value: Option<f64>,
}

impl Smoother {
    /// `config` is defined per policy tick; it is rescaled so that the filter
    /// spans the same time at any `interval`.
    pub fn new(config: &SmootherConfig, interval: Duration) -> Self {
        let interval = interval.as_secs_f64();
        Self {
            config: config.clone(),
            filter: Filter::new(config, interval),
            interval,
            value: None,
        }
    }

    /// The values are this far apart from now on. Without that, the values of a
    /// signal that comes rarely would be smoothed over minutes.
    pub fn set_interval(&mut self, interval: Duration) {
        let interval = interval.as_secs_f64();
        if interval == self.interval {
            return;
        }
        let before = std::mem::replace(&mut self.filter, Filter::new(&self.config, interval));
        self.interval = interval;
        if let (Filter::Median { window: old, .. }, Filter::Median { window, size }) =
            (before, &mut self.filter)
        {
            window.extend(old.iter().skip(old.len().saturating_sub(*size)));
        }
    }

    /// Feed a raw value and return the smoothed value.
    pub fn smooth(&mut self, raw: f64) -> f64 {
        let value = match &mut self.filter {
            Filter::None => raw,
            Filter::Ema { alpha } => match self.value {
                Some(old) => *alpha * raw + (1.0 - *alpha) * old,
                None => raw,
            },
            Filter::Median { window, size } => {
                window.push_back(raw);
                while window.len() > *size {
                    window.pop_front();
                }
                median(window.iter().copied())
            }
        };
        self.value = Some(value);
        value
    }

    /// Like `smooth`, for a value that is no outlier, however different it is. A
    /// median would discard it. So it gives way to the value once, and does not
    /// remember it. In an average, each value counts in full, if not at once.
    pub fn smooth_certain(&mut self, raw: f64) -> f64 {
        if !matches!(self.filter, Filter::Median { .. }) {
            return self.smooth(raw);
        }
        self.value = Some(raw);
        raw
    }

    /// The last smoothed value.
    pub fn current(&self) -> Option<f64> {
        self.value
    }

    /// Time constant of the filter if it acts as a first-order lag, in seconds.
    pub fn time_constant(&self) -> f64 {
        match self.filter {
            Filter::Ema { alpha } if alpha < 1.0 => -self.interval / (1.0 - alpha).ln(),
            _ => 0.0,
        }
    }

    /// Pure delay that the filter adds, in seconds.
    pub fn dead_time(&self) -> f64 {
        match self.filter {
            Filter::Median { size, .. } => (size / 2) as f64 * self.interval,
            _ => 0.0,
        }
    }

    /// Time until the output has mostly followed a step of the input.
    pub fn lag(&self) -> Duration {
        Duration::from_secs_f64(self.time_constant() + self.dead_time())
    }

    /// Forget all samples.
    pub fn reset(&mut self) {
        self.value = None;
        if let Filter::Median { window, .. } = &mut self.filter {
            window.clear();
        }
    }
}

/// Upper median. `values` must not be empty.
pub(super) fn median(values: impl Iterator<Item = f64>) -> f64 {
    let mut sorted: Vec<f64> = values.collect();
    sorted.sort_by(f64::total_cmp);
    sorted[sorted.len() / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: Duration = Duration::from_secs(3);

    fn ema(alpha: f64, interval: Duration) -> Smoother {
        Smoother::new(&SmootherConfig::Ema { alpha }, interval)
    }

    fn median_of(size: usize, interval: Duration) -> Smoother {
        Smoother::new(&SmootherConfig::Median { size }, interval)
    }

    #[test]
    fn none_passes_through() {
        let mut s = Smoother::new(&SmootherConfig::None, TICK);
        assert_eq!(s.smooth(42.0), 42.0);
        assert_eq!(s.smooth(99.0), 99.0);
        assert_eq!(s.current(), Some(99.0));
        assert_eq!(s.lag(), Duration::ZERO);
    }

    #[test]
    fn ema_blends_after_the_first_sample() {
        let mut s = ema(0.3, TICK);
        assert_eq!(s.smooth(0.0), 0.0);
        assert!((s.smooth(100.0) - 30.0).abs() < 1e-9);
        assert!((s.smooth(100.0) - 51.0).abs() < 1e-9);
    }

    #[test]
    fn ema_follows_a_step_equally_fast_at_any_interval() {
        let mut slow = ema(0.3, TICK);
        let mut fast = ema(0.3, Duration::from_secs(1));
        slow.smooth(0.0);
        fast.smooth(0.0);
        slow.smooth(100.0);
        for _ in 0..3 {
            fast.smooth(100.0);
        }
        assert!((slow.current().unwrap() - fast.current().unwrap()).abs() < 1e-9);
        assert!((slow.time_constant() - fast.time_constant()).abs() < 1e-9);
    }

    #[test]
    fn median_rejects_outlier_and_slides() {
        let mut s = median_of(3, TICK);
        assert_eq!(s.smooth(100.0), 100.0);
        s.smooth(100.0);
        assert_eq!(s.smooth(999.0), 100.0);
        s.smooth(30.0);
        assert_eq!(s.smooth(40.0), 40.0); // window is [999, 30, 40]
    }

    #[test]
    fn a_median_does_not_discard_what_is_certain() {
        let mut s = median_of(3, TICK);
        s.smooth(1.0);
        s.smooth(2.0);
        assert_eq!(s.smooth_certain(99.0), 99.0);
        assert_eq!(s.current(), Some(99.0));
        assert_eq!(s.smooth(3.0), 2.0);
        // It counts only once elsewhere, too.
        let (mut a, mut b) = (ema(0.3, TICK), ema(0.3, TICK));
        for value in [1.0, 99.0, 2.0] {
            assert_eq!(a.smooth(value), b.smooth_certain(value));
        }
    }

    #[test]
    fn median_spans_the_same_time_at_any_interval() {
        assert_eq!(median_of(3, TICK).dead_time(), 3.0);
        assert_eq!(median_of(3, Duration::from_secs(1)).dead_time(), 3.0);
        // Never fewer samples than asked for, or outliers would pass.
        assert_eq!(median_of(3, Duration::from_secs(6)).dead_time(), 6.0);
    }

    #[test]
    fn values_that_come_rarely_are_not_smoothed_for_longer() {
        let second = Duration::from_secs(1);
        let mut s = ema(0.3, second);
        s.smooth(0.0);
        let time_constant = s.time_constant();
        s.set_interval(TICK * 6);
        assert!((s.time_constant() - time_constant).abs() < 1e-9);
        assert!(s.smooth(100.0) > 80.0);

        let mut s = median_of(3, second);
        for value in [9.0, 9.0, 9.0, 9.0, 1.0, 2.0, 3.0] {
            s.smooth(value);
        }
        s.set_interval(TICK * 6);
        assert_eq!(s.dead_time(), 18.0);
        assert_eq!(s.smooth(4.0), 3.0, "of 2, 3 and 4");
    }

    #[test]
    fn reset_forgets_history() {
        for mut s in [ema(0.3, TICK), median_of(3, TICK)] {
            s.smooth(100.0);
            s.smooth(200.0);
            s.reset();
            assert_eq!(s.current(), None);
            assert_eq!(s.smooth(50.0), 50.0);
        }
    }
}
