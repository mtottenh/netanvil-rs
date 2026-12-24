//! Notices that an external signal does not follow the rate the way it should.
//!
//! Nothing but the user knows whether a signal rises or falls with the rate. If
//! that is wrong, control goes the wrong way until the rate cannot go further.

use std::time::Duration;

use netanvil_types::{SignalDirection, POLICY_TICK};

use super::smoothing::median;

/// How much further apart the rates of two values must be to compare them.
const DIFFERENT: f64 = 2.0;
/// How long the rate has to stay at its bound, and the signal on the wrong side.
/// An outage often is shorter, and noise does not last.
const PATIENCE: Duration = POLICY_TICK.saturating_mul(10);
/// Change relative to the goal that is not just noise.
const NOTABLE: f64 = 0.1;
/// Number of values at the lowest rates of which the median is taken.
const LOW_VALUES: usize = 9;

/// The rate cannot go further.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bound {
    Lowest,
    Highest,
}

/// Compares the signal at the lowest and at the highest rate so far.
#[derive(Default)]
pub struct WrongWay {
    /// The values at the lowest rates, as pairs of rate and value in the order of
    /// the rates. Of those at the same rate, the latest come first.
    low: Vec<(f64, f64)>,
    /// The highest rate, and the latest value there.
    high: Option<(f64, f64)>,
    /// The bound at which the rate has been, with the signal on the wrong side
    /// all the time, and for how long.
    stuck: Option<(Bound, Duration)>,
    warning: Option<String>,
}

impl WrongWay {
    /// The signal was `value` at this rate.
    pub fn observe(&mut self, rate: f64, value: f64) {
        let at = self.low.partition_point(|(low, _)| *low < rate * 0.999);
        self.low.insert(at, (rate, value));
        self.low.truncate(LOW_VALUES);
        // The rate may have grown fast.
        let near = self.low[0].0 * DIFFERENT;
        self.low.retain(|(low, _)| *low <= near);
        if self.high.is_none_or(|(highest, _)| rate >= highest) {
            self.high = Some((rate, value));
        }
    }

    /// The rate is at a bound for another `dt`, or not. It should bring the
    /// signal `name` to `goal`.
    pub fn check(
        &mut self,
        bound: Option<Bound>,
        dt: Duration,
        (name, direction): (&str, SignalDirection),
        goal: f64,
    ) {
        let stuck = self.stuck.take();
        let (Some(bound), Some(high)) = (bound, self.high) else {
            return;
        };
        let low = (
            median(self.low.iter().map(|(rate, _)| *rate)),
            median(self.low.iter().map(|(_, value)| *value)),
        );
        if self.warning.is_some() || high.0 < DIFFERENT * low.0 {
            return;
        }
        // From here on, more is worse.
        let sign = match direction {
            SignalDirection::HigherIsWorse => 1.0,
            SignalDirection::LowerIsWorse => -1.0,
        };
        let rise = sign * (high.1 - low.1);
        let wrong = match bound {
            Bound::Lowest => sign * (low.1 - goal) > 0.0 && rise < NOTABLE * goal / 2.0,
            Bound::Highest => {
                sign * (high.1 - goal) < 0.0 && rise < -NOTABLE * goal.max(low.1.abs())
            }
        };
        if !wrong {
            return;
        }
        let time = match stuck {
            Some((before, time)) if before == bound => time + dt,
            _ => dt,
        };
        self.stuck = Some((bound, time));
        if time < PATIENCE {
            return;
        }
        let which = match bound {
            Bound::Lowest => "lowest",
            Bound::Highest => "highest",
        };
        let other = match direction {
            SignalDirection::HigherIsWorse => "falls",
            SignalDirection::LowerIsWorse => "rises",
        };
        let warning = format!(
            "the rate went to its {which} value, but that did not bring the signal '{name}' \
             closer to {goal}: it was {:.4} at {:.0} rps and {:.4} at {:.0} rps; if it {other} \
             when the rate rises, its direction has to be given the other way round",
            low.1, low.0, high.1, high.0
        );
        tracing::warn!("{warning}");
        self.warning = Some(warning);
    }

    pub fn warning(&self) -> Option<String> {
        self.warning.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SignalDirection::{HigherIsWorse, LowerIsWorse};

    /// Goes from 100 rps to `end` and stays there.
    fn warned(
        direction: SignalDirection,
        goal: f64,
        (end, bound): (f64, Bound),
        signal: impl Fn(f64) -> f64,
    ) -> bool {
        let mut watch = WrongWay::default();
        for i in 0..30 {
            let rate = if i < 3 { 100.0 } else { end };
            watch.observe(rate, signal(rate));
            let bound = (i >= 3).then_some(bound);
            watch.check(bound, POLICY_TICK, ("s", direction), goal);
        }
        watch.warning().is_some()
    }

    #[test]
    fn a_signal_that_goes_the_wrong_way_is_noticed() {
        let (lowest, highest) = ((10.0, Bound::Lowest), (900.0, Bound::Highest));
        let idle = |rate: f64| 100.0 - rate / 10.0;
        let busy = |rate: f64| rate / 10.0;
        assert!(warned(HigherIsWorse, 50.0, (0.0, Bound::Lowest), idle));
        assert!(warned(HigherIsWorse, 50.0, lowest, idle));
        assert!(warned(LowerIsWorse, 50.0, lowest, busy));
        assert!(warned(HigherIsWorse, 95.0, highest, idle));
        assert!(warned(LowerIsWorse, 5.0, highest, busy));
        // The right way: there is just not enough load for the goal.
        assert!(!warned(HigherIsWorse, 95.0, highest, busy));
        assert!(!warned(LowerIsWorse, 5.0, highest, idle));
        // It works, but the lowest permitted rate is still too much.
        assert!(!warned(HigherIsWorse, 0.5, lowest, busy));
        assert!(!warned(LowerIsWorse, 99.5, lowest, idle));
        // It has nothing to do with this load, which is fine up to a point.
        assert!(!warned(HigherIsWorse, 50.0, highest, |_| 20.0));
        assert!(warned(HigherIsWorse, 50.0, lowest, |_| 80.0));
    }

    #[test]
    fn a_short_stay_or_a_small_change_of_the_rate_says_nothing() {
        let idle = |rate: f64| 100.0 - rate / 10.0;
        assert!(!warned(HigherIsWorse, 50.0, (60.0, Bound::Lowest), idle));
        let mut watch = WrongWay::default();
        for i in 0..100 {
            // An outage of 27 s every now and then.
            let rate = if i % 10 == 0 { 100.0 } else { 10.0 };
            watch.observe(rate, 90.0);
            let bound = (i % 10 != 0).then_some(Bound::Lowest);
            watch.check(bound, POLICY_TICK, ("s", HigherIsWorse), 50.0);
        }
        assert_eq!(watch.warning(), None);
    }
}
