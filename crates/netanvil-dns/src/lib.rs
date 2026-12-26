//! DNS protocol executor for the netanvil-rs load testing framework.
//!
//! Provides a DNS executor (UDP, with TCP for truncated responses), a simple
//! round-robin generator, and minimal DNS wire format encoding/decoding.
//!
//! The [`DnsRequestSpec`] type lives in `netanvil-types` so that plugin
//! crates can implement conversion traits without depending on compio.

// What time it is and every wait come from netanvil-clock, so that tests can put
// the threads of this crate on a simulated clock. clippy.toml lists the calls.
#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

mod counter;
pub mod executor;
pub mod generator;
pub mod transformer;
pub mod wire;

pub use counter::DnsPacketSource;
pub use executor::{DnsConfig, DnsExecutor};
pub use generator::SimpleDnsGenerator;
pub use netanvil_types::dns_spec::{DnsQueryType, DnsRequestSpec};
pub use transformer::DnsNoopTransformer;
