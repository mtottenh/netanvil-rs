//! End-to-end integration tests: spin up a real HTTP server,
//! run the full load test pipeline, verify results.

mod common;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::run_test;
use netanvil_core::{GenericTestBuilder, WorkerCommand};
use netanvil_http::HttpExecutor;
use netanvil_types::{
    ConnectionConfig, GenerateError, HttpRequestSpec, RateConfig, RequestContext, RequestGenerator,
    SchedulerConfig, TestConfig,
};

// ---------------------------------------------------------------------------
// Test server
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct ServerState {
    request_count: Arc<AtomicU64>,
    /// Collects (method, path, selected_headers) from requests to /echo-meta
    captured_meta: Arc<Mutex<Vec<(String, String, Vec<(String, String)>)>>>,
}

struct TestServer {
    addr: SocketAddr,
    state: ServerState,
    _handle: std::thread::JoinHandle<()>,
}

impl TestServer {
    fn request_count(&self) -> u64 {
        self.state.request_count.load(Ordering::Relaxed)
    }

    fn reset_count(&self) {
        self.state.request_count.store(0, Ordering::Relaxed);
    }

    fn captured_meta(&self) -> Vec<(String, String, Vec<(String, String)>)> {
        self.state.captured_meta.lock().unwrap().clone()
    }
}

/// Listen on any free port. Load tests elsewhere on the machine can have all of
/// them in use or waiting, for a minute after a connection closes.
async fn bind_loopback() -> tokio::net::TcpListener {
    let started = Instant::now();
    let deadline = started + Duration::from_secs(120);
    let mut waiting = false;
    loop {
        match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < deadline => {
                if !waiting {
                    eprintln!("test server: no port is free, waiting for one");
                    waiting = true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            listener => {
                let listener = listener.expect("bind the test server");
                if waiting {
                    eprintln!("test server: got a port after {:?}", started.elapsed());
                }
                return listener;
            }
        }
    }
}

fn start_test_server() -> TestServer {
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let state = ServerState {
        request_count: Arc::new(AtomicU64::new(0)),
        captured_meta: Arc::new(Mutex::new(Vec::new())),
    };
    let server_state = state.clone();

    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            use axum::extract::{Path, State};
            use axum::http::Request;
            use axum::routing::{any, get};

            let app = axum::Router::new()
                .route(
                    "/",
                    get(|State(s): State<ServerState>| async move {
                        s.request_count.fetch_add(1, Ordering::Relaxed);
                        "OK"
                    }),
                )
                .route(
                    "/delay/{ms}",
                    get(
                        |State(s): State<ServerState>, Path(ms): Path<u64>| async move {
                            s.request_count.fetch_add(1, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(ms)).await;
                            format!("delayed {ms}ms")
                        },
                    ),
                )
                .route(
                    "/error",
                    get(|State(s): State<ServerState>| async move {
                        s.request_count.fetch_add(1, Ordering::Relaxed);
                        (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            "server error",
                        )
                    }),
                )
                .route(
                    "/not-found",
                    get(|State(s): State<ServerState>| async move {
                        s.request_count.fetch_add(1, Ordering::Relaxed);
                        (axum::http::StatusCode::NOT_FOUND, "not found")
                    }),
                )
                .route(
                    "/intermittent",
                    get(|State(s): State<ServerState>| async move {
                        let n = s.request_count.fetch_add(1, Ordering::Relaxed);
                        if n % 20 == 0 {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                        "OK"
                    }),
                )
                // Accepts any method, captures method + selected headers
                .route(
                    "/echo-meta",
                    any(
                        |State(s): State<ServerState>, req: Request<axum::body::Body>| async move {
                            s.request_count.fetch_add(1, Ordering::Relaxed);
                            let method = req.method().to_string();
                            let path = req.uri().path().to_string();
                            let headers: Vec<(String, String)> = req
                                .headers()
                                .iter()
                                .filter(|(k, _)| {
                                    let k = k.as_str();
                                    k.starts_with("x-") || k == "authorization"
                                })
                                .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
                                .collect();
                            s.captured_meta
                                .lock()
                                .unwrap()
                                .push((method, path, headers));
                            "OK"
                        },
                    ),
                )
                .with_state(server_state);

            let listener = bind_loopback().await;
            let addr = listener.local_addr().unwrap();
            addr_tx.send(addr).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });

    // Longer than binding may take.
    let addr = addr_rx.recv_timeout(Duration::from_secs(150)).unwrap();
    std::thread::sleep(Duration::from_millis(50));

    TestServer {
        addr,
        state,
        _handle: handle,
    }
}

fn make_config(server: &TestServer, rps: f64, duration: Duration, cores: usize) -> TestConfig {
    TestConfig {
        targets: vec![format!("http://{}/", server.addr)],
        duration,
        rate: RateConfig::Static { rps },
        num_cores: cores,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Every request of the schedule is sent and recorded once, however late a slow
/// machine gets to it: 200 per second for 3 seconds. So few fit into the queues
/// that none has to be dropped.
#[test]
fn full_pipeline_generates_load_at_target_rate() {
    let server = start_test_server();
    let mut config = make_config(&server, 200.0, Duration::from_secs(3), 2);
    config.connections.request_timeout = Some(Duration::from_secs(60));
    config.drain_timeout = Some(Duration::from_secs(60));

    let result = run_test(config, |_| {
        HttpExecutor::with_timeout(Duration::from_secs(60))
    })
    .unwrap();

    assert_eq!(result.total_errors, 0);
    assert_eq!(result.abandoned_requests, 0);
    assert_eq!(result.saturation.backpressure_drops, 0);
    assert_eq!(result.saturation.in_flight_drops, 0);
    assert!(
        (598..=602).contains(&result.total_requests),
        "expected 600 requests, got {}",
        result.total_requests
    );
    assert_eq!(server.request_count(), result.total_requests);
    let histograms = &result.histograms;
    assert_eq!(histograms.response_time.len(), result.total_requests);
    assert_eq!(histograms.service_time.len(), result.total_requests);
}

#[test]
fn rate_accuracy_across_core_counts() {
    let server = start_test_server();

    for num_cores in [1, 4] {
        // Reset server count
        server.reset_count();

        let config = make_config(&server, 150.0, Duration::from_secs(2), num_cores);
        let result = run_test(config, |_| {
            HttpExecutor::with_timeout(Duration::from_secs(10))
        })
        .unwrap();

        let expected = 300u64; // 150 RPS * 2s
        let lower = (expected as f64 * 0.65) as u64;
        let upper = (expected as f64 * 1.35) as u64;

        assert!(
            result.total_requests >= lower && result.total_requests <= upper,
            "cores={num_cores}: expected ~{expected} requests, got {} (bounds: {lower}..{upper})",
            result.total_requests
        );

        let server_count = server.request_count();
        assert!(
            server_count >= lower && server_count <= upper,
            "cores={num_cores}: server saw {server_count}, expected ~{expected}"
        );
    }
}

/// Notes when each request was due, and stops the test once enough requests
/// have followed each other at the rate of the second step.
struct ScheduleRecorder {
    inner: Box<dyn RequestGenerator<Spec = HttpRequestSpec>>,
    last: Option<Instant>,
    /// The time each request was due and since the one before, on its core.
    gaps: Arc<Mutex<Vec<(Instant, Duration)>>>,
    stop: flume::Sender<WorkerCommand>,
}

/// Whether `gap` is what a core has at `rps` in total, shared by two cores.
fn is_gap_at(gap: Duration, rps: f64) -> bool {
    gap.abs_diff(Duration::from_secs_f64(2.0 / rps)) < Duration::from_micros(10)
}

impl RequestGenerator for ScheduleRecorder {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, context: &RequestContext) -> Result<Self::Spec, GenerateError> {
        if let Some(last) = self.last.replace(context.intended_time) {
            let mut gaps = self.gaps.lock().unwrap();
            gaps.push((context.intended_time, context.intended_time - last));
            if gaps
                .iter()
                .filter(|(_, gap)| is_gap_at(*gap, 300.0))
                .count()
                == 100
            {
                let _ = self.stop.send(WorkerCommand::Stop);
            }
        }
        self.inner.generate(context)
    }
}

/// Looks at when requests were due, not at how many a machine manages to send
/// in a given time: a busy one changes the rate late.
#[test]
fn step_rate_changes_throughput() {
    let server = start_test_server();

    let config = TestConfig {
        targets: vec![format!("http://{}/", server.addr)],
        // Stopped long before, unless the second step never comes. A busy
        // machine can keep the control loop waiting for a minute.
        duration: Duration::from_secs(240),
        rate: RateConfig::Step {
            steps: vec![
                (Duration::from_secs(0), 100.0),
                (Duration::from_secs(2), 300.0),
            ],
        },
        num_cores: 2,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let gaps: Arc<Mutex<Vec<(Instant, Duration)>>> = Arc::default();
    let (stop, commands) = flume::unbounded();
    let recorded = gaps.clone();
    let generators =
        netanvil_http::generator_factory(config.targets.clone(), http::Method::GET, None);
    let result = GenericTestBuilder::new(
        config,
        |_| HttpExecutor::with_timeout(Duration::from_secs(10)),
        Box::new(move |core| {
            Box::new(ScheduleRecorder {
                inner: generators(core),
                last: None,
                gaps: recorded.clone(),
                stop: stop.clone(),
            }) as Box<dyn RequestGenerator<Spec = HttpRequestSpec>>
        }),
        netanvil_http::transformer_factory(vec![]),
    )
    .external_commands(commands)
    .run()
    .unwrap();

    let mut gaps = gaps.lock().unwrap().clone();
    // Everything that was sent was recorded once. Each core's first request has
    // no gap.
    let generated = gaps.len() as u64 + 2;
    assert_eq!(result.total_errors, 0);
    assert_eq!(result.total_requests, generated);
    assert_eq!(server.request_count(), generated);
    assert_eq!(result.histograms.response_time.len(), generated);
    // And everything that was due was sent, or there would be a longer gap. Only
    // the change of the rate makes one of another length on each core. After the
    // stop, a worker leaves out requests that it would start late.
    let is_regular = |gap| is_gap_at(gap, 100.0) || is_gap_at(gap, 300.0);
    let irregular = |gaps: &[(Instant, Duration)]| {
        let gaps = gaps.iter().filter(|(_, gap)| !is_regular(*gap));
        gaps.count() as u64
    };
    let mut fast = (0..gaps.len()).filter(|&i| is_gap_at(gaps[i].1, 300.0));
    let stopped = fast.nth(99).expect("the second step never came");
    assert_eq!(result.saturation.backpressure_drops, 0);
    assert!(irregular(&gaps[..=stopped]) <= 2, "{gaps:?}");
    let abandoned = result.abandoned_requests;
    assert!(
        irregular(&gaps) <= 2 + abandoned,
        "{abandoned} abandoned, {gaps:?}"
    );
    gaps.sort();
    let slow = gaps
        .iter()
        .filter(|(_, gap)| is_gap_at(*gap, 100.0))
        .count();
    let fast: Vec<_> = gaps
        .iter()
        .filter(|(_, gap)| is_gap_at(*gap, 300.0))
        .collect();
    assert!(slow >= 50, "only {slow} requests at the first rate");
    assert!(
        fast.len() >= 100,
        "only {} requests at the second rate",
        fast.len()
    );
    // The first request was due one gap after the start.
    let early = fast[0].0 - gaps[0].0;
    assert!(
        early >= Duration::from_millis(1900),
        "the rate changed {early:?} after the first requests"
    );
}

#[test]
fn error_endpoint_tracks_errors() {
    let server = start_test_server();

    let config = TestConfig {
        targets: vec![format!("http://{}/error", server.addr)],
        duration: Duration::from_secs(2),
        rate: RateConfig::Static { rps: 100.0 },
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| {
        HttpExecutor::with_timeout(Duration::from_secs(10))
    })
    .unwrap();

    assert!(result.total_requests > 100);
    // With default error_status_threshold=400, HTTP 500s count as errors
    assert_eq!(
        result.total_requests, result.total_errors,
        "all requests to /error should be counted as errors: {:?}",
        result.counts
    );
    assert!(
        result.error_rate > Some(0.9),
        "error rate should be ~100%, got {:?}",
        result.error_rate
    );
    let server_count = server.request_count();
    assert!(server_count > 100, "server should have received requests");
}

#[test]
fn latency_reflects_server_delay() {
    let server = start_test_server();

    let config = TestConfig {
        targets: vec![format!("http://{}/delay/50", server.addr)],
        duration: Duration::from_secs(2),
        rate: RateConfig::Static { rps: 50.0 },
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| {
        HttpExecutor::with_timeout(Duration::from_secs(10))
    })
    .unwrap();

    assert!(result.total_requests > 50);
    // Server adds 50ms delay — p50 should be at least 30ms
    assert!(
        result.latency_p50 >= Some(Duration::from_millis(30)),
        "p50 should reflect server delay: {:?}",
        result.latency_p50
    );
}

/// Holds up its worker once, as a client that cannot keep up would.
struct StallingGenerator {
    inner: Box<dyn RequestGenerator<Spec = HttpRequestSpec>>,
    generated: u64,
}

impl RequestGenerator for StallingGenerator {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, context: &RequestContext) -> Result<Self::Spec, GenerateError> {
        self.generated += 1;
        if self.generated == 100 {
            std::thread::sleep(Duration::from_secs(1));
        }
        self.inner.generate(context)
    }
}

/// Every check is either a lower bound that a slower machine only exceeds more,
/// or compares with the server's delay, far above what a request takes.
#[test]
fn coordinated_omission_detected_with_intermittent_delays() {
    const DELAY: Duration = Duration::from_millis(200);
    let server = start_test_server();

    // /intermittent delays every 20th request by DELAY. The client itself also
    // stalls once, for a second, in which 200 requests become due.
    let config = TestConfig {
        targets: vec![format!("http://{}/intermittent", server.addr)],
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 200.0 },
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let generators =
        netanvil_http::generator_factory(config.targets.clone(), http::Method::GET, None);
    let result = GenericTestBuilder::new(
        config,
        |_| HttpExecutor::with_timeout(Duration::from_secs(10)),
        Box::new(move |core| {
            Box::new(StallingGenerator {
                inner: generators(core),
                generated: 0,
            }) as Box<dyn RequestGenerator<Spec = HttpRequestSpec>>
        }),
        netanvil_http::transformer_factory(vec![]),
    )
    .run()
    .unwrap();

    assert!(result.total_requests > 300);
    assert_eq!(result.total_errors, 0);
    let response = &result.histograms.response_time;
    let service = &result.histograms.service_time;
    let delay = DELAY.as_nanos() as u64;
    // Each request once: no more than were due, and one sample of each kind.
    assert!(
        result.total_requests <= 601,
        "{} requests",
        result.total_requests
    );
    assert_eq!(response.len(), result.total_requests, "response samples");
    assert_eq!(service.len(), result.total_requests, "service samples");
    assert_eq!(
        server.request_count(),
        result.total_requests,
        "missing results"
    );

    // The server's delays show in the high percentiles: every delayed answer
    // took at least that long.
    let slow = service
        .iter_recorded()
        .filter(|v| v.value_iterated_to() >= delay);
    let slow: u64 = slow.map(|v| v.count_at_value()).sum();
    assert!(slow >= result.total_requests / 20, "{slow} slow requests");
    assert!(
        result.latency_p99 >= Some(DELAY),
        "{:?}",
        result.latency_p99
    );

    // The delay is not added to the others. Only the fastest answer is looked
    // at: a busy machine alone can delay almost every request for longer than
    // the server does.
    let fastest = Duration::from_nanos(service.min());
    assert!(fastest < DELAY, "even the fastest answer took {fastest:?}");

    // The requests due while the client stalled count their waiting time, which
    // is half a second on average for a third of all requests.
    let waited = Duration::from_nanos((response.mean() - service.mean()).max(0.0) as u64);
    assert!(
        waited >= Duration::from_millis(100),
        "latency counts only {waited:?} of waiting on average"
    );
}

// ===========================================================================
// Config-driven extensibility tests
// ===========================================================================

#[test]
fn poisson_scheduler_generates_load_at_target_rate() {
    let server = start_test_server();

    let config = TestConfig {
        targets: vec![format!("http://{}/", server.addr)],
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 200.0 },
        scheduler: SchedulerConfig::Poisson { seed: Some(42) },
        num_cores: 2,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| {
        HttpExecutor::with_timeout(Duration::from_secs(10))
    })
    .unwrap();

    let expected = 600u64; // 200 RPS * 3s
    let lower = (expected as f64 * 0.65) as u64;
    let upper = (expected as f64 * 1.35) as u64;

    assert!(
        result.total_requests >= lower && result.total_requests <= upper,
        "poisson: expected ~{expected} requests, got {} (bounds: {lower}..{upper})",
        result.total_requests
    );
    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
}

#[test]
fn custom_headers_reach_the_server() {
    let server = start_test_server();

    let config = TestConfig {
        targets: vec![format!("http://{}/echo-meta", server.addr)],
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 50.0 },
        headers: vec![
            ("X-Test-Id".into(), "netanvil-123".into()),
            ("Authorization".into(), "Bearer secret-token".into()),
        ],
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| {
        HttpExecutor::with_timeout(Duration::from_secs(10))
    })
    .unwrap();

    assert!(result.total_requests > 20);

    // Verify headers were received server-side
    let captured = server.captured_meta();
    assert!(!captured.is_empty(), "server should have captured requests");

    // Check first captured request has our custom headers
    let (_, _, headers) = &captured[0];
    let header_names: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
    assert!(
        header_names.contains(&"x-test-id"),
        "server should see x-test-id header, got: {:?}",
        headers
    );
    assert!(
        header_names.contains(&"authorization"),
        "server should see authorization header, got: {:?}",
        headers
    );

    // Verify header values
    let test_id = headers.iter().find(|(k, _)| k == "x-test-id").unwrap();
    assert_eq!(test_id.1, "netanvil-123");
}

#[test]
fn http_method_is_configurable() {
    let server = start_test_server();

    let config = TestConfig {
        targets: vec![format!("http://{}/echo-meta", server.addr)],
        method: "POST".into(),
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 50.0 },
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| {
        HttpExecutor::with_timeout(Duration::from_secs(10))
    })
    .unwrap();

    assert!(result.total_requests > 20);

    let captured = server.captured_meta();
    assert!(!captured.is_empty());

    // All requests should be POST
    for (method, _, _) in &captured {
        assert_eq!(method, "POST", "expected POST, got {method}");
    }
}

#[test]
fn error_threshold_zero_ignores_http_errors() {
    let server = start_test_server();

    let config = TestConfig {
        targets: vec![format!("http://{}/error", server.addr)],
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 100.0 },
        num_cores: 1,
        error_status_threshold: 0, // only transport errors count
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| {
        HttpExecutor::with_timeout(Duration::from_secs(10))
    })
    .unwrap();

    assert!(result.total_requests > 50);
    // With threshold=0, HTTP 500 responses are NOT counted as errors
    assert_eq!(
        result.total_errors, 0,
        "with threshold=0, HTTP errors should not be counted: {:?}",
        result.counts
    );
}

#[test]
fn error_threshold_500_only_counts_server_errors() {
    let server = start_test_server();

    // Hit the 404 endpoint — with threshold=500, this should NOT be an error
    let config = TestConfig {
        targets: vec![format!("http://{}/not-found", server.addr)],
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 100.0 },
        num_cores: 1,
        error_status_threshold: 500, // only 5xx count
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| {
        HttpExecutor::with_timeout(Duration::from_secs(10))
    })
    .unwrap();

    assert!(result.total_requests > 50);
    // 404 < 500, so no errors with this threshold
    assert_eq!(
        result.total_errors, 0,
        "404 should not be an error with threshold=500, but got {:?}",
        result.counts
    );
}

#[test]
fn error_threshold_default_counts_4xx_and_5xx() {
    let server = start_test_server();

    // Hit the 404 endpoint — with default threshold=400, this IS an error
    let config = TestConfig {
        targets: vec![format!("http://{}/not-found", server.addr)],
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 100.0 },
        num_cores: 1,
        // error_status_threshold defaults to 400
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    let result = run_test(config, |_| {
        HttpExecutor::with_timeout(Duration::from_secs(10))
    })
    .unwrap();

    assert!(result.total_requests > 50);
    assert_eq!(
        result.total_requests, result.total_errors,
        "all 404 requests should be errors with default threshold=400: {:?}",
        result.counts
    );
}
