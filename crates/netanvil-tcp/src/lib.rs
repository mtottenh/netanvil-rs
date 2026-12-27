//! TCP request-response executor for the netanvil-rs load testing framework.
//!
//! Provides a [`TcpExecutor`] that connects to a TCP target, sends a framed
//! payload, and reads the response according to the configured [`TcpFraming`]
//! strategy (raw, length-prefixed, delimiter, or fixed-size).
//!
//! # Modules
//!
//! - [`spec`] -- [`TcpRequestSpec`], [`TcpTestMode`], and [`TcpFraming`] types.
//! - [`framing`] -- Encode/decode helpers for each framing mode.
//! - [`executor`] -- [`TcpExecutor`] implementing [`RequestExecutor`](netanvil_types::RequestExecutor).
//! - [`generator`] -- [`SimpleTcpGenerator`] implementing [`RequestGenerator`](netanvil_types::RequestGenerator).
//! - [`transformer`] -- [`TcpNoopTransformer`] implementing [`RequestTransformer`](netanvil_types::RequestTransformer).
//! - [`protocol`] -- Test server protocol header encode/decode.

// What time it is and every wait come from netanvil-clock, so that tests can put
// the threads of this crate on a simulated clock. clippy.toml lists the calls.
#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

mod conn;
pub mod executor;
pub mod framing;
pub mod generator;
pub mod protocol;
pub mod spec;
pub mod transformer;

pub use executor::{TcpConfig, TcpExecutor};
pub use framing::{encode_frame, read_framed, Searched};
pub use generator::SimpleTcpGenerator;
pub use netanvil_net::ConnectOptions;
pub use protocol::{encode_header, MODE_CRR, VERSION_V2};
pub use spec::{TcpFraming, TcpRequestSpec, TcpTestMode};
pub use transformer::TcpNoopTransformer;
