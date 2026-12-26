//! Behavioral tests for plugin response callbacks.
//!
//! Validates that generators which opt into response callbacks receive
//! ExecutionResult deliveries via the io_worker response channel.
//!
//! The worker runs on a simulated clock (`netanvil_clock::sim`), so the tests
//! take no time.

mod common;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use netanvil_clock::sim;
use netanvil_core::io_worker::{io_worker_loop, WorkerMetrics};
use netanvil_core::ScheduledRequest;
use netanvil_http::NoopTransformer;
use netanvil_metrics::HdrMetricsCollector;
use netanvil_types::{
    EventRecorder, ExecutionResult, HttpRequestSpec, NoopEventRecorder, RequestContext,
    RequestExecutor, RequestGenerator, TimingBreakdown,
};

/// What a worker takes to end after its last snapshot: `CLOSE_TURNS` times
/// `CLOSE_TURN` of the worker.
const CLOSING: Duration = Duration::from_millis(20);

// ---------------------------------------------------------------------------
// Mock executor that returns configurable status codes
// ---------------------------------------------------------------------------

struct MockExecutor {
    status: u16,
}

impl MockExecutor {
    fn new(status: u16) -> Self {
        Self { status }
    }
}

impl RequestExecutor for MockExecutor {
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, _spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: TimingBreakdown {
                total: Duration::from_micros(100),
                ..Default::default()
            },
            status: Some(self.status),
            bytes_sent: 0,
            bytes_received: 256,
            response_size: 256,
            error: None,
            response_headers: Some(vec![("X-Test".to_string(), "hello".to_string())]),
            response_body: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Stateful generator that captures response statuses via on_response
// ---------------------------------------------------------------------------

struct ResponseCapturingGenerator {
    targets: Vec<String>,
    /// Statuses received via on_response callbacks.
    captured_statuses: Vec<u16>,
    /// Total on_response calls received.
    callback_count: usize,
}

impl ResponseCapturingGenerator {
    fn new(targets: Vec<String>) -> Self {
        Self {
            targets,
            captured_statuses: Vec::new(),
            callback_count: 0,
        }
    }
}

impl RequestGenerator for ResponseCapturingGenerator {
    type Spec = HttpRequestSpec;

    fn generate(
        &mut self,
        _ctx: &RequestContext,
    ) -> Result<HttpRequestSpec, netanvil_types::GenerateError> {
        Ok(HttpRequestSpec {
            method: http::Method::GET,
            url: self.targets.first().cloned().unwrap_or_default(),
            ..Default::default()
        })
    }

    fn on_response(&mut self, result: &ExecutionResult) {
        self.callback_count += 1;
        if let Some(status) = result.status {
            self.captured_statuses.push(status);
        }
    }

    fn wants_responses(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// Generator that does NOT want responses (verifies zero overhead)
// ---------------------------------------------------------------------------

struct NoResponseGenerator;

impl RequestGenerator for NoResponseGenerator {
    type Spec = HttpRequestSpec;

    fn generate(
        &mut self,
        _ctx: &RequestContext,
    ) -> Result<HttpRequestSpec, netanvil_types::GenerateError> {
        Ok(HttpRequestSpec {
            method: http::Method::GET,
            url: "http://localhost".into(),
            ..Default::default()
        })
    }

    // Default: wants_responses() returns false, on_response is no-op
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn response_callbacks_receive_statuses() {
    let (fire_tx, fire_rx) = flume::bounded(128);
    let (metrics_tx, _metrics_rx) = flume::unbounded();

    // Wrap generator in shared state so we can inspect after the worker exits.
    // We use a wrapper that delegates to the inner generator.
    let captured_statuses: Rc<RefCell<Vec<u16>>> = Rc::new(RefCell::new(Vec::new()));
    let callback_count: Rc<Cell<usize>> = Rc::new(Cell::new(0));

    struct Wrapper {
        statuses: Rc<RefCell<Vec<u16>>>,
        count: Rc<Cell<usize>>,
    }

    impl RequestGenerator for Wrapper {
        type Spec = HttpRequestSpec;

        fn generate(
            &mut self,
            _ctx: &RequestContext,
        ) -> Result<HttpRequestSpec, netanvil_types::GenerateError> {
            Ok(HttpRequestSpec {
                method: http::Method::GET,
                url: "http://localhost".into(),
                ..Default::default()
            })
        }

        fn on_response(&mut self, result: &ExecutionResult) {
            self.count.set(self.count.get() + 1);
            if let Some(status) = result.status {
                self.statuses.borrow_mut().push(status);
            }
        }

        fn wants_responses(&self) -> bool {
            true
        }
    }

    let statuses_clone = captured_statuses.clone();
    let count_clone = callback_count.clone();

    sim::run(async {
        let now = netanvil_clock::now();
        for _ in 0..10 {
            fire_tx
                .send(ScheduledRequest {
                    intended_time: now,
                    sent_time: now,
                })
                .unwrap();
        }
        // The requests have long completed when the test ends.
        let test_takes = Duration::from_millis(100);
        sim::after(test_takes, move || drop(fire_tx));

        let generator = Wrapper {
            statuses: statuses_clone,
            count: count_clone,
        };
        let transformer = Rc::new(NoopTransformer);
        let executor = Rc::new(MockExecutor::new(200));
        let metrics = WorkerMetrics::without_warmup(HdrMetricsCollector::new(400, vec![], false));

        io_worker_loop(
            common::worker_config(fire_rx, metrics_tx, 0, Duration::from_secs(60)),
            generator,
            transformer,
            executor,
            metrics,
            Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
            Rc::new(netanvil_core::in_flight::InFlightLimit::new(None)),
        )
        .await;
        assert_eq!(sim::elapsed(), test_takes + CLOSING);
    });

    let statuses = captured_statuses.borrow();
    let count = callback_count.get();

    // The worker completes all requests and delivers their results before it exits.
    assert_eq!(count, 10);
    assert!(
        statuses.iter().all(|&s| s == 200),
        "all captured statuses should be 200, got {:?}",
        *statuses
    );
}

#[test]
fn no_response_generator_has_zero_overhead() {
    let (fire_tx, fire_rx) = flume::bounded(128);
    let (metrics_tx, _metrics_rx) = flume::unbounded();

    sim::run(async {
        let now = netanvil_clock::now();
        for _ in 0..5 {
            fire_tx
                .send(ScheduledRequest {
                    intended_time: now,
                    sent_time: now,
                })
                .unwrap();
        }
        drop(fire_tx);

        let generator = NoResponseGenerator;

        // Verify wants_responses is false
        assert!(!generator.wants_responses());

        let transformer = Rc::new(NoopTransformer);
        let executor = Rc::new(MockExecutor::new(200));
        let metrics = WorkerMetrics::without_warmup(HdrMetricsCollector::new(400, vec![], false));

        io_worker_loop(
            common::worker_config(fire_rx, metrics_tx, 0, Duration::from_secs(60)),
            generator,
            transformer,
            executor,
            metrics,
            Rc::new(NoopEventRecorder) as Rc<dyn EventRecorder>,
            Rc::new(netanvil_core::in_flight::InFlightLimit::new(None)),
        )
        .await;

        // If we reach here without panicking, the worker ran fine
        // without response callbacks. No channel was created.
    });
}
