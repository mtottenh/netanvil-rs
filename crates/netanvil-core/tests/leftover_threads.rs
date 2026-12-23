//! This file has a single test, because the count is that of the process.

use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_core::{leftover_threads, GenericTestBuilder};
use netanvil_types::{
    ConnectionPolicy, ExecutionResult, GenerateError, HttpRequestSpec, NoopPacketSource,
    RequestContext, RequestExecutor, RequestGenerator, TestConfig,
};

/// Does not come back from its first call until the test is over.
struct Stuck(Arc<std::sync::Barrier>);

impl RequestGenerator for Stuck {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, _: &RequestContext) -> Result<HttpRequestSpec, GenerateError> {
        self.0.wait();
        Err(GenerateError("too late".into()))
    }
}

struct Unused;

impl RequestExecutor for Unused {
    type Spec = HttpRequestSpec;
    type PacketSource = NoopPacketSource;

    async fn execute(&self, _: &HttpRequestSpec, _: &RequestContext) -> ExecutionResult {
        unreachable!()
    }
}

#[test]
fn stuck_threads_are_counted_until_they_end() {
    let config = TestConfig {
        duration: Duration::from_millis(200),
        num_cores: 1,
        drain_timeout: Some(Duration::ZERO),
        ..Default::default()
    };
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let stuck = barrier.clone();
    let result = GenericTestBuilder::new(
        config,
        |_| Unused,
        Box::new(move |_| Box::new(Stuck(stuck.clone()))),
        netanvil_http::transformer_factory(vec![], ConnectionPolicy::KeepAlive),
    )
    .run()
    .unwrap();
    assert_eq!(result.stuck_threads, 1);
    assert_eq!(leftover_threads(Duration::ZERO), 1);

    barrier.wait();
    let deadline = Instant::now() + Duration::from_secs(20);
    while leftover_threads(Duration::ZERO) > 0 {
        assert!(Instant::now() < deadline, "still counted");
        std::thread::sleep(Duration::from_millis(5));
    }
}
