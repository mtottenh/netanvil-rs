use std::iter;
use std::net::SocketAddr;

use bytes::Bytes;
use netanvil_sampling::Sampler;
use netanvil_types::distribution::ValueDistribution;
use netanvil_types::target::{TargetChanges, Targets};
use netanvil_types::{GenerateError, RequestContext, RequestGenerator};
use rand::rngs::SmallRng;
use rand::SeedableRng;

use crate::spec::UdpRequestSpec;

/// Simple round-robin UDP request generator with distribution-driven sizes.
///
/// Cycles through the configured target addresses with the same base payload.
/// With a payload size distribution, the payload is truncated or padded with
/// zeros to the sampled size.
pub struct SimpleUdpGenerator {
    targets: Vec<SocketAddr>,
    payload: Bytes,
    expect_response: bool,
    response_max_bytes: usize,
    payload_size_sampler: Option<Sampler<usize>>,
    index: usize,
    rng: SmallRng,
}

impl SimpleUdpGenerator {
    pub fn new(targets: Vec<SocketAddr>, payload: impl Into<Bytes>, expect_response: bool) -> Self {
        Self {
            targets,
            payload: payload.into(),
            expect_response,
            response_max_bytes: 65536,
            payload_size_sampler: None,
            index: 0,
            rng: SmallRng::from_entropy(),
        }
    }

    /// Set the maximum response datagram size in bytes (default: 65536).
    pub fn with_response_max_bytes(mut self, max_bytes: usize) -> Self {
        self.response_max_bytes = max_bytes;
        self
    }

    /// Set payload size distribution.
    ///
    /// In [`Sequenced`](crate::UdpMatching::Sequenced) mode, the executor's
    /// sequence number comes on top.
    ///
    /// # Panics
    /// If the parameters of the distribution are invalid.
    pub fn with_payload_size_dist(mut self, dist: ValueDistribution<usize>) -> Self {
        self.payload_size_sampler =
            Some(Sampler::new(&dist).expect("invalid payload size distribution"));
        self
    }
}

impl RequestGenerator for SimpleUdpGenerator {
    type Spec = UdpRequestSpec;

    fn generate(&mut self, _context: &RequestContext) -> Result<UdpRequestSpec, GenerateError> {
        let target = self.targets[self.index % self.targets.len()];
        self.index += 1;

        let mut payload = self.payload.clone();
        if let Some(sampler) = &self.payload_size_sampler {
            let size = sampler.sample(&mut self.rng);
            if size > self.payload.len() {
                // Zeros at the end do no harm to shorter payloads.
                let padding = iter::repeat_n(0, size - self.payload.len());
                self.payload = self.payload.iter().copied().chain(padding).collect();
            }
            payload = self.payload.slice(..size);
        }

        Ok(UdpRequestSpec {
            target,
            payload,
            expect_response: self.expect_response,
            response_max_bytes: self.response_max_bytes,
        })
    }

    fn update_targets(&mut self, targets: Targets) {
        if !targets.addrs().is_empty() {
            self.targets = targets.addrs().to_vec();
            self.index = 0;
        }
    }

    fn target_changes(&self) -> TargetChanges {
        TargetChanges::Taken
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn sampled_payloads_are_cut_or_padded() {
        let target = "127.0.0.1:1".parse().unwrap();
        let mut generator = SimpleUdpGenerator::new(vec![target], "abc", true)
            .with_payload_size_dist(ValueDistribution::Uniform { min: 0, max: 9 });
        let now = Instant::now();
        let context = RequestContext {
            request_id: 0,
            intended_time: now,
            sent_time: now,
            actual_time: now,
            dispatch_time: now,
            core_id: 0,
            is_sampled: false,
            session_id: None,
        };
        let mut sizes = [false; 10];
        for _ in 0..1000 {
            let payload = generator.generate(&context).unwrap().payload;
            assert_eq!(payload, &b"abc\0\0\0\0\0\0"[..payload.len()]);
            sizes[payload.len()] = true;
        }
        assert_eq!(sizes, [true; 10]);
    }
}
