//! Responses that wait for a plugin are limited by its memory. In a file of its
//! own, as the log of the worker threads is that of the process.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use netanvil_core::GenericTestBuilder;
use netanvil_types::{
    ConnectionConfig, ExecutionResult, GenerateError, HttpRequestSpec, NoopPacketSource,
    PluginConfig, PluginLimits, PluginType, RateConfig, RequestContext, RequestExecutor,
    RequestGenerator, TestConfig,
};

const BODY: usize = 10 << 20;

/// All responses arrive at once, after the last request was sent.
struct Late {
    body: axum::body::Bytes,
    first: OnceLock<Instant>,
}

impl RequestExecutor for Late {
    type Spec = HttpRequestSpec;
    type PacketSource = NoopPacketSource;

    async fn execute(&self, _: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        let first = *self.first.get_or_init(Instant::now);
        compio::time::sleep_until(first + Duration::from_secs(1)).await;
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: Default::default(),
            status: Some(200),
            bytes_sent: 0,
            bytes_received: BODY as u64,
            response_size: BODY as u64,
            error: None,
            response_headers: None,
            // They all share the same memory.
            response_body: Some(self.body.clone()),
        }
    }
}

struct Counting(Arc<AtomicU64>);

impl RequestGenerator for Counting {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, _: &RequestContext) -> Result<HttpRequestSpec, GenerateError> {
        Ok(HttpRequestSpec {
            method: http::Method::GET,
            url: "http://localhost".into(),
            ..Default::default()
        })
    }

    fn on_response(&mut self, result: &ExecutionResult) {
        assert_eq!(result.response_body.as_ref().map(|b| b.len()), Some(BODY));
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    fn wants_responses(&self) -> bool {
        true
    }
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_worker_limits_the_responses_to_the_memory_of_the_plugin() {
    let log = Log::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();

    let config = TestConfig {
        targets: vec!["http://localhost".into()],
        duration: Duration::from_millis(500),
        rate: RateConfig::Static { rps: 40.0 },
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        },
        plugin: Some(PluginConfig {
            plugin_type: PluginType::Lua,
            source: Vec::new(),
            limits: PluginLimits {
                memory_mb: 16,
                ..Default::default()
            },
        }),
        ..Default::default()
    };
    let seen = Arc::new(AtomicU64::new(0));
    let counter = seen.clone();
    let result = GenericTestBuilder::new(
        config,
        |_| Late {
            body: vec![0; BODY].into(),
            first: OnceLock::new(),
        },
        Box::new(move |_| Box::new(Counting(counter.clone()))),
        netanvil_http::transformer_factory(Vec::new()),
    )
    .run()
    .unwrap();

    let dropped = result.total_requests - seen.load(Ordering::Relaxed);
    assert!(dropped > 0, "all of {} arrived", result.total_requests);
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    for expected in [
        "responses that wait for the plugin can take at most 16 MiB".to_owned(),
        format!("{dropped} responses did not reach on_response"),
        format!("{dropped} of them would have needed a larger --plugin-memory"),
    ] {
        assert!(log.contains(&expected), "{expected}: {log}");
    }
}
