//! Conditions that end a test before its time is up.

use netanvil_types::{Counts, TestConfig};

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
