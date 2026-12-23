//! How fast the rate may grow when no constraint objects.

use netanvil_types::{CongestionAvoidanceConfig, IncreasePolicyConfig};

use super::policy_ticks;

/// Policy ticks of growth that one update after `dt` seconds may add. The first
/// sign that the rate is too high comes with the next update, so the size of a
/// step is limited however long the interval is.
pub fn growth_ticks(dt: f64) -> f64 {
    policy_ticks(dt).min(1.0)
}

/// Applies the increase policy and remembers the rate at which the target
/// tends to fail, so that growth slows down before reaching it again.
pub struct Growth {
    policy: IncreasePolicyConfig,
    failure_rate: Option<f64>,
}

impl Growth {
    pub fn new(policy: IncreasePolicyConfig) -> Self {
        Self {
            policy,
            failure_rate: None,
        }
    }

    /// The rate that `rate` grows to in `dt` seconds.
    pub fn grow(&self, rate: f64, dt: f64) -> f64 {
        let ticks = growth_ticks(dt);
        match &self.policy {
            IncreasePolicyConfig::Additive { increment } => rate + increment * ticks,
            IncreasePolicyConfig::Multiplicative {
                factor,
                congestion_avoidance,
            } => {
                let fast = rate * factor.powf(ticks);
                match (congestion_avoidance, self.failure_rate) {
                    (Some(ca), Some(failure)) => {
                        let slow = ca.additive_fraction * failure * ticks;
                        // Full speed up to where congestion avoidance begins,
                        // so that one long step does not jump over it.
                        fast.min(rate.max(ca.trigger_threshold * failure) + slow)
                    }
                    _ => fast,
                }
            }
        }
    }

    /// `rate` led to a backoff. Call once per episode of violations: repeated
    /// cuts during one episode happen at rates that are not the cause.
    pub fn record_failure(&mut self, rate: f64) {
        let IncreasePolicyConfig::Multiplicative {
            congestion_avoidance:
                Some(CongestionAvoidanceConfig {
                    trigger_threshold,
                    failure_rate_alpha,
                    ..
                }),
            ..
        } = &self.policy
        else {
            return;
        };
        self.failure_rate = Some(match self.failure_rate {
            // Failing before slow growth even began means that the capacity has
            // dropped. Averaging with the old value would repeat the overshoot.
            Some(old) if rate >= trigger_threshold * old => {
                failure_rate_alpha * rate + (1.0 - failure_rate_alpha) * old
            }
            _ => rate,
        });
    }

    /// `rate` is proven healthy. If that is well above where the target used to
    /// fail, its capacity has grown and the old estimate only slows us down.
    pub fn record_healthy(&mut self, rate: f64) {
        if self
            .failure_rate
            .is_some_and(|failure| rate > failure * 1.1)
        {
            self.failure_rate = None;
        }
    }

    pub fn failure_rate(&self) -> Option<f64> {
        self.failure_rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_step_does_not_jump_over_the_start_of_congestion_avoidance() {
        let mut growth = Growth::new(IncreasePolicyConfig::Multiplicative {
            factor: 2.0,
            congestion_avoidance: Some(CongestionAvoidanceConfig {
                trigger_threshold: 0.9,
                additive_fraction: 0.01,
                failure_rate_alpha: 0.5,
            }),
        });
        assert_eq!(growth.grow(800.0, 3.0), 1600.0);
        growth.record_failure(1000.0);
        // Fast up to 900, then by 1% of 1000.
        assert_eq!(growth.grow(400.0, 3.0), 800.0);
        assert_eq!(growth.grow(800.0, 3.0), 910.0);
        assert_eq!(growth.grow(910.0, 3.0), 920.0);
    }
}
