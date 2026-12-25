//! Finding PI gains by measuring how the target responds.
//!
//! A [`StepTest`] runs near the setpoint, where the gains will be used: it holds
//! the rate until the metric is steady, lowers the rate by one step, and records
//! the response. Stepping down keeps the test safe. The response is described by
//! a first-order lag with dead time ([`ProcessModel`]), and the SIMC rules turn
//! that into gains ([`simc_gains`]).

use std::time::{Duration, Instant};

use netanvil_types::POLICY_TICK;

use super::smoothing::median;

/// Step in ln(rate): at least 14% down, up to 33% if the metric is noisy.
const MIN_STEP: f64 = 0.15;
const MAX_STEP: f64 = 0.40;
/// Steady windows averaged to get the starting point: at least this many, and
/// at least this long. A shorter look would take the slow end of an earlier
/// change for steady.
const BASELINE_SAMPLES: usize = 5;
const BASELINE_SPAN: Duration = POLICY_TICK.saturating_mul(4);
/// A noisy metric is averaged for longer, until the starting point is known this
/// well relative to its value, or the samples run out.
const BASELINE_ACCURACY: f64 = 0.03;
const MAX_BASELINE_SAMPLES: usize = 60;
/// The response is observed for at least this long, so that a few noisy windows
/// do not pass for a complete one.
const MIN_RESPONSE: Duration = POLICY_TICK.saturating_mul(4);
/// The response is given at least this many control intervals, and this long.
/// The test ends earlier if the response is complete.
pub const MIN_INTERVALS: u32 = 12;
pub const MIN_LIMIT: Duration = POLICY_TICK.saturating_mul(MIN_INTERVALS);
/// ... and at least this many feedback delays, because it has to be seen to have
/// ended.
pub const MIN_DELAYS: u32 = 3;
/// A response that has begun is followed for up to this many times the limit. An
/// incomplete one hides both how strong and how slow the target reacts, and
/// gains derived from it can be unstable.
pub const MAX_EXTENSION: u32 = 4;
/// Uncertainty of the response, relative to its size, that is good enough.
const ACCURACY: f64 = 0.15;
/// Limit of the change in ln(rate) that is derived from the fitted model alone.
const MAX_CORRECTION: f64 = 0.2;
/// How bad the metric may be, with 1 at the target. Outside of this range, a test
/// would not tell anything about the behaviour near the target, or would be
/// unsafe to continue.
const USEFUL_RANGE: std::ops::Range<f64> = 0.4..2.0;

/// PID gains; see [`netanvil_types::GainsConfig`] for the law and units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gains {
    pub kp: f64,
    pub ki: f64,
    pub kd: f64,
}

/// First-order-plus-dead-time description of how the metric follows the rate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProcessModel {
    /// Change of the metric, relative to its target, per change in ln(rate).
    pub gain: f64,
    /// Seconds.
    pub time_constant: f64,
    /// Seconds.
    pub dead_time: f64,
}

/// What the controller itself adds to the loop, in seconds.
#[derive(Debug, Clone, Copy)]
pub struct LoopTiming {
    pub interval: f64,
    pub filter_time_constant: f64,
    pub filter_dead_time: f64,
}

/// SIMC tuning for a PI controller, with the closed-loop time constant equal to
/// the dead time (Skogestad's recommendation for a fast but robust loop: the
/// plant's gain may be about three times higher before it becomes unstable).
pub fn simc_gains(model: &ProcessModel, timing: &LoopTiming) -> Gains {
    // Half rule: of two lags, half of the smaller one counts as dead time.
    let slow = model.time_constant.max(timing.filter_time_constant);
    let fast = model.time_constant.min(timing.filter_time_constant);
    let lag = slow + fast / 2.0;
    let dead = model.dead_time + timing.filter_dead_time + timing.interval + fast / 2.0;

    let kp = lag / (model.gain * 2.0 * dead);
    // The second term keeps slow, almost integrating plants from taking forever
    // to remove an error.
    let ki = (1.0 / (model.gain * 2.0 * dead)).max(kp / (8.0 * dead));
    Gains { kp, ki, kd: 0.0 }
}

/// Gains assumed when the response cannot be measured. That is mostly the case
/// for queues near their capacity, where a few percent more load can multiply the
/// latency from one window to the next, though without extra delay.
const STEEP_GAIN: f64 = 30.0;
/// Otherwise it is because the metric is late.
const LATE_GAIN: f64 = 5.0;

/// Gains to use when the response is not known: safe for a queue that shows in
/// the metrics after `known`, and for a metric that reacts moderately but only
/// after `suspected`.
pub fn fallback_gains(known: Duration, suspected: Duration, timing: &LoopTiming) -> Gains {
    let gains = |gain, dead_time: Duration| {
        let model = ProcessModel {
            gain,
            time_constant: 0.0,
            dead_time: dead_time.as_secs_f64(),
        };
        simc_gains(&model, timing)
    };
    let (steep, late) = (gains(STEEP_GAIN, known), gains(LATE_GAIN, suspected));
    Gains {
        kp: steep.kp.min(late.kp),
        ki: steep.ki.min(late.ki),
        kd: 0.0,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Progress {
    /// Keep going; the rate must be this for the next window.
    Running {
        rate: f64,
    },
    Done(ProcessModel),
    /// Something else changed the rate or the data stopped. Worth a retry.
    Interrupted(&'static str),
    /// The metric does not depend on the rate here.
    Flat,
    /// The target cannot be identified this way.
    Failed(&'static str),
}

enum Stage {
    Baseline {
        /// Windows ending before this may still show an earlier rate.
        valid_from: Instant,
        values: Vec<f64>,
    },
    Stepping {
        since: Instant,
    },
    Response {
        since: Instant,
        /// Seconds since the step, and response in the expected direction.
        points: Vec<(f64, f64)>,
    },
}

pub struct StepTest {
    base_rate: f64,
    step: f64,
    /// +1 if the metric rises with the rate, -1 if it falls.
    sign: f64,
    interval: Duration,
    limit: Duration,
    base: f64,
    noise: f64,
    /// Standard error of `base`.
    base_error: f64,
    stage: Stage,
}

impl StepTest {
    pub fn new(
        rate: f64,
        rises_with_rate: bool,
        now: Instant,
        delay: Duration,
        interval: Duration,
        limit: Duration,
    ) -> Self {
        Self {
            base_rate: rate,
            step: 0.0,
            sign: if rises_with_rate { 1.0 } else { -1.0 },
            interval,
            limit: limit
                .max(interval * MIN_INTERVALS)
                .max(delay * MIN_DELAYS)
                .max(MIN_LIMIT),
            base: 0.0,
            noise: 0.0,
            base_error: 0.0,
            stage: Stage::Baseline {
                valid_from: now + delay,
                values: Vec::new(),
            },
        }
    }

    /// How long the response has been waited for.
    pub fn waited(&self, now: Instant) -> Duration {
        match self.stage {
            Stage::Response { since, .. } => now.duration_since(since),
            _ => Duration::ZERO,
        }
    }

    /// The rate at which the test started, near the setpoint.
    pub fn base_rate(&self) -> f64 {
        self.base_rate
    }

    /// The metric relative to its target after the step, according to `model`.
    pub fn after_step(&self, model: &ProcessModel) -> f64 {
        self.base - self.sign * model.gain * self.step
    }

    /// The metric relative to its target before the step.
    pub fn before_step(&self) -> f64 {
        self.base
    }

    /// The rate that meets the target according to `model`. The metric was close
    /// to the target at the start, so this is a small correction.
    pub fn target_rate(&self, model: &ProcessModel) -> f64 {
        let correction = self.sign * (1.0 - self.base) / model.gain;
        self.base_rate * correction.clamp(-MAX_CORRECTION, MAX_CORRECTION).exp()
    }

    fn test_rate(&self) -> f64 {
        self.base_rate * (-self.step).exp()
    }

    /// Whether the rate has been stepped yet.
    pub fn has_stepped(&self) -> bool {
        !matches!(self.stage, Stage::Baseline { .. })
    }

    /// Process one window: `rate` was applied during it and `value` is the raw
    /// metric relative to its target, if it was measured.
    pub fn observe(&mut self, now: Instant, rate: f64, value: Option<f64>) -> Progress {
        let severity = |v: f64| if self.sign > 0.0 { v } else { 1.0 / v };
        if value.is_some_and(|v| severity(v) >= USEFUL_RANGE.end) {
            return Progress::Interrupted("the metric went far past the target");
        }
        let at = |wanted: f64| (rate / wanted - 1.0).abs() < 0.01;

        if let Stage::Stepping { since } = self.stage {
            if at(self.test_rate()) {
                // The rate has been in effect since the start of this window.
                self.stage = Stage::Response {
                    since: now.checked_sub(self.interval).unwrap_or(now),
                    points: Vec::new(),
                };
            } else if now.duration_since(since) > self.interval * 5 {
                return Progress::Interrupted("the test rate was not reached");
            }
        }

        let test_rate = self.test_rate();
        match &mut self.stage {
            Stage::Stepping { .. } => Progress::Running { rate: test_rate },
            Stage::Baseline { valid_from, values } => {
                if !at(self.base_rate) {
                    return Progress::Interrupted("the rate was changed during the test");
                }
                if now > *valid_from {
                    values.extend(value);
                }
                // Not a single noisy window, but several.
                let latest = &values[values.len().saturating_sub(3)..];
                if latest.len() == 3
                    && severity(median(latest.iter().copied())) < USEFUL_RANGE.start
                {
                    return Progress::Interrupted("the metric went far away from the target");
                }
                let span = BASELINE_SPAN.as_secs_f64() / self.interval.as_secs_f64();
                let wanted = BASELINE_SAMPLES.max(span.ceil() as usize);
                let steady = values.len() >= wanted && {
                    let (mean, dev) = mean_and_dev(values);
                    let part = values.len() / 3 + 1;
                    let drift = mean_and_dev(&values[values.len() - part..]).0
                        - mean_and_dev(&values[..part]).0;
                    self.base = mean;
                    self.noise = dev;
                    self.base_error = dev / (values.len() as f64).sqrt();
                    // The noise that is left in the difference of two averages.
                    let expected = dev * (2.0 * (2.0 / part as f64).sqrt()).min(1.0);
                    mean > 0.0 && drift.abs() <= (0.02 * mean).max(expected)
                };
                let accurate = self.base_error <= BASELINE_ACCURACY * self.base
                    || values.len() >= wanted.max(MAX_BASELINE_SAMPLES);
                if values.len() >= wanted && !steady {
                    // The oldest value is the first to describe the past.
                    values.remove(0);
                }
                if steady && accurate {
                    self.step = (8.0 * self.noise / self.base).clamp(MIN_STEP, MAX_STEP);
                    self.stage = Stage::Stepping { since: now };
                    let rate = self.test_rate();
                    return Progress::Running { rate };
                }
                let patience = self
                    .limit
                    .max(self.interval * 2 * MAX_BASELINE_SAMPLES as u32);
                if now.saturating_duration_since(*valid_from) > patience {
                    return Progress::Failed("the metric does not settle at a constant rate");
                }
                Progress::Running {
                    rate: self.base_rate,
                }
            }
            Stage::Response { since, points } => {
                if !at(test_rate) {
                    return Progress::Interrupted("the rate was changed during the test");
                }
                let elapsed = now.duration_since(*since);
                if let Some(v) = value {
                    points.push((elapsed.as_secs_f64(), self.sign * (self.base - v)));
                }
                self.judge(elapsed)
                    .unwrap_or(Progress::Running { rate: test_rate })
            }
        }
    }

    /// Decide whether the response is complete.
    fn judge(&self, elapsed: Duration) -> Option<Progress> {
        let out_of_time = elapsed >= self.limit;
        let Stage::Response { points, .. } = &self.stage else {
            return None;
        };
        let n = points.len();
        let part = n / 3;
        if part == 0 {
            return out_of_time.then_some(Progress::Interrupted("too few measurements"));
        }
        let mean =
            |points: &[(f64, f64)]| points.iter().map(|p| p.1).sum::<f64>() / points.len() as f64;
        // Compare the last third with the one before, so that the check adapts
        // to how slow the response is.
        let end = mean(&points[n - part..]);
        let change = end - mean(&points[n - 2 * part..n - part]);
        // Both thirds and the baseline are averages; this is the noise in them.
        let uncertainty = (self.noise.powi(2) / part as f64 + self.base_error.powi(2)).sqrt();
        // Until the response stands out from the noise, a flat signal only means
        // that the dead time has not passed yet.
        let visible = (2.0 * uncertainty).max(0.02 * self.base);
        let last_chance = elapsed >= self.limit * MAX_EXTENSION;
        // Before the end, noise that looks like a change only costs time. At
        // the end it would discard the test, so allow for more of it.
        let deviations = if last_chance { 3.0 } else { 1.5 };
        let settled = points[n - 1].0 >= MIN_RESPONSE.as_secs_f64()
            && change.abs() <= (0.07 * end.abs()).max(deviations * uncertainty);

        if end > visible {
            // More time makes the averages better. If they are still inaccurate
            // at the end, the fit is worth more than no knowledge at all: it
            // allows for its own error, so noise makes the gains lower. But a
            // response that is not complete says nothing about its size.
            if settled && (last_chance || uncertainty <= ACCURACY * end) {
                return Some(Progress::Done(self.fit(points, end, uncertainty)));
            }
            return last_chance
                .then_some(Progress::Failed("the response of the metric is too slow"));
        }
        out_of_time.then_some(if end < -visible {
            Progress::Failed("the metric moves against the expected direction")
        } else {
            Progress::Flat
        })
    }

    /// Fit by the area method (Astrom and Hagglund), which averages over all
    /// points and therefore copes with noise better than reading off when the
    /// response crosses certain levels.
    fn fit(&self, points: &[(f64, f64)], end: f64, uncertainty: f64) -> ProcessModel {
        // Integral of the response from the step to `until`.
        let area = |until: f64| {
            let mut sum = 0.0;
            let mut previous = (0.0, 0.0);
            for &(t, y) in points {
                if t > until {
                    let y = previous.1 + (y - previous.1) * (until - previous.0) / (t - previous.0);
                    return sum + (until - previous.0) * (y + previous.1) / 2.0;
                }
                sum += (t - previous.0) * (y + previous.1) / 2.0;
                previous = (t, y);
            }
            sum
        };
        let total = points[points.len() - 1].0;
        // Dead time plus time constant.
        let residence = (total - area(total) / end).clamp(0.0, total);
        let time_constant = (std::f64::consts::E * area(residence) / end).clamp(0.0, residence);
        // The residence time is the difference of two long times, which noise in
        // the averages behind them shifts by this much. A dead time that is
        // taken for too short makes the loop unstable, so count it as such.
        let n = points.len() as f64;
        let timing_error = total * self.noise / end * (1.0 / n + 3.0 / n).sqrt();

        // Latency curves bend upwards, so the slope between the two test rates
        // is lower than the slope at the target. Extrapolating in log-log space
        // gets closer. Err on the side of a high gain, which makes the loop
        // slower rather than unstable.
        let end = end + uncertainty;
        let slope = end / self.step;
        let after = self.base - self.sign * end;
        let elasticity = if after > 0.0 {
            self.sign * (self.base / after).ln() / self.step
        } else {
            slope
        };
        ProcessModel {
            gain: slope.max(elasticity).max(0.5),
            time_constant,
            dead_time: residence - time_constant + timing_error,
        }
    }
}

fn mean_and_dev(values: &[f64]) -> (f64, f64) {
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    let var = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0).max(1.0);
    (mean, var.sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DT: Duration = Duration::from_secs(1);

    /// Run a test against a plant with `value = (rate / 1000)^gain`, a lag and
    /// a dead time in whole windows, and additive noise from `noise`.
    fn identify(gain: f64, lag: f64, dead: usize, noise: impl Fn(usize) -> f64) -> Progress {
        let mut now = Instant::now();
        let mut rate = 1000.0;
        let mut test = StepTest::new(rate, gain > 0.0, now, DT * 10, DT, DT * 60);
        let mut history = vec![rate; dead + 1];
        let mut y: f64 = 1.0;
        for i in 0..400 {
            now += DT;
            history.push(rate);
            let effective: f64 = history[history.len() - 1 - dead];
            let goal = (effective / 1000.0).powf(gain);
            y += (goal - y) * (1.0 - (-1.0 / lag.max(1e-3)).exp());
            match test.observe(now, rate, Some(y + noise(i))) {
                Progress::Running { rate: next } => rate = next,
                end => return end,
            }
        }
        panic!("step test did not end");
    }

    fn model(progress: Progress) -> ProcessModel {
        match progress {
            Progress::Done(model) => model,
            other => panic!("expected a model, got {other:?}"),
        }
    }

    #[test]
    fn identifies_gain_lag_and_dead_time() {
        for (gain, lag, dead) in [(1.0, 0.0, 0), (1.0, 5.0, 5), (3.0, 8.0, 2), (-1.0, 5.0, 3)] {
            let m = model(identify(gain, lag, dead, |_| 0.0));
            let expected = f64::abs(gain);
            assert!(
                (m.gain / expected - 1.0).abs() < 0.25,
                "gain {gain} lag {lag} dead {dead}: {m:?}"
            );
            assert!(
                (m.time_constant - lag).abs() < 1.0 + 0.3 * lag,
                "gain {gain} lag {lag} dead {dead}: {m:?}"
            );
            assert!(
                (m.dead_time - dead as f64).abs() < 1.5,
                "gain {gain} lag {lag} dead {dead}: {m:?}"
            );
        }
    }

    #[test]
    fn waits_for_a_dead_time_longer_than_the_settling_check() {
        let m = model(identify(1.0, 0.0, 15, |_| 0.0));
        assert!((m.dead_time - 15.0).abs() < 1.5, "{m:?}");
    }

    #[test]
    fn noise_widens_the_step_and_does_not_break_the_fit() {
        let noise = |i: usize| 0.05 * [0.9, -1.0, 0.3, -0.6, 1.0, -0.4, -0.2][i % 7];
        let m = model(identify(1.0, 4.0, 2, noise));
        assert!((0.5..2.0).contains(&m.gain), "{m:?}");
    }

    #[test]
    fn unidentifiable_targets_are_reported() {
        assert_eq!(identify(1e-6, 0.0, 0, |_| 0.0), Progress::Flat);
        // Expected to rise with the rate, but falls.
        let mut now = Instant::now();
        let mut rate = 1000.0;
        let mut test = StepTest::new(rate, true, now, DT, DT, DT * 10);
        let end = loop {
            now += DT;
            match test.observe(now, rate, Some(1000.0 / rate)) {
                Progress::Running { rate: next } => rate = next,
                end => break end,
            }
        };
        assert!(matches!(end, Progress::Failed(_)), "{end:?}");
    }

    #[test]
    fn a_foreign_rate_change_interrupts() {
        let mut now = Instant::now();
        let mut test = StepTest::new(1000.0, true, now, DT, DT, DT * 10);
        now += DT;
        let end = test.observe(now, 500.0, Some(1.0));
        assert!(matches!(end, Progress::Interrupted(_)), "{end:?}");
    }

    #[test]
    fn simc_matches_the_published_rules() {
        let timing = LoopTiming {
            interval: 1.0,
            filter_time_constant: 0.0,
            filter_dead_time: 0.0,
        };
        let model = ProcessModel {
            gain: 2.0,
            time_constant: 6.0,
            dead_time: 2.0,
        };
        // Kc = T / (K (lambda + theta)) with lambda = theta = 2 + 1; Ti = T.
        let g = simc_gains(&model, &timing);
        assert!((g.kp - 0.5).abs() < 1e-9);
        assert!((g.ki - 0.5 / 6.0).abs() < 1e-9);
        // Slow plant: Ti = 4 (lambda + theta) = 24.
        let slow = ProcessModel {
            time_constant: 600.0,
            ..model
        };
        let g = simc_gains(&slow, &timing);
        assert!((g.kp / g.ki - 24.0).abs() < 1e-9);
    }

    #[test]
    fn simc_counts_the_filter_of_the_controller() {
        let model = ProcessModel {
            gain: 1.0,
            time_constant: 4.0,
            dead_time: 2.0,
        };
        // A slower filter becomes the main lag; half of the target's is dead
        // time: T = 10 + 2, theta = 2 + 3 + 1 + 2.
        let g = simc_gains(
            &model,
            &LoopTiming {
                interval: 1.0,
                filter_time_constant: 10.0,
                filter_dead_time: 3.0,
            },
        );
        assert!((g.kp - 12.0 / 16.0).abs() < 1e-9, "{g:?}");
        assert!((g.ki - 1.0 / 16.0).abs() < 1e-9, "{g:?}");
    }

    #[test]
    fn fallback_gains_keep_a_strongly_reacting_target_stable() {
        let timing = LoopTiming {
            interval: 1.0,
            filter_time_constant: 0.0,
            filter_dead_time: 0.0,
        };
        let secs = Duration::from_secs;
        // Integral control of a gain of 5 behind 10 s of delay.
        let g = fallback_gains(secs(0), secs(9), &timing);
        assert_eq!(g.kp, 0.0);
        assert!((g.ki * 5.0 * 10.0 - 0.5).abs() < 1e-9, "{g:?}");
        // Of 30 behind 3 s.
        let g = fallback_gains(secs(2), secs(2), &timing);
        assert!((g.ki * 30.0 * 3.0 - 0.5).abs() < 1e-9, "{g:?}");
    }

    #[test]
    fn a_curved_response_is_extrapolated_to_the_target() {
        // Latency of a queue at 90% load: 1 / (1 - load) has elasticity 9 there,
        // but falls by less over a step of 14%.
        let mut now = Instant::now();
        let mut rate = 900.0;
        let mut test = StepTest::new(rate, true, now, DT, DT, DT * 60);
        let m = loop {
            now += DT;
            let value = 0.1 / (1.0 - rate / 1000.0);
            match test.observe(now, rate, Some(value)) {
                Progress::Running { rate: next } => rate = next,
                end => break model(end),
            }
        };
        let slope = (1.0 - 0.1 / (1.0 - rate / 1000.0)) / (900.0f64 / rate).ln();
        assert!(m.gain > slope * 1.3, "{m:?}, slope {slope}");
    }

    #[test]
    fn a_metric_far_above_the_target_ends_the_test() {
        for windows in [3, 14] {
            let mut now = Instant::now();
            let mut rate = 1000.0;
            let mut test = StepTest::new(rate, true, now, DT, DT, DT * 60);
            for _ in 0..windows {
                now += DT;
                match test.observe(now, rate, Some(rate / 1000.0)) {
                    Progress::Running { rate: next } => rate = next,
                    end => panic!("{end:?}"),
                }
            }
            let end = test.observe(now + DT, rate, Some(2.5));
            assert!(matches!(end, Progress::Interrupted(_)), "{end:?}");
        }
    }

    #[test]
    fn the_useful_range_is_about_how_bad_a_falling_metric_is() {
        // Free memory: three times the target is far away, a third is far past.
        let ends_with = |value: f64| {
            let mut now = Instant::now();
            let mut test = StepTest::new(1000.0, false, now, DT, DT, DT * 60);
            let mut windows = 0;
            loop {
                now += DT;
                windows += 1;
                match test.observe(now, 1000.0, Some(value)) {
                    Progress::Interrupted(reason) => return (reason, windows),
                    Progress::Running { .. } if windows < 5 => {}
                    _ => return ("", windows),
                }
            }
        };
        assert_eq!(
            ends_with(3.0),
            ("the metric went far away from the target", 4)
        );
        assert_eq!(ends_with(0.3), ("the metric went far past the target", 1));
        assert_eq!(ends_with(2.2), ("", 5));
    }

    #[test]
    fn a_metric_far_below_the_target_ends_the_baseline() {
        let mut now = Instant::now();
        let mut test = StepTest::new(1000.0, true, now, DT, DT, DT * 60);
        let ends: Vec<bool> = [0.9, 0.3, 0.9, 0.9, 0.3, 0.3]
            .into_iter()
            .map(|value| {
                now += DT;
                let progress = test.observe(now, 1000.0, Some(value));
                matches!(progress, Progress::Interrupted(_))
            })
            .collect();
        // One noisy window does not.
        assert_eq!(ends, [false, false, false, false, false, true]);
    }

    #[test]
    fn a_noisy_baseline_is_averaged_for_longer() {
        let windows_until_step = |noise: f64| {
            let mut now = Instant::now();
            let mut test = StepTest::new(1000.0, true, now, DT, DT, DT * 60);
            (1..200usize)
                .find(|i| {
                    now += DT;
                    let value = 1.0 + noise * [1.0, -1.0, 0.7, -0.7][i % 4];
                    test.observe(now, 1000.0, Some(value));
                    test.has_stepped()
                })
                .unwrap()
        };
        assert!(windows_until_step(0.01) <= 14);
        assert!(windows_until_step(0.2) >= 30);
        assert!(windows_until_step(0.5) <= 62);
    }

    #[test]
    fn a_response_still_under_way_at_the_time_limit_is_awaited() {
        // Half of the response is visible after the limit of 60 s.
        let m = model(identify(3.0, 10.0, 52, |_| 0.0));
        assert!((2.7..4.0).contains(&m.gain), "{m:?}");
        assert!(m.dead_time > 47.0, "{m:?}");
    }

    #[test]
    fn a_noisy_response_is_averaged_for_longer_and_then_used_with_caution() {
        let noise = |i: usize| 0.23 * [1.0, -1.0, 0.7, -0.7][i % 4];
        let windows = std::cell::Cell::new(0);
        let counted = |i: usize| {
            windows.set(i + 1);
            noise(i)
        };
        model(identify(1.5, 0.0, 0, counted));
        assert!(windows.get() < 200, "{} windows", windows.get());
        // Too weak to be measured well: watched for 240 s after the
        // baseline. The gain covers the uncertainty.
        let m = model(identify(0.5, 0.0, 0, counted));
        assert!(windows.get() >= 250, "{} windows", windows.get());
        assert!((0.58..0.75).contains(&m.gain), "{m:?}");
    }

    #[test]
    fn a_response_that_never_settles_is_not_used() {
        // Drifts away linearly after the step, so any fit would be a guess.
        let mut now = Instant::now();
        let mut rate = 1000.0;
        let mut test = StepTest::new(rate, true, now, DT, DT, DT * 60);
        let mut drift = 0.0;
        let end = loop {
            now += DT;
            drift += if test.has_stepped() { 0.002 } else { 0.0 };
            match test.observe(now, rate, Some(1.0 - drift)) {
                Progress::Running { rate: next } => rate = next,
                end => break end,
            }
        };
        assert!(matches!(end, Progress::Failed(_)), "{end:?}");
        assert!(test.waited(now) >= DT * 240);
    }
}
