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
        let due_until = |end: Duration| {
            let end = end.min(self.duration);
            let mut due = 0.0;
            for (i, (offset, rps)) in steps.iter().enumerate() {
                // The first step also applies before its offset.
                let from = if i == 0 { Duration::ZERO } else { *offset };
                let until = steps.get(i + 1).map_or(end, |next| next.0.min(end));
                due += rps * until.saturating_sub(from).as_secs_f64();
            }
            due
        };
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
}
