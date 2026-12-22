//! Validation of [`RateConfig`].

use crate::config::RateConfig;
use crate::error::{NetAnvilError, Result};

/// The lowest rate that a test can ask for, one request in about twelve days.
///
/// The time between requests is `1 / rate`. With a much smaller rate it does
/// not fit in a `Duration`, also after the rate is divided between cores.
const MIN_RPS: f64 = 1e-6;

impl RateConfig {
    /// Check that every rate is usable by the schedulers.
    pub fn validate(&self) -> Result<()> {
        let fail = |message: String| Err(NetAnvilError::Config(format!("rate: {message}")));
        let positive = |v: f64| v.is_finite() && v >= MIN_RPS;
        match self {
            Self::Static { rps } if !positive(*rps) => fail(format!(
                "rps must be a finite number >= {MIN_RPS}, got {rps}"
            )),
            Self::Static { .. } => Ok(()),
            Self::Step { steps } => {
                if steps.is_empty() {
                    return fail("at least one step is required".into());
                }
                // Zero is allowed: it expresses a pause between steps.
                if let Some((at, rps)) = steps.iter().find(|(_, r)| *r != 0.0 && !positive(*r)) {
                    return fail(format!(
                        "step at {at:?} must have an rps of 0 or a finite number >= {MIN_RPS}, got {rps}"
                    ));
                }
                if let Some(w) = steps.windows(2).find(|w| w[0].0 >= w[1].0) {
                    return fail(format!(
                        "step offsets must be strictly increasing, got {:?} then {:?}",
                        w[0].0, w[1].0
                    ));
                }
                Ok(())
            }
            Self::Adaptive {
                bounds,
                warmup,
                initial_rps,
                ..
            } => {
                if !positive(bounds.min_rps) || !positive(bounds.max_rps) {
                    return fail(format!(
                        "bounds must be finite numbers >= {MIN_RPS}, got {}..{}",
                        bounds.min_rps, bounds.max_rps
                    ));
                }
                if bounds.min_rps > bounds.max_rps {
                    return fail(format!(
                        "min_rps ({}) must be <= max_rps ({})",
                        bounds.min_rps, bounds.max_rps
                    ));
                }
                if let Some(w) = warmup {
                    if !positive(w.rps) {
                        return fail(format!(
                            "warmup rps must be a finite number >= {MIN_RPS}, got {}",
                            w.rps
                        ));
                    }
                }
                match initial_rps {
                    Some(rps) if !positive(*rps) => fail(format!(
                        "initial_rps must be a finite number >= {MIN_RPS}, got {rps}"
                    )),
                    _ => Ok(()),
                }
            }
        }
    }
}
