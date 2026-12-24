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
pub const PATIENCE: Duration = POLICY_TICK.saturating_mul(10);
/// Change relative to the goal that is not just noise.
const NOTABLE: f64 = 0.1;
/// Number of values at the lowest and at the highest rates of which the median is
/// taken.
const LOW_VALUES: usize = 9;
const HIGH_VALUES: usize = 3;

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
    /// The same at the highest rates, starting with the highest.
    high: Vec<(f64, f64)>,
    /// The bound at which the rate has been, with the signal on the wrong side
    /// all the time, and for how long.
    stuck: Option<(Bound, Duration)>,
    warning: Option<String>,
    /// For how long the signal has been beyond the goal at the lowest rate, in
    /// spite of that, and what to say about it.
    beyond: Option<(Duration, String)>,
}

/// The median rate and the median value.
fn middle(values: &[(f64, f64)]) -> (f64, f64) {
    (
        median(values.iter().map(|(rate, _)| *rate)),
        median(values.iter().map(|(_, value)| *value)),
    )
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
        let at = self.high.partition_point(|(high, _)| *high * 0.999 > rate);
        self.high.insert(at, (rate, value));
        self.high.truncate(HIGH_VALUES);
        let near = self.high[0].0 / DIFFERENT;
        self.high.retain(|(high, _)| *high >= near);
    }

    /// What follows does not continue what was before.
    pub fn pause(&mut self) {
        self.stuck = None;
        self.beyond = None;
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
        let (stuck, beyond) = (self.stuck.take(), self.beyond.take());
        let Some(bound) = bound.filter(|_| !self.low.is_empty()) else {
            return;
        };
        let low = middle(&self.low);
        let high = match bound {
            // There will not be another value from there, and one can be an outlier.
            Bound::Lowest => middle(&self.high),
            // All of them have to be on the wrong side. Medians would overlap, so
            // that fewer independent values would be enough.
            Bound::Highest => self.high[0],
        };
        // From here on, more is worse.
        let sign = match direction {
            SignalDirection::HigherIsWorse => 1.0,
            SignalDirection::LowerIsWorse => -1.0,
        };
        if bound == Bound::Lowest && sign * (low.1 - goal) > 0.0 {
            let time = beyond.map_or(Duration::ZERO, |(time, _)| time) + dt;
            let what = format!(
                "the signal '{name}' was beyond {goal} even at the lowest rate: at the end, it was \
                 {:.4} at {:.0} rps",
                low.1, low.0
            );
            self.beyond = Some((time, what));
        }
        if self.warning.is_some() || high.0 < DIFFERENT * low.0 {
            return;
        }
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
        let mut warning = format!(
            "the rate went to its {which} value, but that did not bring the signal '{name}' \
             closer to {goal}: it was {:.4} at {:.0} rps and {:.4} at {:.0} rps; if it {other} \
             when the rate rises, its direction has to be given the other way round",
            low.1, low.0, high.1, high.0
        );
        if bound == Bound::Lowest && rise > -NOTABLE * goal / 2.0 {
            // It has hardly moved.
            warning.push_str(", or it may be beyond that even without load");
        }
        tracing::warn!("{warning}");
        self.warning = Some(warning);
    }

    /// That the direction is wrong, or else that not even the lowest rate helps.
    pub fn warning(&self) -> Option<String> {
        let beyond = self.beyond.as_ref();
        let beyond = beyond.filter(|(time, _)| *time >= PATIENCE);
        let beyond = beyond.map(|(_, what)| what.clone());
        self.warning.clone().or(beyond)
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
        let warning = watch.warning();
        warning.is_some_and(|w| w.contains("other way round"))
    }

    #[test]
    fn a_signal_that_hardly_moves_may_be_too_high_without_load() {
        let end = (10.0, Bound::Lowest);
        let warning = |signal: fn(f64) -> f64| {
            let mut watch = WrongWay::default();
            for i in 0..30 {
                let rate = if i < 3 { 1000.0 } else { end.0 };
                watch.observe(rate, signal(rate));
                let bound = (i >= 3).then_some(end.1);
                watch.check(bound, POLICY_TICK, ("s", HigherIsWorse), 50.0);
            }
            watch.warning().unwrap()
        };
        let weak = warning(|rate| 60.0 + rate / 1000.0);
        assert!(
            weak.ends_with("or it may be beyond that even without load"),
            "{weak}"
        );
        let wrong = warning(|rate| 200.0 - rate / 10.0);
        assert!(wrong.ends_with("the other way round"), "{wrong}");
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
    fn one_value_at_the_highest_rate_can_be_an_outlier() {
        // It is higher than it should be, but does rise with the rate.
        let mut watch = WrongWay::default();
        for (rate, value) in [(100.0, 60.0), (900.0, 90.0), (900.0, 90.0), (900.0, 10.0)] {
            watch.observe(rate, value);
        }
        for _ in 0..20 {
            watch.observe(100.0, 60.0);
            let signal = ("s", HigherIsWorse);
            watch.check(Some(Bound::Lowest), POLICY_TICK, signal, 50.0);
        }
        let warning = watch.warning().unwrap();
        assert!(warning.contains("even at the lowest"), "{warning}");
    }

    #[test]
    fn too_much_at_the_lowest_rate_is_mentioned_as_long_as_it_is_so() {
        let mut watch = WrongWay::default();
        let mut step = |bound, value| {
            watch.observe(10.0, value);
            watch.check(bound, POLICY_TICK, ("s", HigherIsWorse), 50.0);
            watch.warning()
        };
        for _ in 0..9 {
            assert_eq!(step(Some(Bound::Lowest), 80.0), None);
        }
        let warning = step(Some(Bound::Lowest), 80.0).unwrap();
        assert!(
            warning.contains("beyond 50 even at the lowest rate"),
            "{warning}"
        );
        assert_eq!(step(None, 40.0), None);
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
