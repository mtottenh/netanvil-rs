//! How much load a test is going to generate, as far as that is known before.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{RateConfig, TestConfig};

/// What a test asks of the machine that runs it.
///
/// Agents get this next to the configuration, in which the rate is missing: the
/// leader decides about it during the test.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PlannedLoad {
    /// The highest rate, in requests per second.
    pub peak_rps: f64,
    /// Requests that are due during the whole test, warmup included.
    pub requests: f64,
    /// Requests that are due in the busiest minute.
    pub busiest_minute: f64,
    /// Whether the rate depends on what is measured. The numbers are then those
    /// of a test that stays at the highest rate allowed.
    pub is_upper_bound: bool,
}

impl PlannedLoad {
    /// What a node has to do that gets this fraction of the rate.
    pub fn share(self, fraction: f64) -> Self {
        Self {
            peak_rps: self.peak_rps * fraction,
            requests: self.requests * fraction,
            busiest_minute: self.busiest_minute * fraction,
            ..self
        }
    }
}

impl TestConfig {
    /// The load of all nodes together, if nobody changes the rate meanwhile.
    pub fn planned_load(&self) -> PlannedLoad {
        const MINUTE: Duration = Duration::from_secs(60);
        let steps: &[(Duration, f64)] = match &self.rate {
            RateConfig::Step { steps } => steps,
            RateConfig::Static { .. } | RateConfig::Adaptive { .. } => {
                &[(Duration::ZERO, self.rate_ceiling())]
            }
        };
        let schedule = Schedule::new(steps);
        let due_until = |end: Duration| schedule.due_until(end.min(self.duration));
        // The rate is constant between two steps, so the busiest minute starts
        // or ends with one, or with the test.
        let offsets = steps.iter().map(|step| step.0).chain([self.duration]);
        let starts = offsets.flat_map(|t| [t, t.saturating_sub(MINUTE)]);
        let busiest_minute = starts
            .map(|start| due_until(start.saturating_add(MINUTE)) - due_until(start))
            .fold(due_until(MINUTE), f64::max);
        let mut requests = due_until(self.duration);
        if let Some(limit) = self.max_requests {
            // Those of the warmup do not count towards the limit.
            let warmup = due_until(self.warmup_duration.unwrap_or_default());
            requests = requests.min(warmup + limit as f64);
        }
        let started = steps.iter().filter(|(offset, _)| *offset < self.duration);
        let peak = started.map(|(_, rps)| *rps).fold(0.0, f64::max);
        PlannedLoad {
            peak_rps: match steps.first() {
                Some((_, rps)) => peak.max(*rps),
                None => 0.0,
            },
            requests,
            busiest_minute: busiest_minute.min(requests),
            is_upper_bound: matches!(self.rate, RateConfig::Adaptive { .. }),
        }
    }
}

/// The requests of a step schedule, added up once so that asking how many are
/// due by some moment does not mean going through all steps.
struct Schedule {
    /// In time order, the moments at which the rate changes: the requests due
    /// until then, and the rate from then on.
    points: Vec<(Duration, f64, f64)>,
}

impl Schedule {
    fn new(steps: &[(Duration, f64)]) -> Self {
        // Where each step starts (true) and ends (false) to apply.
        let mut changes = Vec::with_capacity(2 * steps.len());
        for (i, (offset, rps)) in steps.iter().enumerate() {
            // The first step also applies before its offset.
            let from = if i == 0 { Duration::ZERO } else { *offset };
            let to = steps.get(i + 1).map(|next| next.0);
            if to.is_none_or(|to| to > from) {
                changes.push((from, true, *rps));
                changes.extend(to.map(|to| (to, false, *rps)));
            }
        }
        // At the same moment, ends come first: the rate is then exactly that
        // of the new step.
        changes.sort_by_key(|&(at, starts, _)| (at, starts));

        let mut points = Vec::with_capacity(changes.len());
        let (mut due, mut rate, mut active) = (0.0, 0.0, 0usize);
        let mut last = Duration::ZERO;
        for same_time in changes.chunk_by(|a, b| a.0 == b.0) {
            let at = same_time[0].0;
            due += rate * (at - last).as_secs_f64();
            for &(_, starts, rps) in same_time {
                if starts {
                    active += 1;
                    rate += rps;
                } else {
                    active -= 1;
                    // No rounding error may be left over when no step applies.
                    rate = if active == 0 { 0.0 } else { rate - rps };
                }
            }
            points.push((at, due, rate));
            last = at;
        }
        Self { points }
    }

    fn due_until(&self, end: Duration) -> f64 {
        let passed = self.points.partition_point(|point| point.0 <= end);
        match self.points[..passed].last() {
            Some(&(at, due, rate)) => due + rate * (end - at).as_secs_f64(),
            None => 0.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BoundsConfig, ConstraintConfig};

    fn planned(rate: RateConfig, secs: u64) -> PlannedLoad {
        TestConfig {
            rate,
            duration: Duration::from_secs(secs),
            ..Default::default()
        }
        .planned_load()
    }

    fn steps(steps: &[(u64, f64)]) -> RateConfig {
        let steps = steps
            .iter()
            .map(|&(at, rps)| (Duration::from_secs(at), rps));
        RateConfig::Step {
            steps: steps.collect(),
        }
    }

    #[test]
    fn a_short_test_has_no_full_minute() {
        let load = planned(RateConfig::Static { rps: 100.0 }, 10);
        assert_eq!((load.requests, load.busiest_minute), (1000.0, 1000.0));
        assert_eq!(load.peak_rps, 100.0);
        assert!(!load.is_upper_bound);
        let load = planned(RateConfig::Static { rps: 100.0 }, 600);
        assert_eq!((load.requests, load.busiest_minute), (60_000.0, 6_000.0));
    }

    #[test]
    fn the_busiest_minute_can_be_anywhere() {
        // Two peaks of 30 s, 20 s apart: the minute has 40 s of them.
        let peaks = [(0, 1.0), (100, 10.0), (130, 1.0), (150, 10.0), (180, 1.0)];
        assert_eq!(planned(steps(&peaks), 300).busiest_minute, 420.0);
        // It is the last one, and the test ends within the last step.
        let load = planned(steps(&[(0, 1.0), (100, 10.0)]), 130);
        assert_eq!((load.requests, load.busiest_minute), (400.0, 330.0));
        // The last step comes too late, and the first counts from the start.
        let load = planned(steps(&[(5, 2.0), (90, 50.0)]), 60);
        assert_eq!((load.peak_rps, load.requests), (2.0, 120.0));
    }

    #[test]
    fn a_limit_does_not_include_the_warmup() {
        let config = TestConfig {
            rate: RateConfig::Static { rps: 100.0 },
            duration: Duration::from_secs(600),
            warmup_duration: Some(Duration::from_secs(10)),
            max_requests: Some(500),
            ..Default::default()
        };
        let load = config.planned_load();
        assert_eq!((load.requests, load.busiest_minute), (1500.0, 1500.0));
    }

    #[test]
    fn an_adaptive_test_could_use_its_highest_rate() {
        let rate: RateConfig = serde_json::from_value(serde_json::json!({ "Adaptive": {
            "bounds": serde_json::to_value(BoundsConfig { min_rps: 10.0, max_rps: 500.0 }).unwrap(),
            "constraints": Vec::<ConstraintConfig>::new(),
        }}))
        .unwrap();
        let load = planned(rate, 120).share(0.5);
        assert_eq!((load.peak_rps, load.busiest_minute), (250.0, 15_000.0));
        assert!(load.is_upper_bound);
    }

    /// The load as it was computed by going through all steps for every moment
    /// that is looked at. Plain enough to be checked by reading it.
    fn planned_load_by_all_steps(config: &TestConfig) -> (f64, f64, f64) {
        let RateConfig::Step { steps } = &config.rate else {
            unreachable!("only used for step schedules");
        };
        const MINUTE: Duration = Duration::from_secs(60);
        let due_until = |end: Duration| {
            let end = end.min(config.duration);
            let mut due = 0.0;
            for (i, (offset, rps)) in steps.iter().enumerate() {
                let from = if i == 0 { Duration::ZERO } else { *offset };
                let until = steps.get(i + 1).map_or(end, |next| next.0.min(end));
                due += rps * until.saturating_sub(from).as_secs_f64();
            }
            due
        };
        let offsets = steps.iter().map(|step| step.0).chain([config.duration]);
        let starts = offsets.flat_map(|t| [t, t.saturating_sub(MINUTE)]);
        let busiest_minute = starts
            .map(|start| due_until(start.saturating_add(MINUTE)) - due_until(start))
            .fold(due_until(MINUTE), f64::max);
        let mut requests = due_until(config.duration);
        if let Some(limit) = config.max_requests {
            let warmup = due_until(config.warmup_duration.unwrap_or_default());
            requests = requests.min(warmup + limit as f64);
        }
        let started = steps.iter().filter(|(offset, _)| *offset < config.duration);
        let peak = started.map(|(_, rps)| *rps).fold(0.0, f64::max);
        let peak = steps.first().map_or(0.0, |(_, rps)| peak.max(*rps));
        (peak, requests, busiest_minute.min(requests))
    }

    #[test]
    fn any_schedule_gives_the_load_of_going_through_all_steps() {
        // A fixed sequence (xorshift), so that a failure can be repeated.
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut below = move |limit: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % limit
        };
        for case in 0..3000 {
            let count = below(9);
            let in_order = case % 3 != 0;
            let mut steps: Vec<(Duration, f64)> = (0..count)
                .map(|_| {
                    // Coarse times, so that some are equal, and some odd ones.
                    let millis = below(20) * 17_000 + below(2) * below(1000);
                    let rps = match below(4) {
                        0 => 0.0,
                        1 => below(100) as f64,
                        _ => below(1_000_000) as f64 / 7.0,
                    };
                    (Duration::from_millis(millis), rps)
                })
                .collect();
            if in_order {
                steps.sort_by_key(|step| step.0);
            }
            let config = TestConfig {
                rate: RateConfig::Step {
                    steps: steps.clone(),
                },
                duration: Duration::from_millis(1 + below(300_000)),
                warmup_duration: (below(2) == 0).then(|| Duration::from_secs(below(100))),
                max_requests: (below(4) == 0).then(|| below(1_000_000)),
                ..Default::default()
            };
            let load = config.planned_load();
            let (peak, requests, busiest_minute) = planned_load_by_all_steps(&config);
            let new = (load.peak_rps, load.requests, load.busiest_minute);
            let old = (peak, requests, busiest_minute);
            // Steps out of order are refused by validation. They overlap, and
            // are then added up in another order, which rounds differently.
            let in_order = steps.windows(2).all(|pair| pair[0].0 <= pair[1].0);
            if in_order {
                assert_eq!(new, old, "{config:?}");
            } else {
                let margin = 1e-9 * requests.max(1.0);
                assert_eq!(new.0, old.0, "{config:?}");
                assert!(
                    (new.1 - old.1).abs() <= margin,
                    "{new:?} {old:?} {config:?}"
                );
                assert!(
                    (new.2 - old.2).abs() <= margin,
                    "{new:?} {old:?} {config:?}"
                );
            }
        }
    }

    #[test]
    fn a_long_schedule_is_added_up() {
        // One step a second, each with one request a second more than the last.
        let steps: Vec<(u64, f64)> = (0..100_000).map(|i| (i, i as f64)).collect();
        let load = planned(self::steps(&steps), 100_000);
        assert_eq!(load.peak_rps, 99_999.0);
        assert_eq!(load.requests, (99_999_u64 * 100_000 / 2) as f64);
        assert_eq!(load.busiest_minute, (99_940..100_000).sum::<u64>() as f64);
    }
}
