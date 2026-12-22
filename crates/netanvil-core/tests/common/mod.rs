//! Runs the engine with the HTTP components, which live in `netanvil-http`.

use netanvil_core::{GenericTestBuilder, HealthCounters, TestResult};
use netanvil_types::{HttpRequestSpec, RequestExecutor, TestConfig};

/// Run `config` with the built-in HTTP generator and transformers.
pub fn run_test<E, F>(config: TestConfig, executor_factory: F) -> netanvil_types::Result<TestResult>
where
    E: RequestExecutor<Spec = HttpRequestSpec> + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + 'static,
{
    let method = config.method.parse().expect("valid HTTP method");
    let generators = netanvil_http::generator_factory(config.targets.clone(), method);
    let transformers = netanvil_http::transformer_factory(
        config.headers.clone(),
        config.connections.connection_policy.clone(),
    );
    GenericTestBuilder::new(config, executor_factory, generators, transformers).run()
}
