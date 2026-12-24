//! Whether a setpoint was reached, for the notes to the result.

use std::time::Duration;

use netanvil_types::POLICY_TICK;

/// Time over which everything is averaged, with less weight for what is older.
const SPAN: Duration = POLICY_TICK.saturating_mul(40);
/// Less than this, in seconds of recent windows, says nothing.
const LEAST: f64 = 24.0;
/// Mean error from which on the target counts as missed.
const MISSED: f64 = 0.1;
/// The same if the metric has never been better than the target. The latency of a
/// target without load hardly varies, so one a little lower is out of reach.
const NEVER_REACHED: f64 = 0.05;
/// Part of the time that the metric has to be on the same side of the target. The
/// error of a queue at the right rate can be large, but changes its sign.
const ONE_SIDED: f64 = 0.95;
/// Part of the time from which on a constraint counts as what kept the rate low.
/// It need not bind all the time: after each cut there is a pause.
const KEPT: f64 = 0.1;

/// Why the target was missed, with the error in relation to it.
#[derive(Debug, PartialEq)]
pub enum Miss {
    Worse { error: f64, was_better: bool },
    Better { error: f64, kept_by: Option<String> },
}

#[derive(Default)]
pub struct Attainment {
    /// Weights of the windows with a value, and parts of them: the error, and the
    /// time in which the metric was better and worse than the target.
    weight: f64,
    error: f64,
    better: f64,
    worse: f64,
    /// The metric has been better than the target.
    was_better: bool,
    /// Which constraints decided on the rate, and for how long.
    decided: Vec<(String, f64)>,
    decided_weight: f64,
}

fn decay(dt: f64) -> f64 {
    (-dt / SPAN.as_secs_f64()).exp()
}

impl Attainment {
    /// The smoothed metric had this `error` for `dt` seconds, positive if it was
    /// better than the target.
    pub fn observe(&mut self, error: f64, dt: f64) {
        let keep = decay(dt);
        let add = |sum: &mut f64, value: f64| *sum = keep * *sum + dt * value;
        add(&mut self.weight, 1.0);
        add(&mut self.error, error);
        add(&mut self.better, f64::from(error > 0.0));
        add(&mut self.worse, f64::from(error < 0.0));
        self.was_better |= error > 0.0;
    }

    /// The constraint `id` decided on the rate for `dt` seconds, or none.
    pub fn decided_by(&mut self, id: Option<&str>, dt: f64) {
        let keep = decay(dt);
        self.decided_weight = keep * self.decided_weight + dt;
        self.decided.iter_mut().for_each(|(_, time)| *time *= keep);
        let Some(id) = id else {
            return;
        };
        match self.decided.iter_mut().find(|(known, _)| known == id) {
            Some((_, time)) => *time += dt,
            None => self.decided.push((id.into(), dt)),
        }
    }

    /// What was measured so far does not describe the present any more.
    pub fn interrupt(&mut self) {
        *self = Self {
            was_better: self.was_better,
            ..Self::default()
        };
    }

    /// Whether the setpoint `own` was missed, and not just by what the metric varies.
    pub fn miss(&self, own: &str) -> Option<Miss> {
        if self.weight < LEAST {
            return None;
        }
        let error = self.error / self.weight;
        let one_sided = |time: f64| time >= ONE_SIDED * self.weight;
        let was_better = self.was_better;
        let least = if was_better { MISSED } else { NEVER_REACHED };
        if error <= -least && one_sided(self.worse) {
            return Some(Miss::Worse {
                error: -error,
                was_better,
            });
        }
        if error < MISSED {
            return None;
        }
        let most = self.decided.iter().max_by(|a, b| a.1.total_cmp(&b.1));
        let kept_by = most
            .filter(|(id, time)| id != own && *time >= KEPT * self.decided_weight)
            .map(|(id, _)| id.clone());
        // A limit explains the error, whichever way the metric varies.
        (kept_by.is_some() || one_sided(self.better)).then_some(Miss::Better { error, kept_by })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observed(errors: impl IntoIterator<Item = f64>) -> Attainment {
        let mut attainment = Attainment::default();
        for error in errors {
            attainment.observe(error, 3.0);
        }
        attainment
    }

    /// The error in percent, positive if the metric was better.
    fn miss(attainment: &Attainment) -> Option<i32> {
        let percent = |error: f64| (100.0 * error).round() as i32;
        attainment.miss("pid").map(|miss| match miss {
            Miss::Better { error, .. } => percent(error),
            Miss::Worse { error, .. } => -percent(error),
        })
    }

    #[test]
    fn a_target_is_missed_if_the_metric_stays_on_one_side() {
        assert_eq!(miss(&observed([])), None);
        assert_eq!(miss(&observed([0.5; 5])), None, "too short");
        assert_eq!(miss(&observed([0.5; 40])), Some(50));
        assert_eq!(miss(&observed([-0.5; 40])), Some(-50));
        assert_eq!(miss(&observed([0.09; 40])), None);
        // Large errors on both sides do not mean that the rate is wrong.
        for most in [0.5, -0.5] {
            let swinging = (0..200).map(|i| if i % 10 == 9 { -most } else { most });
            assert_eq!(miss(&observed(swinging)), None);
        }
    }

    #[test]
    fn less_is_needed_if_the_target_was_never_reached() {
        let after = |first: f64, error: f64| {
            let errors = std::iter::once(first).chain(std::iter::repeat_n(error, 600));
            miss(&observed(errors))
        };
        assert_eq!(after(0.1, -0.08), None);
        assert_eq!(after(-0.1, -0.08), Some(-8));
        assert_eq!(after(-0.1, -0.04), None);
    }

    #[test]
    fn what_kept_the_rate_low_is_named() {
        let kept_by = |ids: [Option<&str>; 5]| {
            let mut attainment = observed([0.5; 200]);
            for id in ids.iter().cycle().take(200) {
                attainment.decided_by(*id, 3.0);
            }
            match attainment.miss("pid") {
                Some(Miss::Better { kept_by, .. }) => kept_by,
                other => panic!("{other:?}"),
            }
        };
        let (limit, pid) = (Some("latency"), Some("pid"));
        let expected = Some("latency".to_string());
        assert_eq!(kept_by([limit, None, None, None, None]), expected);
        assert_eq!(kept_by([limit, limit, pid, None, None]), expected);
        assert_eq!(kept_by([limit, pid, pid, None, None]), None);
        assert_eq!(kept_by([None; 5]), None);

        let mut swinging = Attainment::default();
        for i in 0..200 {
            swinging.observe(if i % 5 == 0 { -0.1 } else { 0.5 }, 3.0);
            swinging.decided_by(limit.filter(|_| i % 5 < 2), 3.0);
        }
        let miss = swinging.miss("pid");
        assert!(
            matches!(
                miss,
                Some(Miss::Better {
                    kept_by: Some(_),
                    ..
                })
            ),
            "{miss:?}"
        );
    }
}
