//! Validation of [`RateConfig`].

use crate::config::RateConfig;
use crate::error::{NetAnvilError, Result};

impl RateConfig {
    /// Check that the parts of the configuration fit together. The limits on
    /// each rate are checked by `TestConfig::validate`.
    pub fn validate(&self) -> Result<()> {
        let fail = |message: String| Err(NetAnvilError::Config(format!("rate: {message}")));
        match self {
            Self::Static { .. } => Ok(()),
            Self::Step { steps } if steps.is_empty() => {
                fail("at least one step is required".into())
            }
            Self::Step { steps } => match steps.windows(2).find(|w| w[0].0 >= w[1].0) {
                Some(w) => fail(format!(
                    "step offsets must be strictly increasing, got {:?} then {:?}",
                    w[0].0, w[1].0
                )),
                None => Ok(()),
            },
            Self::Adaptive { bounds, warmup, .. } => {
                if bounds.min_rps > bounds.max_rps {
                    return fail(format!(
                        "min_rps ({}) must be <= max_rps ({})",
                        bounds.min_rps, bounds.max_rps
                    ));
                }
                // A controller scales the rate, and zero stays zero.
                if bounds.min_rps == 0.0 || warmup.as_ref().is_some_and(|w| w.rps == 0.0) {
                    return fail("min_rps and the warmup rps must be greater than zero".into());
                }
                Ok(())
            }
        }
    }
}
