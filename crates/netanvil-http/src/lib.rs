//! HTTP load generation: executor (hyper on compio), generator and transformers.

mod config;
mod connect;
mod deadline;
mod error;
mod executor;
pub mod generator;
mod lifetime;
mod observed;
mod pool;
mod progress;
mod resolve;
mod stream;
mod tasks;
pub mod throttle;
mod tls;
pub mod transformer;

pub use config::{Capture, CaptureHeaders, HttpConfig, HttpExecutorFactory};
pub use executor::HttpExecutor;
pub use generator::{generator_factory, HttpGeneratorFactory, SimpleGenerator};
pub use observed::ObserveConfig;
pub use tls::build_tls_config;
pub use transformer::{
    transformer_factory, ConnectionPolicyTransformer, HeaderTransformer, HttpTransformerFactory,
    NoopTransformer,
};
