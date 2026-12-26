//! Which connections the connection policy lets carry another request.

use std::cell::RefCell;

use netanvil_sampling::Sampler;
use netanvil_types::ConnectionPolicy;
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};

/// Applies a [`ConnectionPolicy`] to the connections of one worker.
pub struct ReusePolicy {
    policy: ConnectionPolicy,
    lifetime: Option<Sampler<u32>>,
    rng: RefCell<SmallRng>,
}

/// How often one connection was used, and may be.
#[derive(Debug, Clone, Copy)]
pub struct Uses {
    pub completed: u32,
    max: Option<u32>,
}

impl ReusePolicy {
    /// # Panics
    /// If the policy's `connection_lifetime` has invalid parameters;
    /// `TestConfig::validate` rejects those.
    pub fn new(policy: ConnectionPolicy) -> Self {
        let lifetime = match &policy {
            ConnectionPolicy::Mixed {
                connection_lifetime: Some(dist),
                ..
            } => Some(Sampler::new(dist).expect("distribution was validated with the config")),
            _ => None,
        };
        Self {
            policy,
            lifetime,
            rng: RefCell::new(SmallRng::from_entropy()),
        }
    }

    /// For a new connection.
    pub fn start(&self) -> Uses {
        let sample = |sampler: &Sampler<u32>| sampler.sample(&mut self.rng.borrow_mut());
        Uses {
            completed: 0,
            max: self.lifetime.as_ref().map(sample),
        }
    }

    /// Whether a connection may carry requests other than the one that it was opened for.
    ///
    /// This looks at the kind of the policy alone. It is also true for `Mixed` with a ratio
    /// of 0 or a lifetime of 1, although each request should open its own connection there.
    pub fn allows_reuse(&self) -> bool {
        !matches!(
            self.policy,
            ConnectionPolicy::AlwaysNew | ConnectionPolicy::NoReuse
        )
    }

    /// Count a request on a connection, before or after it. Returns whether it may carry another.
    pub fn completed(&self, uses: &mut Uses) -> bool {
        uses.completed = uses.completed.saturating_add(1);
        match &self.policy {
            ConnectionPolicy::KeepAlive => true,
            ConnectionPolicy::AlwaysNew | ConnectionPolicy::NoReuse => false,
            ConnectionPolicy::Mixed {
                persistent_ratio, ..
            } => {
                !uses.max.is_some_and(|max| uses.completed >= max)
                    && self.rng.borrow_mut().gen::<f64>() < *persistent_ratio
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::ValueDistribution;

    /// How many requests a connection carries.
    fn requests(policy: ConnectionPolicy) -> u32 {
        let policy = ReusePolicy::new(policy);
        let mut uses = policy.start();
        while policy.completed(&mut uses) && uses.completed < 1000 {}
        uses.completed
    }

    #[test]
    fn policies_decide_how_often_a_connection_is_used() {
        let mixed = |persistent_ratio, lifetime: Option<u32>| ConnectionPolicy::Mixed {
            persistent_ratio,
            connection_lifetime: lifetime.map(ValueDistribution::Fixed),
        };
        assert_eq!(requests(ConnectionPolicy::KeepAlive), 1000);
        assert_eq!(requests(ConnectionPolicy::AlwaysNew), 1);
        assert_eq!(requests(ConnectionPolicy::NoReuse), 1);
        assert_eq!(requests(mixed(1.0, None)), 1000);
        assert_eq!(requests(mixed(1.0, Some(3))), 3);
        assert_eq!(requests(mixed(0.0, Some(3))), 1);
        assert!((1..100).contains(&requests(mixed(0.5, None))));
    }
}
