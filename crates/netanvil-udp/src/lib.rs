//! UDP executor for the netanvil-rs load testing framework.
//!
//! This crate provides a UDP datagram executor, generator, and transformer
//! that implement the core netanvil-types traits.
//!
//! By default, datagrams contain exactly the configured payload. Servers that
//! return the start of each datagram, such as echo servers, can be tested in
//! [`UdpMatching::Sequenced`] mode, which prepends a sequence number and
//! needs only one socket per target.
//!
//! # Example
//!
//! ```no_run
//! use std::net::SocketAddr;
//! use netanvil_udp::{UdpExecutor, SimpleUdpGenerator, UdpNoopTransformer};
//!
//! let executor = UdpExecutor::new();
//! let generator = SimpleUdpGenerator::new(
//!     vec!["127.0.0.1:9000".parse().unwrap()],
//!     b"hello".to_vec(),
//!     false, // fire-and-forget
//! );
//! let transformer = UdpNoopTransformer;
//! ```

// What time it is and every wait come from netanvil-clock, so that tests can put
// the threads of this crate on a simulated clock. clippy.toml lists the calls.
#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

mod channel;
pub mod executor;
pub mod generator;
pub mod loss_tracker;
pub mod spec;
pub mod transformer;

pub use executor::{UdpConfig, UdpExecutor};
pub use generator::SimpleUdpGenerator;
pub use loss_tracker::{LossTracker, Receipt, UdpPacketSource};
pub use netanvil_types::UdpMatching;
pub use spec::UdpRequestSpec;
pub use transformer::UdpNoopTransformer;
