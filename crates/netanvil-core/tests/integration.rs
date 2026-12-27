//! The whole pipeline against a real HTTP server: what is only true with a
//! socket. Everything about rates, latencies and errors that needs no socket
//! is in `engine_with_target.rs`, on a simulated clock.

mod common;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::run_test;
use netanvil_http::HttpExecutor;
use netanvil_types::{HttpProtocolConfig, ProtocolConfig, RateConfig, TestConfig};

// ---------------------------------------------------------------------------
// Test server
// ---------------------------------------------------------------------------

/// Method, path and selected headers of a request.
type Meta = (String, String, Vec<(String, String)>);

#[derive(Clone)]
struct ServerState {
    request_count: Arc<AtomicU64>,
    /// Collects (method, path, selected_headers) from requests to /echo-meta
    captured_meta: Arc<Mutex<Vec<Meta>>>,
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

    fn captured_meta(&self) -> Vec<Meta> {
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
            use axum::extract::State;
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
        cores,
        timeout: Some(Duration::from_secs(10)),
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
    config.timeout = Some(Duration::from_secs(60));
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
fn custom_headers_reach_the_server() {
    let server = start_test_server();

    let config = TestConfig {
        targets: vec![format!("http://{}/echo-meta", server.addr)],
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 50.0 },
        cores: 1,
        timeout: Some(Duration::from_secs(10)),
        control_interval: Duration::from_secs(1),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            headers: vec![
                ("X-Test-Id".into(), "netanvil-123".into()),
                ("Authorization".into(), "Bearer secret-token".into()),
            ],
            ..Default::default()
        }),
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
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 50.0 },
        cores: 1,
        timeout: Some(Duration::from_secs(10)),
        control_interval: Duration::from_secs(1),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            method: "POST".into(),
            ..Default::default()
        }),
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
