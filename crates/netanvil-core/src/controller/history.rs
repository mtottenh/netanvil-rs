//! Which rate was applied when.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How far back anyone asks. Longer than any delay worth waiting for.
const SPAN: Duration = Duration::from_secs(600);

/// The rates of the latest control intervals.
///
/// What the metrics show was caused by the rate of one feedback delay ago. While
/// the rate grows, that is a different one than the present rate.
#[derive(Default)]
pub struct RateHistory {
    /// End of the interval and rate applied during it.
    windows: VecDeque<(Instant, f64)>,
    /// What the metrics show was not caused by rates before this time.
    start: Option<Instant>,
}

impl RateHistory {
    pub fn record(&mut self, end: Instant, rate: f64) {
        self.windows.push_back((end, rate));
        while self.windows.len() > 1 && end.duration_since(self.windows[0].0) > SPAN {
            self.windows.pop_front();
        }
    }

    /// The rate applied right after `delay` before `now`, or the oldest known.
    pub fn rate_before(&self, now: Instant, delay: Duration) -> Option<f64> {
        let mut windows = self
            .windows
            .iter()
            .skip_while(|(end, _)| self.start.is_some_and(|start| *end <= start));
        let latest = windows.clone().last();
        windows
            .find(|(end, _)| now.saturating_duration_since(*end) < delay)
            .or(latest)
            .map(|(_, rate)| *rate)
    }

    /// When a rate above `limit` was last applied, also before the start.
    pub fn last_above(&self, limit: f64) -> Option<Instant> {
        let last = self.windows.iter().rfind(|(_, rate)| *rate > limit);
        last.map(|(end, _)| *end)
    }

    /// The lowest rate applied after `time`, also before the start.
    pub fn lowest_since(&self, time: Instant) -> Option<f64> {
        let windows = self.windows.iter().rev();
        let rates = windows.take_while(|(end, _)| *end > time);
        rates.map(|(_, rate)| *rate).min_by(f64::total_cmp)
    }

    /// The metrics are only going to show what happens after `now`.
    pub fn start_over(&mut self, now: Instant) {
        self.start = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_rate_that_the_metrics_reflect() {
        let start = Instant::now();
        let secs = Duration::from_secs;
        let mut history = RateHistory::default();
        assert_eq!(history.rate_before(start, secs(3)), None);
        for i in 1..=5 {
            history.record(start + secs(3 * i), i as f64);
        }
        let now = start + secs(15);
        // Metrics without delay describe the window that just ended.
        assert_eq!(history.rate_before(now, secs(3)), Some(5.0));
        assert_eq!(history.rate_before(now, secs(0)), Some(5.0));
        assert_eq!(history.rate_before(now, secs(9)), Some(3.0));
        assert_eq!(history.rate_before(now, secs(10)), Some(2.0));
        assert_eq!(history.rate_before(now, secs(100)), Some(1.0));

        history.record(start + secs(18), 2.0);
        assert_eq!(history.last_above(5.0), None);
        assert_eq!(history.last_above(4.5), Some(start + secs(15)));
        assert_eq!(history.last_above(1.5), Some(start + secs(18)));

        assert_eq!(history.lowest_since(start + secs(12)), Some(2.0));
        assert_eq!(history.lowest_since(start + secs(18)), None);

        history.start_over(start + secs(18));
        assert_eq!(history.rate_before(start + secs(18), secs(100)), None);
        assert_eq!(history.last_above(4.5), Some(start + secs(15)));
        history.record(start + secs(21), 7.0);
        let now = start + secs(21);
        assert_eq!(history.rate_before(now, secs(100)), Some(7.0));
        assert_eq!(history.rate_before(now, secs(0)), Some(7.0));
    }
}
