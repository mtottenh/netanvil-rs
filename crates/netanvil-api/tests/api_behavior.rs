//! Integration tests for the HTTP control API.
//!
//! These tests start a real load test with the API server, then make
//! HTTP requests to verify control and metrics endpoints.

use netanvil_certs::testing;
use netanvil_serve::Kind;
use netanvil_test_servers::recording;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use netanvil_api::{ControlServer, SharedState, TestSide};
use netanvil_core::{GenericTestBuilder, HealthCounters, WorkerCommand};
use netanvil_http::HttpExecutor;
use netanvil_types::{HoldCommand, RateConfig, RequestExecutor, TestConfig, HIDDEN};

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

/// A connection of an operator.
fn connect(addr: &str, patience: Duration) -> impl Read + Write {
    connect_as(Kind::Operator, addr, patience)
}

fn connect_as(kind: Kind, addr: &str, patience: Duration) -> impl Read + Write {
    testing::connect(addr, &*testing::client(kind, Kind::Server), patience)
}

fn http_get(addr: &str, path: &str) -> (u16, String) {
    http_get_as(Kind::Operator, addr, path)
}

fn http_get_as(kind: Kind, addr: &str, path: &str) -> (u16, String) {
    let mut stream = connect_as(kind, addr, Duration::from_secs(5));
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
    let mut stream = connect(addr, Duration::from_secs(5));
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
    let mut stream = connect(addr, Duration::from_secs(5));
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
    let access = testing::access(Kind::Server);
    let (server, test) = ControlServer::new("127.0.0.1:0", access, shared_state.clone()).unwrap();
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
        cores: 1,
        timeout: Some(Duration::from_secs(5)),
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };

    // As the CLI does.
    shared_state.set_test(&config);
    shared_state.set_target_changes(netanvil_types::target::TargetChanges::Taken);
    let progress_state = shared_state.clone();
    let _ = connected(http_test(config), test)
        .on_progress(move |update| progress_state.update_from_progress(update))
        .run();

    verify_handle.join().unwrap();
}

/// As the runner does for the CLI.
fn connected<E, F>(builder: GenericTestBuilder<E, F>, test: TestSide) -> GenericTestBuilder<E, F>
where
    E: RequestExecutor + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
{
    let TestSide {
        commands,
        on_drain,
        pushed_signals,
    } = test;
    builder
        .external_commands(commands)
        .on_drain(on_drain)
        .pushed_signal_source(pushed_signals)
}

/// A test with the built-in HTTP components.
fn http_test(
    config: TestConfig,
) -> GenericTestBuilder<HttpExecutor, impl Fn(Option<HealthCounters>) -> HttpExecutor + Send + Sync>
{
    let method = config.protocol.http().unwrap().method.parse().unwrap();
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
        assert!(json["window"]["request_rate_rps"].as_f64().is_some());
        assert!(json["total_requests"].as_u64().is_some());
        assert!(json["window"]["latency_p99_ms"].as_f64().is_some());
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
    let (api_addr, test) = server_alone();
    let stop = || {
        let _ = http_post(&api_addr, "/stop");
        test.commands.recv_timeout(Duration::from_secs(5)).unwrap()
    };
    assert!(matches!(stop(), WorkerCommand::Stop));
    assert!(matches!(stop(), WorkerCommand::StopNow));
}

/// Every request that needs a running test.
const FOR_RUNNING_TESTS: &[(&str, &str, &str)] = &[
    ("PUT", "/rate", r#"{"rps": 5}"#),
    ("PUT", "/hold", r#"{"rps": 5}"#),
    ("DELETE", "/hold", ""),
    ("GET", "/controller", ""),
    ("PUT", "/controller", r#"{"action": "advance"}"#),
    ("PUT", "/targets", r#"{"targets": ["http://localhost/"]}"#),
    ("PUT", "/headers", r#"{"headers": []}"#),
    ("PUT", "/signal", r#"{"name": "load", "value": 5}"#),
];

fn request(addr: &str, method: &str, path: &str, body: &str) -> (u16, serde_json::Value) {
    let mut stream = connect(addr, Duration::from_secs(30));
    let json = match body {
        "" => "",
        _ => "Content-Type: application/json\r\n",
    };
    let length = body.len();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{json}Content-Length: {length}\r\n\
         Connection: close\r\n\r\n{body}"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (status, body) = parse_http_response(&response);
    (status, serde_json::from_str(&body).unwrap())
}

/// They can tell what the target answers, and quote a plugin.
#[test]
fn messages_of_errors_are_only_for_those_who_may_change_the_test() {
    let nobody = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let target = nobody.local_addr().unwrap();
    drop(nobody);
    with_api_test(target, Duration::from_secs(5), 50.0, move |api| {
        for (kind, sees_them) in [
            (Kind::Metrics, false),
            (Kind::Viewer, false),
            (Kind::Operator, true),
        ] {
            let mut said = String::new();
            for route in netanvil_api::route_list() {
                if route.method == "GET" {
                    said += &http_get_as(kind, api, &route.path).1;
                }
            }
            assert_eq!(
                said.contains("onnection refused"),
                sees_them,
                "{kind}: {said}"
            );
            assert_eq!(said.contains(HIDDEN), !sees_them, "{kind}: {said}");
            // That there are some can be known.
            assert!(
                said.contains(r#""outcome":"not_connected""#),
                "{kind}: {said}"
            );
        }
    });
}

/// A server whose test is played by whoever holds the other side.
fn server_alone() -> (String, TestSide) {
    let (access, state) = (testing::access(Kind::Server), SharedState::new());
    let (server, test) = ControlServer::new("127.0.0.1:0", access, state).unwrap();
    let addr = server.local_addr().unwrap().to_string();
    let _server_handle = server.spawn();
    (addr, test)
}

/// Such a command would have no effect.
#[test]
fn a_test_that_is_ending_takes_no_more_commands() {
    let (addr, test) = server_alone();
    let (commands, mut pushed_signals) = (test.commands, test.pushed_signals);
    // Without waiting for the first numbers.
    let (status, answer) = request(&addr, "GET", "/status", "");
    assert_eq!((status, &answer["state"]), (200, &"running".into()));
    (test.on_drain)();
    for (method, path, body) in FOR_RUNNING_TESTS {
        let (status, answer) = request(&addr, method, path, body);
        assert_eq!(status, 409, "{method} {path}: {answer}");
        assert_eq!(answer["ok"], false);
        assert!(answer["error"].as_str().unwrap().contains("ending"));
    }
    assert!(commands.is_empty());
    assert!(pushed_signals().is_empty());
    let (status, answer) = request(&addr, "GET", "/status", "");
    assert_eq!((status, &answer["state"]), (200, &"draining".into()));

    // Whoever stops it could not know that. The coordinator ignores the first
    // command.
    assert_eq!(request(&addr, "POST", "/stop", "").0, 200);
    let command = commands.try_recv();
    assert!(matches!(command, Ok(WorkerCommand::Stop)), "{command:?}");
    assert_eq!(request(&addr, "POST", "/stop", "").0, 200);
    let command = commands.try_recv();
    assert!(matches!(command, Ok(WorkerCommand::StopNow)), "{command:?}");
}

/// What is right for them depends on the protocol, which is not known yet.
#[test]
fn targets_and_headers_need_a_test_whose_protocol_is_known() {
    let (addr, TestSide { commands, .. }) = server_alone();
    for (path, body) in [
        ("/targets", r#"{"targets": ["http://localhost/"]}"#),
        ("/headers", r#"{"headers": []}"#),
    ] {
        let (status, answer) = request(&addr, "PUT", path, body);
        assert_eq!(status, 409, "{path}: {answer}");
        assert!(answer["error"].as_str().unwrap().contains("not started"));
    }
    assert!(commands.is_empty());
}

#[test]
fn a_test_that_was_stopped_takes_no_more_commands() {
    let (addr, _test) = server_alone();
    assert_eq!(request(&addr, "POST", "/stop", "").0, 200);
    for (method, path, body) in FOR_RUNNING_TESTS {
        let (status, answer) = request(&addr, method, path, body);
        assert_eq!(status, 409, "{method} {path}: {answer}");
    }
}

#[test]
fn a_test_that_is_gone_takes_no_more_commands() {
    let (addr, test) = server_alone();
    drop(test);
    for (method, path, body) in FOR_RUNNING_TESTS {
        let (status, answer) = request(&addr, method, path, body);
        assert_eq!(status, 409, "{method} {path}: {answer}");
    }
    assert_eq!(request(&addr, "POST", "/stop", "").0, 409);
}

/// The coordinator drops a question that it does not get to any more.
#[test]
fn a_question_without_an_answer_says_why() {
    let (addr, test) = server_alone();
    let ends = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let is_ending = ends.clone();
    std::thread::spawn(move || {
        let mut on_drain = Some(test.on_drain);
        for command in test.commands {
            if is_ending.load(std::sync::atomic::Ordering::SeqCst) {
                on_drain.take().unwrap()();
            }
            drop(command);
        }
    });
    let ask = || request(&addr, "GET", "/controller", "");
    let (status, answer) = ask();
    assert_eq!(status, 409, "{answer}");
    assert_eq!(answer["error"], "the test has not started yet");
    ends.store(true, std::sync::atomic::Ordering::SeqCst);
    let (status, answer) = request(&addr, "PUT", "/controller", r#"{"action": "a"}"#);
    assert_eq!(status, 409, "{answer}");
    assert!(answer["error"].as_str().unwrap().contains("ending"));
}

/// Nor does a question wait that nobody will ever read.
#[test]
fn a_question_does_not_outlast_the_test() {
    let (addr, test) = server_alone();
    let end = std::thread::spawn(move || {
        while test.commands.is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        (test.on_drain)();
        test.commands
    });
    let asked = Instant::now();
    let (status, answer) = request(&addr, "GET", "/controller", "");
    assert_eq!(status, 409, "{answer}");
    let took = asked.elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(end.join().unwrap().len(), 1, "nobody has read it");
}

#[test]
fn a_hold_can_be_released() {
    let (addr, TestSide { commands, .. }) = server_alone();
    assert_eq!(request(&addr, "PUT", "/hold", r#"{"rps": 7}"#).0, 200);
    let command = commands.try_recv();
    let held = matches!(command, Ok(WorkerCommand::Hold(HoldCommand::Hold(rps))) if rps == 7.0);
    assert!(held, "{command:?}");
    assert_eq!(request(&addr, "DELETE", "/hold", "").0, 200);
    let command = commands.try_recv();
    let released = matches!(command, Ok(WorkerCommand::Hold(HoldCommand::Release)));
    assert!(released, "{command:?}");
}

#[test]
fn the_coordinator_gets_the_parameters_of_an_action() {
    let (addr, TestSide { commands, .. }) = server_alone();
    let coordinator = std::thread::spawn(move || {
        let command = commands.recv_timeout(Duration::from_secs(20)).unwrap();
        let WorkerCommand::ControllerUpdate {
            action,
            params,
            response_tx,
        } = command
        else {
            panic!("{command:?}")
        };
        response_tx.send(Ok(serde_json::json!("done"))).unwrap();
        (action, params)
    });
    let body = r#"{"kp": 1.5, "action": "set_gains", "ki_per_s": [2]}"#;
    let (status, answer) = request(&addr, "PUT", "/controller", body);
    assert_eq!((status, answer), (200, serde_json::json!("done")));
    let (action, params) = coordinator.join().unwrap();
    assert_eq!(action, "set_gains");
    assert_eq!(params, serde_json::json!({"kp": 1.5, "ki_per_s": [2]}));
    let (status, answer) = request(&addr, "PUT", "/controller", r#"{"kp": 1.5}"#);
    assert_eq!(status, 400);
    assert!(answer["error"].as_str().unwrap().contains("`action`"));
}

#[test]
fn post_stop_terminates_test_early() {
    let target = start_target_server();
    let shared_state = SharedState::new();
    let access = testing::access(Kind::Server);
    let (server, test) = ControlServer::new("127.0.0.1:0", access, shared_state.clone()).unwrap();
    let api_addr = format!("127.0.0.1:{}", server.local_addr().unwrap().port());
    let _server_handle = server.spawn();

    let config = TestConfig {
        targets: vec![format!("http://{}/", target)],
        duration: Duration::from_secs(60), // long test
        rate: RateConfig::Static { rps: 50.0 },
        cores: 1,
        timeout: Some(Duration::from_secs(5)),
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
    let result = connected(http_test(config), test)
        .on_progress(move |update| progress_state.update_from_progress(update))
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
                ("bad name", "1", "invalid header name (header 2)"),
                ("x-bad-value", "a\nb", "x-bad-value"),
                ("host", "a b", "host"),
                // The requests of this test have no body.
                ("content-length", "5", "content-length"),
            ];
            for (name, value, expected) in refused {
                let (status, body) = put(serde_json::json!([["x-fine", "1"], [name, value]]));
                assert_eq!(status, 400, "{body}");
                assert!(body.contains(expected), "{body}");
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
