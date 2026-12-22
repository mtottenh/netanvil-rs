//! Judging a fraction of failed requests from few requests.
//!
//! At 10 requests per second, a single timeout is 3% of a window. Taking that at
//! face value would call a limit of 1% violated three times over, cut the rate,
//! and make the next window smaller still. So the counts of several windows are
//! combined until they decide the question, and no longer: a total outage is
//! obvious from a handful of requests.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// With this many failures expected at the limit, the measured fraction is
/// accurate enough (about 10%) to be compared with the limit directly.
const ENOUGH_EXPECTED: f64 = 100.0;
/// Failures are called a violation from fewer requests if a target that is just
/// at the limit would produce as many with at most this probability. Small,
/// because the question is asked again with every window.
const VIOLATION_CHANCE: f64 = 0.005;
/// Same for calling so few failures healthy. A wrong answer costs less here.
const HEALTHY_CHANCE: f64 = 0.05;
/// Older windows say little about the present. What they add up to is then
/// taken as it is, so that no violation is tolerated forever.
const MAX_AGE: Duration = Duration::from_secs(300);
/// What an undecided fraction is reported as, relative to the limit, if it
/// looks like a violation: enough to stop growth, not enough to cut.
const UNDECIDED: f64 = 0.99;

struct Window {
    end: Instant,
    failed: f64,
    total: f64,
}

/// Counts of the latest windows.
#[derive(Default)]
pub struct Evidence {
    windows: VecDeque<Window>,
}

impl Evidence {
    /// Add a window and return the fraction of failed requests to act on, given
    /// the `limit` it will be compared with.
    pub fn judge(&mut self, now: Instant, failed: f64, total: f64, limit: f64) -> f64 {
        let failed = failed.min(total);
        if !(limit > 0.0 && limit < 1.0) {
            return failed / total;
        }
        self.windows.push_front(Window {
            end: now,
            failed,
            total,
        });
        let enough = ENOUGH_EXPECTED / limit;
        let (mut failed, mut total) = (0.0, 0.0);
        let mut decided = None;
        let mut needed = 0;
        for window in &self.windows {
            failed += window.failed;
            total += window.total;
            needed += 1;
            let old = now.duration_since(window.end) >= MAX_AGE;
            // The shortest recent history that decides the question is the
            // answer, so that a change in either direction shows soon.
            if decided.is_none() && (old || total >= enough || is_clear(failed, total, limit)) {
                decided = Some(failed / total);
            }
            if old || total >= enough {
                break;
            }
        }
        self.windows.truncate(needed);
        decided.unwrap_or_else(|| (failed / total).min(limit * UNDECIDED))
    }

    /// The counts no longer describe the present.
    pub fn clear(&mut self) {
        self.windows.clear();
    }
}

/// Whether `failed` of `total` is significantly above or below `limit`.
fn is_clear(failed: f64, total: f64, limit: f64) -> bool {
    if failed > total * limit {
        1.0 - at_most(failed - 1.0, total, limit) <= VIOLATION_CHANCE
    } else {
        at_most(failed, total, limit) <= HEALTHY_CHANCE
    }
}

/// Probability of at most `k` failures among `n` requests that fail with
/// probability `p` each (binomial distribution). `n * p` must be moderate.
fn at_most(k: f64, n: f64, p: f64) -> f64 {
    if k < 0.0 {
        return 0.0;
    }
    let odds = p / (1.0 - p);
    let mut term = (n * (-p).ln_1p()).exp();
    let mut sum = term;
    let mut i = 0.0;
    while i < k.floor() && term > sum * f64::EPSILON {
        term *= (n - i) / (i + 1.0) * odds;
        i += 1.0;
        sum += term;
    }
    sum.min(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(3);

    /// Verdicts for consecutive windows of (failed, total).
    fn judge(windows: &[(u32, u32)], limit: f64) -> Vec<f64> {
        let start = Instant::now();
        let mut evidence = Evidence::default();
        (1..)
            .zip(windows)
            .map(|(i, &(failed, total))| {
                evidence.judge(start + WINDOW * i, failed.into(), total.into(), limit)
            })
            .collect()
    }

    #[test]
    fn binomial_probabilities() {
        assert!((at_most(0.0, 10.0, 0.5) - 0.5f64.powi(10)).abs() < 1e-12);
        assert!((at_most(5.0, 10.0, 0.5) - 0.623_046_875).abs() < 1e-9);
        assert!((at_most(10.0, 10.0, 0.5) - 1.0).abs() < 1e-12);
        assert!((at_most(2.0, 100.0, 0.01) - 0.920_626_8).abs() < 1e-6);
        assert_eq!(at_most(-1.0, 10.0, 0.5), 0.0);
    }

    #[test]
    fn a_single_failure_among_few_requests_is_not_a_violation() {
        let verdicts = judge(&[(0, 30), (1, 30), (0, 30), (0, 30)], 0.01);
        assert!(verdicts.iter().all(|v| *v < 0.01), "{verdicts:?}");
        // It is a reason to wait, until enough requests have succeeded.
        assert!(verdicts[1] > 0.0095, "{verdicts:?}");
        assert!(verdicts[3] < 0.0095, "{verdicts:?}");
    }

    #[test]
    fn an_outage_is_obvious_at_once() {
        let verdicts = judge(&[(0, 30), (0, 30), (30, 30)], 0.01);
        assert_eq!(verdicts[2], 1.0);
        // Even at 1 rps, and with a high limit it takes only a little longer.
        assert_eq!(judge(&[(0, 3), (3, 3)], 0.01)[1], 1.0);
        assert!(judge(&[(0, 30), (30, 30)], 0.5)[1] > 0.5);
    }

    #[test]
    fn the_end_of_an_outage_is_noticed() {
        let mut windows = vec![(100, 100); 20];
        windows.extend([(0, 100); 4]);
        let verdicts = judge(&windows, 0.01);
        assert_eq!(verdicts[19], 1.0);
        assert!(verdicts[23] < 0.01, "{verdicts:?}");
    }

    #[test]
    fn many_requests_are_judged_by_their_window_alone() {
        let verdicts = judge(&[(300, 10_000), (0, 10_000), (110, 10_000)], 0.01);
        assert_eq!(verdicts, [0.03, 0.0, 0.011]);
    }

    #[test]
    fn a_small_violation_is_established_over_time() {
        // 2% against a limit of 1%, one failure in every 50 requests.
        let windows: Vec<_> = (0..110).map(|i| (u32::from(i % 5 == 0), 10)).collect();
        let first = judge(&windows, 0.01).iter().position(|v| *v > 0.01);
        assert!(first.is_some_and(|i| i > 5), "{first:?}");
        // Too few requests to ever be sure: their average decides in the end.
        let windows: Vec<_> = (0..110).map(|i| (u32::from(i % 50 == 0), 1)).collect();
        let verdicts = judge(&windows, 0.01);
        assert!(verdicts[..95].iter().all(|v| *v < 0.01));
        assert!(verdicts[109] > 0.01, "{verdicts:?}");
    }

    #[test]
    fn limits_outside_zero_to_one_are_compared_directly() {
        assert_eq!(judge(&[(1, 2)], 1.5), [0.5]);
    }
}
