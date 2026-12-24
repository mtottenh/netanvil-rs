//! Conditions that end a test before its time is up.

use std::time::{Duration, Instant};

use netanvil_types::{Counts, TestConfig};

/// The first of the times `first`, `first + interval`, ... that is after `now`,
/// or `first` if that has not come yet.
///
/// The workers send their counts shortly before the coordinator looks at them.
/// If one of them went on from when it got to it, any delay would add up, and the
/// coordinator could just miss them each time.
pub(crate) fn next_in_cadence(first: Instant, interval: Duration, now: Instant) -> Instant {
    let Some(since) = now.checked_duration_since(first) else {
        return first;
    };
    let into = since.as_nanos() % interval.as_nanos().max(1);
    now + interval - Duration::from_nanos(into as u64)
}

/// Limits for the whole test, whether it runs on one node or on several.
#[derive(Debug, Clone, Default)]
pub struct Limits {
    /// Requests with an outcome.
    pub requests: Option<u64>,
    /// Requests that failed or could not be generated.
    pub failures: Option<u64>,
    /// Requests for which there was no connection to the target.
    pub refused: Option<u64>,
    pub bytes_received: Option<u64>,
}

impl Limits {
    pub fn from_config(config: &TestConfig) -> Self {
        Self {
            requests: config.max_requests,
            failures: config.autostop_threshold,
            refused: config.refusestop_threshold,
            bytes_received: config.target_bytes,
        }
    }

    pub fn is_empty(&self) -> bool {
        let limits = [
            self.requests,
            self.failures,
            self.refused,
            self.bytes_received,
        ];
        limits.iter().all(Option::is_none)
    }

    /// Whether what was measured since the end of the warmup reaches a limit.
    pub fn reached(&self, counts: &Counts) -> bool {
        let failures = counts.errors + counts.generator_errors;
        for (name, limit, count) in [
            ("max_requests", self.requests, counts.requests),
            ("autostop_threshold", self.failures, failures),
            ("refusestop_threshold", self.refused, counts.not_connected),
            ("target_bytes", self.bytes_received, counts.bytes_received),
        ] {
            if limit.is_some_and(|limit| count >= limit) {
                tracing::info!(count, "ending the test: {name} reached");
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cadence_is_kept_after_any_delay() {
        let ms = Duration::from_millis;
        let first = Instant::now() + ms(90);
        let next = |after_first| next_in_cadence(first, ms(100), first + after_first);
        assert_eq!(next_in_cadence(first, ms(100), first - ms(50)), first);
        // On time, a little late, almost too late, and after a long pause.
        for (now, expected) in [
            (ms(0), ms(100)),
            (ms(3), ms(100)),
            (ms(99), ms(100)),
            (ms(100), ms(200)),
            (ms(3_600_070), ms(3_600_100)),
        ] {
            assert_eq!(next(now), first + expected, "{now:?}");
        }
    }

    /// The counts are hardly older than the time between the two cadences, even if
    /// both sides are always a bit late, and a worker is stuck now and then.
    #[test]
    fn the_coordinator_sees_what_was_counted_just_before() {
        let ms = Duration::from_millis;
        let (interval, start) = (ms(100), Instant::now());
        // When each side gets to it, with other delays for each.
        let times = |first: Instant, delay: &dyn Fn(u64) -> Duration| {
            let mut due = first;
            let times = (0..1000).map(|i| {
                let time = due + delay(i);
                due = next_in_cadence(first, interval, time);
                time
            });
            times.collect::<Vec<_>>()
        };
        let late = |i: u64, seed: u64| Duration::from_micros(i * seed % 5000);
        let sent = times(start + interval.mul_f64(0.9), &|i| match i % 50 {
            49 => ms(330),
            _ => late(i, 104_729),
        });
        let checked = times(start + interval, &|i| late(i, 7919));
        for time in checked {
            let next = sent.partition_point(|sent| *sent <= time);
            // Unless the worker is stuck.
            if sent[next] - sent[next - 1] < 2 * interval {
                let age = time - sent[next - 1];
                assert!(age <= ms(15), "{age:?} old after {:?}", time - start);
            }
        }
    }

    #[test]
    fn each_limit_has_its_own_counter() {
        let limits = Limits::from_config(&TestConfig {
            max_requests: Some(100),
            autostop_threshold: Some(10),
            refusestop_threshold: Some(5),
            target_bytes: Some(1000),
            ..Default::default()
        });
        assert!(!limits.is_empty() && Limits::default().is_empty());
        let below = Counts {
            requests: 99,
            errors: 7,
            not_connected: 4,
            generator_errors: 2,
            bytes_received: 999,
            ..Default::default()
        };
        assert!(!limits.reached(&below));
        for more in [
            |c: &mut Counts| c.requests += 1,
            |c: &mut Counts| c.errors += 1,
            |c: &mut Counts| c.generator_errors += 1,
            |c: &mut Counts| c.not_connected += 1,
            |c: &mut Counts| c.bytes_received += 1,
        ] {
            let mut counts = below;
            more(&mut counts);
            assert!(limits.reached(&counts), "{counts:?}");
        }
    }

    #[test]
    fn errors_of_a_target_that_is_reached_are_not_refusals() {
        let limits = Limits {
            refused: Some(5),
            ..Default::default()
        };
        let counts = Counts {
            requests: 1000,
            errors: 1000,
            rejected: 1000,
            ..Default::default()
        };
        assert!(!limits.reached(&counts));
    }
}
