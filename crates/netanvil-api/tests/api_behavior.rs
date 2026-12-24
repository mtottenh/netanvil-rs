//! Integration tests for the HTTP control API.
//!
//! These tests start a real load test with the API server, then make
//! HTTP requests to verify control and metrics endpoints.

use netanvil_test_servers::recording;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use netanvil_api::{ControlServer, SharedState};
use netanvil_core::{GenericTestBuilder, HealthCounters, WorkerCommand};
use netanvil_http::HttpExecutor;
use netanvil_types::{ConnectionConfig, RateConfig, TestConfig};

// ---------------------------------------------------------------------------
// Test HTTP server (target for load test)
// ---------------------------------------------------------------------------

fn start_target_server() -> SocketAddr {
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            use axum::routing::get;
            let app = axum::Router::new().route("/", get(|| async { "OK" }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            addr_tx.send(listener.local_addr().unwrap()).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    let addr = addr_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    addr
}

// ---------------------------------------------------------------------------
// Simple HTTP client helpers (no extra deps)
// ---------------------------------------------------------------------------

fn http_get(addr: &str, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    parse_http_response(&response)
}

fn http_put(addr: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "PUT {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    parse_http_response(&response)
}

fn http_post(addr: &str, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    parse_http_response(&response)
}

fn parse_http_response(raw: &str) -> (u16, String) {
    let parts: Vec<&str> = raw.splitn(2, "\r\n\r\n").collect();
    let status_line = raw.lines().next().unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = parts.get(1).unwrap_or(&"").to_string();
    (status_code, body)
}

// ---------------------------------------------------------------------------
// Helper: run a test with API in the background, call a verification function
// ---------------------------------------------------------------------------

fn with_api_test(
    target_addr: SocketAddr,
    duration: Duration,
    rps: f64,
    verify: impl FnOnce(&str) + Send + 'static,
) {
    let shared_state = SharedState::new();
    let (ext_cmd_tx, ext_cmd_rx) = flume::unbounded();

    let server = ControlServer::new(
        "127.0.0.1:0",
        Default::default(),
        shared_state.clone(),
        ext_cmd_tx,
    )
    .unwrap();
    let api_addr = format!("127.0.0.1:{}", server.local_addr().unwrap().port());
    let _server_handle = server.spawn();

    // Run verification in a background thread (the test body runs while the load test is active)
    let verify_handle = std::thread::spawn(move || {
        // Wait for at least two coordinator ticks (control_interval=1s) plus
        // metrics collection (metrics_interval=500ms) so the API has real data.
        std::thread::sleep(Duration::from_millis(3000));
        verify(&api_addr);
    });

    let config = TestConfig {
        targets: vec![format!("http://{}/", target_addr)],
        duration,
        rate: RateConfig::Static { rps },
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    // As the CLI does.
    shared_state.set_test(&config);
    let progress_state = shared_state.clone();
    let _ = http_test(config)
        .on_progress(move |update| progress_state.update_from_progress(update))
        .external_commands(ext_cmd_rx)
        .run();

    verify_handle.join().unwrap();
}

/// A test with the built-in HTTP components.
fn http_test(
    config: TestConfig,
) -> GenericTestBuilder<HttpExecutor, impl Fn(Option<HealthCounters>) -> HttpExecutor + Send + Sync>
{
    let method = config.method.parse().unwrap();
    let generators = netanvil_http::generator_factory(config.targets.clone(), method, None);
    let transformers = netanvil_http::transformer_factory(vec![]);
    GenericTestBuilder::new(
        config,
        |_| HttpExecutor::with_timeout(Duration::from_secs(5)),
        generators,
        transformers,
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn get_status_returns_running() {
    let target = start_target_server();
    with_api_test(target, Duration::from_secs(8), 50.0, |api_addr| {
        let (status, body) = http_get(api_addr, "/status");
        assert_eq!(status, 200);

        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["state"], "running");
        assert!(json["elapsed_secs"].as_f64().unwrap() > 0.0);
        assert!(json["total_requests"].as_u64().unwrap() > 0);
    });
}

#[test]
fn get_metrics_returns_latency_data() {
    let target = start_target_server();
    with_api_test(target, Duration::from_secs(8), 50.0, |api_addr| {
        let (status, body) = http_get(api_addr, "/metrics");
        assert_eq!(status, 200);

        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(json["current_rps"].as_f64().is_some());
        assert!(json["total_requests"].as_u64().is_some());
        assert!(json["latency_p99_ms"].as_f64().is_some());
    });
}

#[test]
fn put_rate_changes_target_rps() {
    let target = start_target_server();
    // Ends by POST /stop, as soon as the new rate is seen.
    with_api_test(target, Duration::from_secs(300), 50.0, |api_addr| {
        // Update rate
        let (status, body) = http_put(api_addr, "/rate", r#"{"rps": 200.0}"#);
        assert_eq!(status, 200);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["ok"], true);

        // The coordinator takes up the change at its next control interval and
        // publishes it with that interval's status. A busy machine delays the
        // interval, but the change does not need more of them: one status may
        // still have been in the making.
        let deadline = Instant::now() + Duration::from_secs(240);
        let mut outdated = std::collections::BTreeSet::new();
        loop {
            let (_, body) = http_get(api_addr, "/status");
            let json: serde_json::Value = serde_json::from_str(&body).unwrap();
            let target_rps = json["target_rps"].as_f64().unwrap();
            if target_rps > 100.0 {
                break;
            }
            // Each status has a time of its own.
            outdated.insert(json["elapsed_secs"].as_f64().unwrap().to_bits());
            // The first may be from before the request.
            if outdated.len() > 2 || Instant::now() > deadline {
                http_post(api_addr, "/stop");
                panic!(
                    "target RPS is still {target_rps} after {} status updates",
                    outdated.len()
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        http_post(api_addr, "/stop");
    });
}

#[test]
fn a_second_stop_is_for_those_who_do_not_want_to_wait() {
    let (commands, received) = flume::unbounded();
    let access = Default::default();
    let server = ControlServer::new("127.0.0.1:0", access, SharedState::new(), commands).unwrap();
    let api_addr = server.local_addr().unwrap().to_string();
    let _server_handle = server.spawn();
    let mut stop = || {
        let _ = http_post(&api_addr, "/stop");
        received.recv_timeout(Duration::from_secs(5)).unwrap()
    };
    assert!(matches!(stop(), WorkerCommand::Stop));
    assert!(matches!(stop(), WorkerCommand::StopNow));
}

#[test]
fn post_stop_terminates_test_early() {
    let target = start_target_server();
    let shared_state = SharedState::new();
    let (ext_cmd_tx, ext_cmd_rx) = flume::unbounded();

    let server = ControlServer::new(
        "127.0.0.1:0",
        Default::default(),
        shared_state.clone(),
        ext_cmd_tx,
    )
    .unwrap();
    let api_addr = format!("127.0.0.1:{}", server.local_addr().unwrap().port());
    let _server_handle = server.spawn();

    let config = TestConfig {
        targets: vec![format!("http://{}/", target)],
        duration: Duration::from_secs(60), // long test
        rate: RateConfig::Static { rps: 50.0 },
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    // Send stop after 2 seconds (must be > control_interval for coordinator to process)
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        let _ = http_post(&api_addr, "/stop");
    });

    let progress_state = shared_state.clone();
    let start = std::time::Instant::now();
    let result = http_test(config)
        .on_progress(move |update| progress_state.update_from_progress(update))
        .external_commands(ext_cmd_rx)
        .run()
        .unwrap();

    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "test should stop early via API, took {:?}",
        elapsed
    );
    assert!(result.total_requests > 0);
}

#[test]
fn put_targets_accepted() {
    let target = start_target_server();
    with_api_test(target, Duration::from_secs(5), 50.0, |api_addr| {
        let (status, body) = http_put(
            api_addr,
            "/targets",
            r#"{"targets": ["http://new-target/"]}"#,
        );
        assert_eq!(status, 200);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["ok"], true);
    });
}

#[test]
fn put_headers_accepted() {
    let target = start_target_server();
    with_api_test(target, Duration::from_secs(5), 50.0, |api_addr| {
        let (status, body) = http_put(
            api_addr,
            "/headers",
            r#"{"headers": [["X-Custom", "value"]]}"#,
        );
        assert_eq!(status, 200);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["ok"], true);
    });
}

/// Headers that a test could not have started with are refused, and the running
/// test keeps the ones it had.
#[test]
fn put_headers_refuses_invalid_ones() {
    let target = recording::http_with_headers();
    let seen = target.clone();
    with_api_test(
        target.addr,
        Duration::from_secs(120),
        50.0,
        move |api_addr| {
            let put = |headers: serde_json::Value| {
                let body = serde_json::json!({ "headers": headers }).to_string();
                http_put(api_addr, "/headers", &body)
            };
            let text = |request: &Vec<u8>| String::from_utf8_lossy(request).into_owned();
            let wait_for = |what: &str, done: &dyn Fn(Vec<Vec<u8>>) -> bool| {
                let deadline = Instant::now() + Duration::from_secs(60);
                while !done(seen.requests()) {
                    assert!(Instant::now() < deadline, "no {what}");
                    std::thread::sleep(Duration::from_millis(50));
                }
            };
            let wait_for_header = |header: &str| {
                wait_for(header, &|requests| {
                    requests.last().is_some_and(|r| text(r).contains(header))
                })
            };

            assert_eq!(put(serde_json::json!([["x-old", "1"]])).0, 200);
            wait_for_header("x-old: 1");

            let refused = [
                ("bad name", "1"),
                ("x-bad-value", "a\nb"),
                ("host", "a b"),
                // The requests of this test have no body.
                ("content-length", "5"),
            ];
            for (name, value) in refused {
                let (status, body) = put(serde_json::json!([["x-fine", "1"], [name, value]]));
                assert_eq!(status, 400, "{body}");
                assert!(body.contains(name), "{body}");
            }
            let before = seen.requests().len();
            wait_for("further requests", &|requests| requests.len() > before + 20);
            for request in &seen.requests()[before..] {
                let request = text(request);
                assert!(request.contains("x-old: 1"), "{request}");
                assert!(!request.contains("x-fine"), "{request}");
            }

            assert_eq!(put(serde_json::json!([["x-new", "2"]])).0, 200);
            wait_for_header("x-new: 2");
            http_post(api_addr, "/stop");
        },
    );
}

#[test]
fn not_found_for_unknown_path() {
    let target = start_target_server();
    with_api_test(target, Duration::from_secs(5), 50.0, |api_addr| {
        let (status, body) = http_get(api_addr, "/nonexistent");
        assert_eq!(status, 404);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["ok"], false);
    });
}

#[test]
fn put_rate_rejects_invalid_json() {
    let target = start_target_server();
    with_api_test(target, Duration::from_secs(5), 50.0, |api_addr| {
        let (status, body) = http_put(api_addr, "/rate", "not json");
        assert_eq!(status, 400);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["ok"], false);
        assert!(json["error"].as_str().unwrap().contains("invalid JSON"));
    });
}

#[test]
fn unusable_rates_are_rejected() {
    let target = start_target_server();
    with_api_test(target, Duration::from_secs(5), 50.0, |api_addr| {
        for path in ["/rate", "/hold"] {
            for (rps, expected) in [("-1", 400), ("1e300", 400), ("0", 200), ("50", 200)] {
                let (status, body) = http_put(api_addr, path, &format!(r#"{{"rps": {rps}}}"#));
                assert_eq!(status, expected, "{path} {rps}: {body}");
            }
        }
    });
}
