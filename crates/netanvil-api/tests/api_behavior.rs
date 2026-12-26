//! What the control API answers, and what it gives the test.
//!
//! Most tests ask a server that is a task of their own runtime, over connections
//! in memory and on a clock that only moves when they wait. Its routes, the
//! certificates of both sides and the checks of each request are those of a
//! server on the network. Either they hold the test side themselves, or a test
//! that sends nothing has it (`fake_test`), whose numbers follow from its rate
//! and the time.
//!
//! Three tests ask a server on a thread of its own, over a socket, with a real
//! load test behind it. They prove that such a test is connected to the API.

mod fake_test;

use axum::body::Body;
use axum::http::{header, Request};
use netanvil_certs::testing;
use netanvil_serve::{Audit, ClientTls, Kind, Local, Permission, Service};
use netanvil_test_servers::json;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fake_test::{Ended, FakeTest, Received};
use netanvil_api::{ControlServer, SharedState, TestSide};
use netanvil_core::{GenericTestBuilder, HealthCounters, WorkerCommand};
use netanvil_http::HttpExecutor;
use netanvil_types::target::TargetChanges;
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
// A server in the process of the test
// ---------------------------------------------------------------------------

/// A control server that is a task of the runtime of the test. Its clients reach
/// it over connections in memory.
struct Api {
    local: Local,
    /// Where its clients take it to be.
    url: String,
}

impl Api {
    /// Serve the API of the test that shows its numbers in `state`. Has to be
    /// called in a tokio runtime.
    fn of(state: SharedState) -> (Self, TestSide) {
        Self::recorded(state, Audit::default())
    }

    /// The same with this audit log.
    fn recorded(state: SharedState, audit: Audit) -> (Self, TestSide) {
        let access = testing::access(Kind::Server);
        // Nobody connects to this port.
        let (mut server, test) = ControlServer::new("127.0.0.1:0", access, state).unwrap();
        server.set_audit(audit);
        let url = format!("https://{}", server.local_addr().unwrap());
        let local = server.local();
        tokio::spawn(async move { server.serve().await.unwrap() });
        (Self { local, url }, test)
    }

    /// The answer to a request of an operator: its status and its body, which is
    /// always JSON.
    async fn request(&self, method: &str, path: &str, body: &str) -> (u16, Value) {
        self.request_as(Kind::Operator, method, path, body).await
    }

    /// The same for a client with a certificate of this kind.
    async fn request_as(&self, kind: Kind, method: &str, path: &str, body: &str) -> (u16, Value) {
        let uri = format!("{}{path}", self.url);
        let mut request = Request::builder().method(method).uri(uri);
        if !body.is_empty() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        let request = request.body(Body::from(body.to_owned())).unwrap();
        let client = testing::client(kind, Kind::Server);
        let answer = self.local.request(client.config(), request).await;
        let answer = answer.unwrap();
        let body = json::read(answer.body()).unwrap();
        (answer.status().as_u16(), body)
    }
}

/// An API whose test is played by whoever holds the other side.
fn api_alone() -> (Api, TestSide) {
    Api::of(SharedState::new())
}

/// How far into a test its API is asked: the numbers of two control intervals
/// are there, and nothing else happens at this time.
const INTO_THE_TEST: Duration = Duration::from_millis(2500);

/// The API of a test that sends nothing, at the time [`INTO_THE_TEST`].
async fn api_of_a_test(duration: Duration, rps: f64) -> (Api, FakeTest) {
    let state = SharedState::new();
    let (api, test) = Api::of(state.clone());
    let config = TestConfig {
        targets: vec!["http://target/".into()],
        duration,
        rate: RateConfig::Static { rps },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };
    let test = FakeTest::start(config, state, test);
    tokio::time::sleep(INTO_THE_TEST).await;
    (api, test)
}

/// The answer to a request that asks for nothing but success.
fn ok() -> Value {
    json!({ "ok": true })
}

fn refused(error: &str) -> Value {
    json!({ "ok": false, "error": error })
}

/// Why a test takes no commands after its requests, and before them.
const ENDING: &str = "the test is ending and sends no more requests";
const NOT_STARTED: &str = "the test has not started yet";

/// What `GET /status` says about a test that keeps to this rate: the time since
/// its start and until its end, and what it has sent.
fn shown(state: &str, secs: (f64, f64), rps: f64, requests: u64) -> Value {
    json!({
        "state": state,
        "elapsed_secs": secs.0,
        "remaining_secs": secs.1,
        "target_rps": rps,
        "request_rate_rps": rps,
        "total_requests": requests,
        "total_errors": 0,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn get_status_returns_running() {
    let (api, test) = api_of_a_test(Duration::from_secs(8), 50.0).await;
    // The numbers are those of the second control interval.
    let running = shown("running", (2.0, 6.0), 50.0, 100);
    assert_eq!(api.request("GET", "/status", "").await, (200, running));
    let expected = Ended {
        after: Duration::from_secs(8),
        requests: 400,
        received: vec![],
    };
    assert_eq!(test.end().await, expected);
}

#[test]
fn get_metrics_returns_latency_data() {
    let target = start_target_server();
    with_api_test(target, Duration::from_secs(8), 50.0, |api_addr| {
        let (status, body) = http_get(api_addr, "/metrics");
        assert_eq!(status, 200);

        let json: serde_json::Value = json::read(&body).unwrap();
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
        let json: serde_json::Value = json::read(&body).unwrap();
        assert_eq!(json["ok"], true);

        // The coordinator takes up the change at its next control interval and
        // publishes it with that interval's status. A busy machine delays the
        // interval, but the change does not need more of them: one status may
        // still have been in the making.
        let deadline = Instant::now() + Duration::from_secs(240);
        let mut outdated = std::collections::BTreeSet::new();
        loop {
            let (_, body) = http_get(api_addr, "/status");
            let json: serde_json::Value = json::read(&body).unwrap();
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

#[tokio::test(start_paused = true)]
async fn a_second_stop_is_for_those_who_do_not_want_to_wait() {
    let (api, test) = api_alone();
    assert_eq!(api.request("POST", "/stop", "").await, (200, ok()));
    let command = test.commands.try_recv();
    assert!(matches!(command, Ok(WorkerCommand::Stop)), "{command:?}");
    assert_eq!(api.request("POST", "/stop", "").await, (200, ok()));
    let command = test.commands.try_recv();
    assert!(matches!(command, Ok(WorkerCommand::StopNow)), "{command:?}");
    assert!(test.commands.is_empty());
}

/// Whatever somebody has sent before, within the same minute or not.
#[tokio::test(start_paused = true)]
async fn every_change_has_a_line_of_its_own_in_the_audit_log() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("audit");
    let state = SharedState::new();
    state.set_test(&TestConfig::default());
    state.set_target_changes(TargetChanges::Taken);
    let (api, test) = Api::recorded(state, Audit::to(log.clone()).unwrap());
    let commands = test.commands;
    // Nobody waits for more than an answer.
    tokio::spawn(async move {
        while let Ok(command) = commands.recv_async().await {
            if let WorkerCommand::ControllerUpdate { response_tx, .. } = command {
                let _ = response_tx.send(Ok(json!({ "ok": true })));
            }
        }
    });
    let lines = || -> Vec<Value> {
        let text = std::fs::read_to_string(&log).unwrap();
        let lines = text.lines().map(serde_json::from_str);
        lines.map(Result::unwrap).collect()
    };
    for i in 0..Audit::DIFFERENT + 5 {
        let signal = json!({ "name": format!("s{i}"), "value": 1 }).to_string();
        // More than a test takes, which is refused.
        api.request("PUT", "/signal", &signal).await;
    }
    let mut seen = lines().len();
    let release = || async {
        // Nobody holds it.
        for _ in 0..Service::MAX_CHANGES + 100 {
            assert_eq!(api.request("DELETE", "/hold", "").await.0, 200);
        }
    };
    release().await;
    assert_eq!(lines().len(), seen);

    let is_signal = |permission| permission == Permission::PushSignal;
    let mut routes = netanvil_api::route_list();
    routes.retain(|route| route.method != "GET" && !is_signal(route.permission));
    // Nothing else is possible afterwards.
    routes.sort_by_key(|route| route.path == "/stop");
    assert!(routes.len() > 5, "{routes:?}");
    for route in routes {
        let (method, path) = (route.method.as_str(), route.path.as_str());
        let request = format!("{method} {path}");
        // What each of them changes can be repeated, unless something has ended with it.
        let (body, before) = match request.as_str() {
            "PUT /rate" | "PUT /hold" => (r#"{"rps": 5}"#, None),
            "DELETE /hold" => ("", Some(r#"{"rps": 5}"#)),
            "PUT /controller" => (r#"{"action": "set_rate", "rps": 5}"#, None),
            "PUT /targets" => (r#"{"targets": ["http://localhost/"]}"#, None),
            "PUT /headers" => (r#"{"headers": []}"#, None),
            "POST /stop" => ("", None),
            _ => panic!("what does {request} change?"),
        };
        for _ in 0..2 {
            if let Some(hold) = before {
                assert_eq!(api.request("PUT", "/hold", hold).await.0, 200);
                seen += 1;
            }
            let answer = api.request(method, path, body).await;
            assert_eq!(answer.0, 200, "{request}: {answer:?}");
            let lines = lines();
            assert_eq!(lines.len(), seen + 1, "{request}: {:?}", lines.last());
            seen += 1;
            let last = lines.last().unwrap();
            let expected = json!([method, path, 200, "operator", 0]);
            let found = ["method", "path", "status", "kind", "left_out"].map(|name| &last[name]);
            assert_eq!(json!(found), expected);
            assert!(
                last["name"].is_string() && last["time"].is_string(),
                "{last}"
            );
        }
        if request == "DELETE /hold" {
            release().await;
        }
    }
    // The third time, nothing is left to be ended.
    assert_eq!(api.request("POST", "/stop", "").await.0, 200);
    assert_eq!(lines().len(), seen);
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

/// Such a command would have no effect.
#[tokio::test(start_paused = true)]
async fn a_test_that_is_ending_takes_no_more_commands() {
    let (api, test) = api_alone();
    let (commands, mut pushed_signals) = (test.commands, test.pushed_signals);
    // Without waiting for the first numbers.
    let no_numbers = |state| shown(state, (0.0, 0.0), 0.0, 0);
    let answer = api.request("GET", "/status", "").await;
    assert_eq!(answer, (200, no_numbers("running")));
    (test.on_drain)();
    for (method, path, body) in FOR_RUNNING_TESTS {
        let answer = api.request(method, path, body).await;
        assert_eq!(answer, (409, refused(ENDING)), "{method} {path}");
    }
    assert!(commands.is_empty());
    assert!(pushed_signals().is_empty());
    let answer = api.request("GET", "/status", "").await;
    assert_eq!(answer, (200, no_numbers("draining")));

    // Whoever stops it could not know that. The coordinator ignores the first
    // command.
    assert_eq!(api.request("POST", "/stop", "").await, (200, ok()));
    let command = commands.try_recv();
    assert!(matches!(command, Ok(WorkerCommand::Stop)), "{command:?}");
    assert_eq!(api.request("POST", "/stop", "").await, (200, ok()));
    let command = commands.try_recv();
    assert!(matches!(command, Ok(WorkerCommand::StopNow)), "{command:?}");
    assert!(commands.is_empty());
}

/// What is right for them depends on the protocol, which is not known yet.
#[tokio::test(start_paused = true)]
async fn targets_and_headers_need_a_test_whose_protocol_is_known() {
    let (api, TestSide { commands, .. }) = api_alone();
    for (path, body) in [
        ("/targets", r#"{"targets": ["http://localhost/"]}"#),
        ("/headers", r#"{"headers": []}"#),
    ] {
        let answer = api.request("PUT", path, body).await;
        assert_eq!(answer, (409, refused(NOT_STARTED)), "{path}");
    }
    assert!(commands.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_test_that_was_stopped_takes_no_more_commands() {
    let (api, test) = api_alone();
    assert_eq!(api.request("POST", "/stop", "").await, (200, ok()));
    for (method, path, body) in FOR_RUNNING_TESTS {
        let answer = api.request(method, path, body).await;
        assert_eq!(answer, (409, refused(ENDING)), "{method} {path}");
    }
    let command = test.commands.try_recv();
    assert!(matches!(command, Ok(WorkerCommand::Stop)), "{command:?}");
    assert!(test.commands.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_test_that_is_gone_takes_no_more_commands() {
    let (api, test) = api_alone();
    drop(test);
    for (method, path, body) in FOR_RUNNING_TESTS {
        let answer = api.request(method, path, body).await;
        assert_eq!(answer, (409, refused(ENDING)), "{method} {path}");
    }
    let answer = api.request("POST", "/stop", "").await;
    assert_eq!(answer, (409, refused("the test has ended")));
}

/// The coordinator drops a question that it does not get to any more.
#[tokio::test(start_paused = true)]
async fn a_question_without_an_answer_says_why() {
    let (api, test) = api_alone();
    let ends = Arc::new(AtomicBool::new(false));
    let is_ending = ends.clone();
    tokio::spawn(async move {
        let mut on_drain = Some(test.on_drain);
        while let Ok(command) = test.commands.recv_async().await {
            if is_ending.load(Ordering::SeqCst) {
                on_drain.take().unwrap()();
            }
            drop(command);
        }
    });
    let asked = tokio::time::Instant::now();
    let answer = api.request("GET", "/controller", "").await;
    assert_eq!(answer, (409, refused(NOT_STARTED)));
    ends.store(true, Ordering::SeqCst);
    let change = r#"{"action": "a"}"#;
    let answer = api.request("PUT", "/controller", change).await;
    assert_eq!(answer, (409, refused(ENDING)));
    // Whoever asked heard of it at once, both times.
    assert_eq!(asked.elapsed(), Duration::ZERO);
}

/// A coordinator that is there but does not get to the question has ten seconds.
#[tokio::test(start_paused = true)]
async fn a_question_that_a_running_test_does_not_answer_is_given_up() {
    let (api, test) = api_alone();
    let asked = tokio::time::Instant::now();
    let answer = api.request("GET", "/controller", "").await;
    assert_eq!(answer, (500, refused("timeout waiting for coordinator")));
    assert_eq!(asked.elapsed(), Duration::from_secs(10));
    assert_eq!(test.commands.len(), 1, "nobody has read it");
}

/// Nor does a question wait that nobody will ever read.
#[tokio::test(start_paused = true)]
async fn a_question_does_not_outlast_the_test() {
    let (api, test) = api_alone();
    let end = tokio::spawn(async move {
        while test.commands.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        (test.on_drain)();
        test.commands
    });
    let asked = tokio::time::Instant::now();
    let answer = api.request("GET", "/controller", "").await;
    assert_eq!(answer, (409, refused(ENDING)));
    // Whoever waits for an answer looks that often whether there still is a test.
    assert_eq!(asked.elapsed(), Duration::from_millis(100));
    assert_eq!(end.await.unwrap().len(), 1, "nobody has read it");
}

#[tokio::test(start_paused = true)]
async fn a_hold_can_be_released() {
    let (api, TestSide { commands, .. }) = api_alone();
    let held = json!({ "ok": true, "held_rps": 7.0, "controller_paused": true });
    let answer = api.request("PUT", "/hold", r#"{"rps": 7}"#).await;
    assert_eq!(answer, (200, held));
    let command = commands.try_recv();
    let held = matches!(command, Ok(WorkerCommand::Hold(HoldCommand::Hold(rps))) if rps == 7.0);
    assert!(held, "{command:?}");
    let resumed = json!({ "ok": true, "resumed": true });
    assert_eq!(api.request("DELETE", "/hold", "").await, (200, resumed));
    let command = commands.try_recv();
    let released = matches!(command, Ok(WorkerCommand::Hold(HoldCommand::Release)));
    assert!(released, "{command:?}");
    assert!(commands.is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_coordinator_gets_the_parameters_of_an_action() {
    let (api, TestSide { commands, .. }) = api_alone();
    let coordinator = tokio::spawn(async move {
        let command = commands.recv_async().await.unwrap();
        let WorkerCommand::ControllerUpdate {
            action,
            params,
            response_tx,
        } = command
        else {
            panic!("{command:?}")
        };
        response_tx.send(Ok(json!("done"))).unwrap();
        (action, params, commands)
    });
    let body = r#"{"kp": 1.5, "action": "set_gains", "ki_per_s": [2]}"#;
    let answer = api.request("PUT", "/controller", body).await;
    assert_eq!(answer, (200, json!("done")));
    let (action, params, commands) = coordinator.await.unwrap();
    assert_eq!(action, "set_gains");
    assert_eq!(params, json!({"kp": 1.5, "ki_per_s": [2]}));
    let (status, answer) = api.request("PUT", "/controller", r#"{"kp": 1.5}"#).await;
    assert_eq!((status, &answer["ok"]), (400, &false.into()), "{answer}");
    assert!(answer["error"].as_str().unwrap().contains("`action`"));
    assert!(commands.is_empty());
}

#[tokio::test(start_paused = true)]
async fn post_stop_terminates_test_early() {
    let started = tokio::time::Instant::now();
    let (api, test) = api_of_a_test(Duration::from_secs(60), 50.0).await;
    assert_eq!(api.request("POST", "/stop", "").await, (200, ok()));
    // The test hears of it at once, not at its next control interval, and has
    // sent what was due until then.
    let expected = Ended {
        after: INTO_THE_TEST,
        requests: 125,
        received: vec![(INTO_THE_TEST, Received::Stop)],
    };
    assert_eq!(test.end().await, expected);
    assert_eq!(started.elapsed(), INTO_THE_TEST);
    let draining = shown("draining", (2.5, 57.5), 50.0, 125);
    assert_eq!(api.request("GET", "/status", "").await, (200, draining));
}

#[tokio::test(start_paused = true)]
async fn put_targets_accepted() {
    let (api, test) = api_of_a_test(Duration::from_secs(5), 50.0).await;
    let body = r#"{"targets": ["http://new-target/"]}"#;
    assert_eq!(api.request("PUT", "/targets", body).await, (200, ok()));
    let targets = Received::Targets(vec!["http://new-target/".into()]);
    assert_eq!(test.end().await.received, [(INTO_THE_TEST, targets)]);
}

#[tokio::test(start_paused = true)]
async fn put_headers_accepted() {
    let (api, test) = api_of_a_test(Duration::from_secs(5), 50.0).await;
    let body = r#"{"headers": [["X-Custom", "value"]]}"#;
    assert_eq!(api.request("PUT", "/headers", body).await, (200, ok()));
    let headers = Received::Headers(vec![("X-Custom".into(), "value".into())]);
    assert_eq!(test.end().await.received, [(INTO_THE_TEST, headers)]);
}

/// Headers that a test could not have started with are refused, and the running
/// test keeps the ones it had.
#[tokio::test(start_paused = true)]
async fn put_headers_refuses_invalid_ones() {
    let (api, test) = api_of_a_test(Duration::from_secs(120), 50.0).await;
    let put = |headers: Value| {
        let body = json!({ "headers": headers }).to_string();
        let api = &api;
        async move { api.request("PUT", "/headers", &body).await }
    };
    let header = |name: &str, value: &str| vec![(name.to_string(), value.to_string())];
    let second = Duration::from_secs(1);

    assert_eq!(put(json!([["x-old", "1"]])).await, (200, ok()));
    tokio::time::sleep(second).await;
    assert_eq!(test.headers(), header("x-old", "1"));

    let refused = [
        ("bad name", "1", "invalid header name (header 2)"),
        ("x-bad-value", "a\nb", "x-bad-value"),
        ("host", "a b", "host"),
        // The requests of this test have no body.
        ("content-length", "5", "content-length"),
    ];
    for (name, value, expected) in refused {
        let (status, answer) = put(json!([["x-fine", "1"], [name, value]])).await;
        assert_eq!((status, &answer["ok"]), (400, &false.into()), "{answer}");
        let error = answer["error"].as_str().unwrap();
        assert!(error.contains(expected), "{answer}");
    }
    tokio::time::sleep(20 * second).await;
    assert_eq!(test.headers(), header("x-old", "1"));

    assert_eq!(put(json!([["x-new", "2"]])).await, (200, ok()));
    assert_eq!(api.request("POST", "/stop", "").await, (200, ok()));
    // Of the six requests about headers, the test has got the two that were not
    // refused.
    let stopped = INTO_THE_TEST + 21 * second;
    let expected = [
        (INTO_THE_TEST, Received::Headers(header("x-old", "1"))),
        (stopped, Received::Headers(header("x-new", "2"))),
        (stopped, Received::Stop),
    ];
    let ended = test.end().await;
    assert_eq!(ended.received, expected);
    assert_eq!(ended.after, stopped);
}

/// Not the answer of a handler: the service gives it in which the API runs.
#[tokio::test(start_paused = true)]
async fn not_found_for_unknown_path() {
    let (api, _test) = api_alone();
    let answer = api.request("GET", "/nonexistent", "").await;
    assert_eq!(answer, (404, refused("not found")));
}

#[tokio::test(start_paused = true)]
async fn put_rate_rejects_invalid_json() {
    let (api, test) = api_of_a_test(Duration::from_secs(5), 50.0).await;
    let (status, answer) = api.request("PUT", "/rate", "not json").await;
    assert_eq!((status, &answer["ok"]), (400, &false.into()), "{answer}");
    assert!(answer["error"].as_str().unwrap().contains("invalid JSON"));
    // Nor is a rate taken from somebody who may only look at the test.
    let rate = r#"{"rps": 200}"#;
    let answer = api.request_as(Kind::Viewer, "PUT", "/rate", rate).await;
    let no_permission = "to change and stop all tests and see everything in them you need a \
                         certificate of kind operator, and yours is of kind viewer (localhost). \
                         To ask for one: netanvil-cli certs request --as operator";
    assert_eq!(answer, (403, refused(no_permission)));
    // The test has heard nothing of either, and has kept its rate.
    let expected = Ended {
        after: Duration::from_secs(5),
        requests: 250,
        received: vec![],
    };
    assert_eq!(test.end().await, expected);
}

#[tokio::test(start_paused = true)]
async fn unusable_rates_are_rejected() {
    let (api, test) = api_of_a_test(Duration::from_secs(5), 100.0).await;
    for path in ["/rate", "/hold"] {
        for (rps, expected) in [("-1", 400), ("1e300", 400), ("0", 200), ("50", 200)] {
            let body = format!(r#"{{"rps": {rps}}}"#);
            let (status, answer) = api.request("PUT", path, &body).await;
            assert_eq!(status, expected, "{path} {rps}: {answer}");
            assert_eq!(answer["ok"], expected == 200, "{path} {rps}: {answer}");
        }
    }
    // The test has got the rates that can be used, in the order of the requests.
    let held = [0.0, 50.0, 0.0, 50.0].map(|rps| (INTO_THE_TEST, Received::Hold(rps)));
    let ended = test.end().await;
    assert_eq!(ended.received, held);
    // It was paused for no time, and has kept to the last rate for the second
    // half of its five seconds: 250 requests before, and 125 since.
    assert_eq!(ended.requests, 375);
}
