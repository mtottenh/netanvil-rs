//! Runs the engine with the HTTP components, which live in `netanvil-http`, or
//! an I/O worker without the engine.
// Each test file uses only a part of this.
#![allow(dead_code)]

use std::time::Duration;

use netanvil_core::io_worker::IoWorkerConfig;
use netanvil_core::{GenericTestBuilder, HealthCounters, ScheduledRequest, TestResult};
use netanvil_types::{HttpRequestSpec, MetricsSnapshot, RequestExecutor, TestConfig};

/// A builder with the built-in HTTP generator and transformers.
pub fn http_test<E, F>(config: TestConfig, executor_factory: F) -> GenericTestBuilder<E, F>
where
    E: RequestExecutor<Spec = HttpRequestSpec> + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
{
    let method = config
        .protocol
        .http()
        .unwrap()
        .method
        .parse()
        .expect("valid HTTP method");
    let generators = netanvil_http::generator_factory(config.targets.clone(), method, None);
    let transformers =
        netanvil_http::transformer_factory(config.protocol.http().unwrap().headers.clone());
    GenericTestBuilder::new(config, executor_factory, generators, transformers)
}

/// Run `config` with the built-in HTTP generator and transformers.
pub fn run_test<E, F>(config: TestConfig, executor_factory: F) -> netanvil_types::Result<TestResult>
where
    E: RequestExecutor<Spec = HttpRequestSpec> + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
{
    http_test(config, executor_factory).run()
}

/// Config for a worker that is controlled only through its fire channel:
/// dropping the sender stops it.
pub fn worker_config(
    fire_rx: flume::Receiver<ScheduledRequest>,
    metrics_tx: flume::Sender<MetricsSnapshot>,
    core_id: usize,
    metrics_interval: Duration,
) -> IoWorkerConfig {
    IoWorkerConfig {
        fire_rx,
        control_rx: flume::unbounded().1,
        metrics_tx,
        counting: None,
        recycle_rx: flume::unbounded().1,
        core_id,
        num_workers: core_id + 1,
        metrics_interval,
        drain_timeout: Duration::from_secs(5),
        permit: None,
        spin: true,
        max_response_bytes: 1 << 20,
        ready_tx: None,
    }
}
