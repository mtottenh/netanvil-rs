//! Integration tests for the leader daemon API.
//!
//! Spins up a real leader API server on a random port and tests the
//! CRUD endpoints via raw HTTP.

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;

use netanvil_agent::AgentServer;
use netanvil_certs::testing::{self, Machine};
use netanvil_distributed::leader_api::{self, LeaderApiState};
use netanvil_distributed::{
    Answer, LeaderMetricsState, QueueConfig, ResultStore, TestId, TestQueue, TestStatus,
};
use netanvil_proto::log::Log;
use netanvil_proto::watch::{Phase, State};
use netanvil_serve::{Access, ClientTls, Kind, Port, Service};
use netanvil_test_servers::{json, recording};
use serde_json::{json, Value};

/// A leader that accepts tests but does not run them.
fn start_server() -> (String, Arc<LeaderApiState>) {
    serve(None)
}

/// A leader and its agent. Unlike in the daemon, one thread runs the tests and answers.
fn start_leader_and_agent() -> String {
    start_leader_with_results().0
}

/// Same, and the directory with the results.
fn start_leader_with_results() -> (String, std::path::PathBuf) {
    let addr = start_agent(testing::access(Kind::Agent));
    let dir = tempfile::tempdir().unwrap();
    let addr = serve_in(dir.path(), Some(addr)).0;
    let path = dir.path().to_path_buf();
    std::mem::forget(dir);
    (addr, path)
}

fn start_agent(access: Access) -> String {
    let agent = AgentServer::new("127.0.0.1:0", 1, None, access).unwrap();
    let addr = agent.local_addr().unwrap().to_string();
    std::thread::spawn(move || agent.run());
    addr
}

fn serve(agent: Option<String>) -> (String, Arc<LeaderApiState>) {
    let dir = tempfile::tempdir().unwrap();
    let served = serve_in(dir.path(), agent);
    // Keep the tempdir alive by leaking it (tests are short-lived).
    std::mem::forget(dir);
    served
}

fn serve_in(dir: &std::path::Path, agent: Option<String>) -> (String, Arc<LeaderApiState>) {
    serve_as(dir, agent, testing::client(Kind::Leader, Kind::Agent))
}

/// `leader` is for its agent.
fn serve_as(
    dir: &std::path::Path,
    agent: Option<String>,
    leader: Arc<dyn ClientTls>,
) -> (String, Arc<LeaderApiState>) {
    let store = ResultStore::open(dir, 1000).unwrap();
    let queue = TestQueue::new(store).for_watchers(Arc::new(Log::new(100)));

    let state = Arc::new(LeaderApiState {
        queue,
        leader_metrics: LeaderMetricsState::new(leader.clone()),
    });

    let access = testing::access(Kind::Server);
    let service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
    let addr = service.local_addr().unwrap().to_string();
    let server_state = state.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let config = QueueConfig {
            workers: agent.iter().cloned().collect(),
            tls: leader,
            external_metrics: None,
            leader_metrics: server_state.leader_metrics.clone(),
        };
        let queue = server_state.queue.clone();
        rt.block_on(async {
            let api = leader_api::serve(service, server_state);
            match agent {
                Some(_) => tokio::select! {
                    result = api => result.unwrap(),
                    _ = queue.run_scheduler(config) => {}
                },
                None => api.await.unwrap(),
            }
        });
    });

    (addr, state)
}

fn http_request(addr: &str, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
    let patience = Duration::from_secs(5);
    let operator = testing::client(Kind::Operator, Kind::Server);
    let mut stream = testing::connect(addr, &*operator, patience);
    stream.sock.set_write_timeout(Some(patience)).unwrap();

    let body_bytes = body.unwrap_or("");
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body_bytes}",
        body_bytes.len()
    );
    stream.write_all(request.as_bytes()).unwrap();

    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();

    // Parse status code and body.
    let status_line = response.lines().next().unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();

    (status_code, body)
}

fn get(addr: &str, path: &str) -> (u16, serde_json::Value) {
    let (status, body) = http_request(addr, "GET", path, None);
    let json: serde_json::Value = json::read(&body).unwrap_or_default();
    (status, json)
}

fn post(addr: &str, path: &str, body: &str) -> (u16, serde_json::Value) {
    let (status, resp) = http_request(addr, "POST", path, Some(body));
    let json: serde_json::Value = json::read(&resp).unwrap_or_default();
    (status, json)
}

fn delete(addr: &str, path: &str) -> (u16, serde_json::Value) {
    let (status, body) = http_request(addr, "DELETE", path, None);
    let json: serde_json::Value = json::read(&body).unwrap_or_default();
    (status, json)
}

fn valid_spec_json() -> String {
    r#"{
        "targets": ["http://localhost:9999"],
        "duration": "10s",
        "rate": {"type": "Static", "rps": 100}
    }"#
    .to_string()
}

#[test]
fn health_endpoint_returns_ok() {
    let (addr, _) = start_server();
    let (status, body) = get(&addr, "/health");
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
}

#[test]
fn not_found_for_unknown_path() {
    let (addr, _) = start_server();
    let (status, body) = get(&addr, "/nonexistent");
    assert_eq!(status, 404);
    assert_eq!(body["ok"], false);
}

#[test]
fn create_test_returns_id_and_queued_status() {
    let (addr, _) = start_server();
    let (status, body) = post(&addr, "/tests", &valid_spec_json());
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["ok"], true);
    assert!(body["test"]["id"].as_str().unwrap().starts_with("t-"));
    assert_eq!(body["test"]["status"], "queued");
}

/// It would be refused when its turn comes, and until then a certificate can be renewed.
#[test]
fn whoever_submits_a_test_hears_which_certificates_it_outlasts() {
    let machine = Machine::new();
    machine.renew(Kind::Leader, Some("20d".parse().unwrap()));
    machine.renew(Kind::Agent, Some("10d".parse().unwrap()));
    let agent = start_agent(machine.access(Kind::Agent));
    let dir = tempfile::tempdir().unwrap();
    let leader = machine.client(Kind::Leader, Kind::Agent);
    let (addr, _) = serve_as(dir.path(), Some(agent.clone()), leader);
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    let known = || get(&addr, "/agents").1["agents"][0]["certificate_until"].clone();
    while !known().is_string() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }

    let submit = |days: u32| {
        let mut spec: serde_json::Value = serde_json::from_str(&valid_spec_json()).unwrap();
        spec["duration"] = format!("{}h", 24 * days).into();
        let (status, answer) = post(&addr, "/tests", &spec.to_string());
        assert_eq!(status, 200, "{answer}");
        let warnings = answer["warnings"].as_array().unwrap().iter();
        let warnings = warnings.map(|warning| warning.as_str().unwrap().to_string());
        warnings.collect::<Vec<_>>()
    };
    // This one runs, and all others wait.
    assert_eq!(submit(9), Vec::<String>::new());
    for (days, expected) in [
        (10, &[(agent.as_str(), "certs renew agent")][..]),
        (
            20,
            &[
                ("this leader", "certs renew leader"),
                (agent.as_str(), "certs renew agent"),
            ],
        ),
    ] {
        let warnings = submit(days);
        assert_eq!(warnings.len(), expected.len(), "{warnings:?}");
        for (warning, (whose, remedy)) in warnings.iter().zip(expected) {
            let start = format!("if this test started now, it would fail: {whose}: ");
            assert!(warning.starts_with(&start), "{warning}");
            assert!(warning.contains(remedy), "{warning}");
        }
    }
}

#[test]
fn create_test_with_invalid_json_returns_400() {
    let (addr, _) = start_server();
    let (status, body) = post(&addr, "/tests", "not json");
    assert_eq!(status, 400);
    assert_eq!(body["ok"], false);
}

/// It may be a password or a key in the wrong place.
#[test]
fn an_error_about_a_submitted_test_names_the_field_and_not_its_value() {
    let (addr, _) = start_server();
    let url = "http://me:c2VjcmV0@a/";
    let source = |url: &str| serde_json::json!({"url": url, "field": "load"});
    let http = |field: &'static str, value: serde_json::Value| {
        let protocol = serde_json::json!({"type": "Http", field: value});
        (field, serde_json::json!({ "protocol": protocol }))
    };
    let of_test = |field: &'static str, value: serde_json::Value| {
        (field, serde_json::json!({ field: value }))
    };
    for (field, options) in [
        http(
            "headers",
            serde_json::json!(["Authorization: \"c2VjcmV0\""]),
        ),
        of_test("external_metrics", serde_json::json!([url])),
        http("body", serde_json::json!({"base46": "c2VjcmV0"})),
        http(
            "headers",
            serde_json::json!([["Authorization: c2VjcmV0", ""]]),
        ),
        of_test("targets", serde_json::json!(["htps://a/?key=c2VjcmV0"])),
        http("response_signal_headers", url.into()),
        of_test("external_metrics", serde_json::json!({"url": url})),
        of_test("external_metrics", source("file:/me:c2VjcmV0@a/")),
        of_test("external_metrics", source("me:c2VjcmV0@a/")),
    ] {
        let mut spec: serde_json::Value = serde_json::from_str(&valid_spec_json()).unwrap();
        spec.as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        let (status, answer) = post(&addr, "/tests", &spec.to_string());
        assert_eq!(status, 400, "{answer}");
        let error = answer["error"].as_str().unwrap();
        let named = field.trim_end_matches('s');
        assert!(error.replace(' ', "_").contains(named), "{error}");
        assert!(
            !error.contains("c2VjcmV0") && !error.contains("--"),
            "{error}"
        );
    }
}

/// Somebody knows it from the command line.
#[test]
fn whoever_wants_to_see_a_submitted_test_is_told_how() {
    let (addr, _) = start_server();
    let mut spec: serde_json::Value = serde_json::from_str(&valid_spec_json()).unwrap();
    spec["dashboard"] = true.into();
    let (status, answer) = post(&addr, "/tests", &spec.to_string());
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains("netanvil-cli watch"), "{error}");
    assert_eq!(status, 400);
}

/// Whoever upgrades gets their own test in the new format, but nothing that may be
/// secret, since errors end up in logs.
#[test]
fn a_test_in_the_format_of_an_older_release_is_refused_with_the_new_one() {
    let (addr, state) = start_server();
    let old = serde_json::json!({
        "targets": ["http://localhost:9999"], "duration": "10s", "num_cores": 3,
        "headers": [["Authorization", "c2VjcmV0"]], "error_status_threshold": 500,
        "rate": {"type": "Static", "rps": 100},
    });
    let (status, answer) = post(&addr, "/tests", &old.to_string());
    assert_eq!(status, 400);
    let error = answer["error"].as_str().unwrap();
    assert!(!error.contains("c2VjcmV0"), "{error}");
    let (reason, new) = error.split_once("current format: ").unwrap();
    assert!(reason.contains("release 0.1.36 and older"), "{error}");
    let mut new: serde_json::Value = serde_json::from_str(new).unwrap();
    assert_eq!(
        (&new["cores"], &new["protocol"]["error_threshold"]),
        (&3.into(), &500.into())
    );
    // What was left out has to be filled in, or it would be sent like this.
    let (status, answer) = post(&addr, "/tests", &new.to_string());
    assert_eq!(status, 400, "{answer}");
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains("headers has"), "{error}");
    assert!(state.queue.list().is_empty());
    new["protocol"]["headers"][0][1] = "c2VjcmV0".into();
    let (status, answer) = post(&addr, "/tests", &new.to_string());
    assert_eq!(status, 200, "{answer}");

    // However many there are, whoever does not read the answer keeps no memory with them.
    let mut long = old.clone();
    long["targets"] = vec!["http://localhost:9999/a"; 4_000].into();
    let (status, answer) = post(&addr, "/tests", &long.to_string());
    assert_eq!(status, 400);
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains("current format: "), "{error}");
    assert!(error.contains("in protocol.headers, targets by"), "{error}");
    assert!(error.len() < 10_000, "{}", error.len());
    long["targets"] = vec!["http://localhost:9999/a"; 20_000].into();
    let (status, answer) = post(&addr, "/tests", &long.to_string());
    assert_eq!(status, 400);
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains("unknown field"), "{error}");
    assert!(error.contains("migration guide"), "{error}");

    // With a mistake, it is not known what was meant.
    let mut wrong = old;
    wrong["num_core"] = 3.into();
    let (status, answer) = post(&addr, "/tests", &wrong.to_string());
    assert_eq!(status, 400);
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains("unknown field"), "{error}");
}

#[test]
fn a_test_with_gains_in_the_old_units_is_refused() {
    let (addr, state) = start_server();
    let test = |gains: serde_json::Value| {
        serde_json::json!({
            "targets": ["http://localhost:9999"], "duration": "10s", "cores": 1,
            "rate": {"type": "Adaptive", "bounds": {"min_rps": 1, "max_rps": 9},
                "constraints": [{"type": "Setpoint", "id": "s", "metric": "LatencyP99",
                    "target": 50, "gains": gains}]},
        })
    };
    let old = test(serde_json::json!({"kp": 0.1, "ki": 0.02, "kd": 0}));
    let (status, answer) = post(&addr, "/tests", &old.to_string());
    let error = answer["error"].as_str().unwrap();
    assert_eq!(status, 400);
    assert!(error.contains("other units"), "{error}");
    assert!(state.queue.list().is_empty());
    let new = test(serde_json::json!({"kp": 0.1, "ki_per_s": 0.02, "kd_s": 0}));
    let (status, answer) = post(&addr, "/tests", &new.to_string());
    assert_eq!(status, 200, "{answer}");
}

#[test]
fn create_test_with_invalid_duration_returns_400() {
    let (addr, _) = start_server();
    let (status, body) = post(
        &addr,
        "/tests",
        r#"{"targets": ["http://x"], "duration": "abc", "rate": {"type": "Static", "rps": 1}}"#,
    );
    assert_eq!(status, 400);
    assert_eq!(body["ok"], false);
}

#[test]
fn create_test_with_unusable_settings_returns_400_and_queues_nothing() {
    let (addr, _) = start_server();
    for (body, expected) in [
        (
            r#"{"targets": [], "duration": "10s", "rate": {"type": "Static", "rps": 1}}"#,
            "target",
        ),
        (
            r#"{"targets": ["ftp://x"], "duration": "10s", "rate": {"type": "Static", "rps": 1}}"#,
            "has to begin with http://",
        ),
        (
            r#"{"targets": ["http://x"], "duration": "10s", "rate": {"type": "Static", "rps": -1}}"#,
            "rps",
        ),
        (
            r#"{"targets": ["http://x"], "duration": "10s", "rate": {"type": "Static", "rps": 1e-300}}"#,
            "rps",
        ),
        (
            r#"{"targets": ["http://x"], "duration": "10s", "rate": {"type": "Step", "steps": []}}"#,
            "step",
        ),
        (
            r#"{"targets": ["http://x"], "duration": "10s", "method": "GE T",
                "rate": {"type": "Static", "rps": 1}}"#,
            "GE T",
        ),
        (
            r#"{"targets": ["http://x"], "duration": "10s", "control_interval": "999ms",
                "rate": {"type": "Static", "rps": 1}}"#,
            "control_interval",
        ),
        (
            r#"{"targets": ["http://x"], "duration": "10s", "max_errors": 0,
                "rate": {"type": "Static", "rps": 1}}"#,
            "max_errors",
        ),
    ] {
        let (status, reply) = post(&addr, "/tests", body);
        assert_eq!(status, 400, "{body}");
        let error = reply["error"].as_str().unwrap();
        assert!(error.contains(expected), "{error:?} vs {expected:?}");
    }
    let (_, list) = get(&addr, "/tests");
    assert_eq!(list["tests"].as_array().unwrap().len(), 0);
}

#[test]
fn unusable_rates_are_rejected_before_the_test_is_looked_up() {
    let (addr, _) = start_server();
    for path in ["/tests/none/rate", "/tests/none/hold"] {
        for (rps, expected) in [("-1", 400), ("1e300", 400), ("0", 404), ("500", 404)] {
            let body = format!(r#"{{"rps": {rps}}}"#);
            let (status, reply) = http_request(&addr, "PUT", path, Some(&body));
            assert_eq!(status, expected, "{path} {rps}: {reply}");
        }
    }
}

#[test]
fn list_tests_includes_created_test() {
    let (addr, _) = start_server();
    let (_, create_resp) = post(&addr, "/tests", &valid_spec_json());
    let test_id = create_resp["test"]["id"].as_str().unwrap();

    let (status, list_resp) = get(&addr, "/tests");
    assert_eq!(status, 200);
    let tests = list_resp["tests"].as_array().unwrap();
    assert!(tests.iter().any(|t| t["id"].as_str() == Some(test_id)));
}

#[test]
fn list_tests_with_status_filter() {
    let (addr, _) = start_server();
    post(&addr, "/tests", &valid_spec_json());

    let (status, resp) = get(&addr, "/tests?status=queued");
    assert_eq!(status, 200);
    let tests = resp["tests"].as_array().unwrap();
    assert!(!tests.is_empty());
    assert!(tests.iter().all(|t| t["status"] == "queued"));

    let (_, resp) = get(&addr, "/tests?status=completed");
    let tests = resp["tests"].as_array().unwrap();
    assert!(tests.is_empty());
}

#[test]
fn list_tests_with_limit() {
    let (addr, _) = start_server();
    for _ in 0..5 {
        post(&addr, "/tests", &valid_spec_json());
    }

    let (_, resp) = get(&addr, "/tests?limit=2");
    let tests = resp["tests"].as_array().unwrap();
    assert_eq!(tests.len(), 2);
}

#[test]
fn get_test_by_id() {
    let (addr, _) = start_server();
    let (_, create_resp) = post(&addr, "/tests", &valid_spec_json());
    let test_id = create_resp["test"]["id"].as_str().unwrap();

    let (status, resp) = get(&addr, &format!("/tests/{test_id}"));
    assert_eq!(status, 200);
    assert_eq!(resp["id"].as_str(), Some(test_id));
    assert_eq!(resp["status"], "queued");
}

#[test]
fn get_test_not_found() {
    let (addr, _) = start_server();
    let (status, resp) = get(&addr, "/tests/t-nonexistent");
    assert_eq!(status, 404);
    assert_eq!(resp["ok"], false);
}

#[test]
fn get_result_before_completion_returns_404() {
    let (addr, _) = start_server();
    let (_, create_resp) = post(&addr, "/tests", &valid_spec_json());
    let test_id = create_resp["test"]["id"].as_str().unwrap();

    let (status, resp) = get(&addr, &format!("/tests/{test_id}/result"));
    assert_eq!(status, 404);
    assert_eq!(resp["ok"], false);
}

/// Many agents make a result long, and many tests make a list long.
#[test]
fn a_client_gets_one_large_result_and_one_long_list_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let mut test = serde_json::json!({
        "info": {
            "id": "t-1", "status": "completed", "config_summary": "",
            "created_at": "2026-01-02T03:04:05Z", "completed_at": "2026-01-02T03:04:06Z",
        },
        "config": serde_json::from_str::<serde_json::Value>(&valid_spec_json()).unwrap(),
        "result": {
            "total_requests": 1, "total_errors": 0, "duration_secs": 1.0, "request_rate": 1.0,
            "nodes": [{
                "node_id": "n", "total_requests": 1, "total_errors": 0,
                "current_rps": 1.0, "target_rps": 1.0,
            }],
        },
    });
    // More than the sockets have room for.
    let error = "x".repeat(64 * 1024);
    let mut agent = test["result"]["nodes"][0].clone();
    agent["error"] = error[..4096].into();
    test["info"]["error"] = error.into();
    for i in 0..30 {
        let id = format!("t-{i}");
        test["info"]["id"] = id.as_str().into();
        let agents = if i == 1 { 500 } else { 1 };
        test["result"]["nodes"] = vec![agent.clone(); agents].into();
        std::fs::write(dir.path().join(format!("{id}.json")), test.to_string()).unwrap();
    }
    let (addr, _state) = serve_in(dir.path(), None);

    for path in ["/tests/t-1/result", "/tests"] {
        let ask = || {
            let client = testing::client(Kind::Operator, Kind::Server);
            let mut stream = testing::connect(&addr, &*client, Duration::from_secs(600));
            let request =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let begins = testing::ask(&mut stream, &request);
            assert!(begins.starts_with("HTTP/1.1 200 "), "{begins:.100}");
            stream
        };
        // How much of an answer comes until the end of the connection.
        fn rest(mut stream: impl Read) -> usize {
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest);
            rest.len()
        }
        let first = ask();
        // Nobody reads the first one, so this one takes its place, and it is cut off.
        let all = rest(ask());
        assert!(all > 1 << 20, "{path}: {all}");
        let received = rest(first);
        assert!(received < all / 2, "{path}: {received} of {all}");
    }
}

#[test]
fn cancel_queued_test() {
    let (addr, _) = start_server();
    let (_, create_resp) = post(&addr, "/tests", &valid_spec_json());
    let test_id = create_resp["test"]["id"].as_str().unwrap();

    let (status, resp) = delete(&addr, &format!("/tests/{test_id}"));
    assert_eq!(status, 200);
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["action"], "cancelled");

    // Verify status updated.
    let (_, info) = get(&addr, &format!("/tests/{test_id}"));
    assert_eq!(info["status"], "cancelled");
    let (status, resp) = delete(&addr, &format!("/tests/{test_id}"));
    assert_eq!(status, 409);
    assert_eq!(resp["error"], "test already cancelled");
}

#[test]
fn a_client_is_told_if_a_cancelled_test_can_run_again() {
    let dir = tempfile::tempdir().unwrap();
    let (addr, _state) = serve_in(dir.path(), None);
    let (_, body) = post(&addr, "/tests", &valid_spec_json());
    let id = body["test"]["id"].as_str().unwrap();
    // Its file can neither be replaced nor removed.
    let file = dir.path().join(format!("{id}.json"));
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let (status, body) = delete(&addr, &format!("/tests/{id}"));
    assert_eq!(status, 500, "{body}");
    assert!(body["error"].as_str().unwrap().contains("started again"));
    let (_, info) = get(&addr, &format!("/tests/{id}"));
    assert_eq!(info["status"], "cancelled");
}

#[test]
fn cancel_nonexistent_test_returns_404() {
    let (addr, _) = start_server();
    let (status, resp) = delete(&addr, "/tests/t-nonexistent");
    assert_eq!(status, 404);
    assert_eq!(resp["ok"], false);
}

#[test]
fn agents_endpoint_returns_empty_initially() {
    let (addr, _) = start_server();
    let (status, resp) = get(&addr, "/agents");
    assert_eq!(status, 200);
    let agents = resp["agents"].as_array().unwrap();
    assert!(agents.is_empty());
}

#[test]
fn put_rate_on_non_running_test_returns_409() {
    let (addr, _) = start_server();
    let (_, create_resp) = post(&addr, "/tests", &valid_spec_json());
    let test_id = create_resp["test"]["id"].as_str().unwrap();

    let (status, resp) = http_request(
        &addr,
        "PUT",
        &format!("/tests/{test_id}/rate"),
        Some(r#"{"rps": 500}"#),
    );
    let resp: serde_json::Value = json::read(&resp).unwrap_or_default();
    assert_eq!(status, 409);
    assert_eq!(resp["ok"], false);
}

#[test]
fn a_change_with_a_field_missing_is_refused_like_everything_else() {
    let (addr, _) = start_server();
    for (path, field) in [
        ("rate", "rps"),
        ("hold", "rps"),
        ("controller", "action"),
        ("signal", "name"),
    ] {
        let path = format!("/tests/x/{path}");
        let (status, answer) = http_request(&addr, "PUT", &path, Some("{}"));
        assert_eq!(status, 400, "{path}: {answer}");
        let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["ok"], false);
        let error = answer["error"].as_str().unwrap();
        assert!(
            error.contains(&format!("missing field `{field}`")),
            "{error}"
        );
    }
}

#[test]
fn an_unknown_test_is_not_found_whatever_is_wanted_of_it() {
    let (addr, _) = start_server();
    for (method, what, body) in [
        ("GET", "", None),
        ("DELETE", "", None),
        ("GET", "/result", None),
        ("GET", "/metrics", None),
        ("GET", "/controller", None),
        ("PUT", "/controller", Some(r#"{"action": "none"}"#)),
        ("PUT", "/rate", Some(r#"{"rps": 5}"#)),
        ("PUT", "/hold", Some(r#"{"rps": 5}"#)),
        ("DELETE", "/hold", None),
        ("PUT", "/signal", Some(r#"{"name": "load", "value": 1}"#)),
    ] {
        let (status, answer) = http_request(&addr, method, &format!("/tests/no{what}"), body);
        assert_eq!(status, 404, "{method} {what}: {answer}");
    }
}

#[test]
fn put_signal_on_non_running_test_returns_409() {
    let (addr, _) = start_server();
    let (_, create_resp) = post(&addr, "/tests", &valid_spec_json());
    let test_id = create_resp["test"]["id"].as_str().unwrap();

    let (status, resp) = http_request(
        &addr,
        "PUT",
        &format!("/tests/{test_id}/signal"),
        Some(r#"{"name": "load", "value": 42.0}"#),
    );
    let resp: serde_json::Value = json::read(&resp).unwrap_or_default();
    assert_eq!(status, 409);
    assert_eq!(resp["ok"], false);
}

fn wait_for_status(addr: &str, id: &str, status: &str) -> serde_json::Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    loop {
        let (_, info) = get(addr, &format!("/tests/{id}"));
        if info["status"] == status {
            return info;
        }
        assert!(std::time::Instant::now() < deadline, "{info}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Submit a test of that long, with 20 requests per second. Returns the ID.
fn submit(addr: &str, target: &str, duration: &str) -> String {
    let spec = format!(
        r#"{{"targets": ["http://{target}/"], "duration": "{duration}", "cores": 1,
            "control_interval": "1s", "rate": {{"type": "Static", "rps": 20}}}}"#
    );
    let (status, created) = post(addr, "/tests", &spec);
    assert_eq!(status, 200, "{created}");
    created["test"]["id"].as_str().unwrap().into()
}

#[test]
fn whoever_watches_a_test_gets_what_is_new() {
    let addr = start_leader_and_agent();
    let server = recording::http();
    let id = submit(&addr, &server.addr.to_string(), "3s");
    let live = |question: &str| -> Answer {
        let (status, body) =
            http_request(&addr, "GET", &format!("/tests/{id}/live{question}"), None);
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    };
    wait_for_status(&addr, &id, "running");
    let early = live("");
    assert!(!early.info.status.is_final() && early.may_change);
    wait_for_status(&addr, &id, "completed");
    let all = live("?lines_after=0&agent=none&closely=true");
    assert_eq!(
        (&all.info.id.0, all.info.status),
        (&id, TestStatus::Completed)
    );
    assert!(!all.release.is_empty());
    assert!(all.news.about.is_some() && !all.news.more);
    let end = all.news.snapshots.last().unwrap();
    assert_eq!(
        (end.phase, end.nodes[0].state),
        (Phase::Finished, State::Finished)
    );
    let count = all.news.snapshots.len();
    assert!(count >= 4, "{count}");

    let last = end.number;
    let news = live(&format!("?after={}", last - 1)).news;
    let numbers: Vec<_> = news.snapshots.iter().map(|now| now.number).collect();
    assert_eq!(numbers, [last]);
    assert_eq!(live(&format!("?after={last}")).news.snapshots, []);

    assert_eq!(get(&addr, "/tests/none/live").0, 404);
    let nonsense = format!("/tests/{id}/live?after=x");
    assert_eq!(http_request(&addr, "GET", &nonsense, None).0, 400);
}

/// A schedule can be much larger than everything else about a test together.
#[test]
fn whoever_watches_a_long_schedule_gets_what_is_near() {
    let addr = start_leader_and_agent();
    let server = recording::http();
    let steps = (0..20_000).map(|n| format!(r#"["{}ms", {}]"#, 10 * n, 20 + n % 2));
    let spec = format!(
        r#"{{"targets": ["http://{}/"], "duration": "3s", "cores": 1,
            "control_interval": "1s", "rate": {{"type": "Step", "steps": [{}]}}}}"#,
        server.addr,
        steps.collect::<Vec<_>>().join(",")
    );
    let (status, created) = post(&addr, "/tests", &spec);
    assert_eq!(status, 200, "{created}");
    let id = created["test"]["id"].as_str().unwrap();
    wait_for_status(&addr, id, "completed");
    let (_, body) = http_request(&addr, "GET", &format!("/tests/{id}/live"), None);
    let answer: Answer = serde_json::from_str(&body).unwrap();
    let plans = answer.news.snapshots.iter().filter_map(|now| {
        let control = now.control.as_ref()?;
        Some((now.at, control.plan.as_ref()?))
    });
    let mut last = 0;
    for (at, plan) in plans {
        assert_eq!(
            (plan.count, plan.near.len(), plan.most),
            (20_000, 100, 21.0)
        );
        let begins = plan.near[plan.current - plan.first].0.unwrap();
        assert!(
            (begins - plan.current as f64 / 100.0).abs() < 1e-6,
            "{plan:?}"
        );
        // The clock goes on for as long as this machine needs to end the test.
        assert!(begins < at + 1.0, "{begins} at {at}");
        last = last.max(plan.current);
    }
    assert!(last >= 150, "{last}");
}

/// Without `now`, nobody knows whether they are the first to ask for it.
#[test]
fn whoever_stops_a_test_can_say_how() {
    let (addr, state) = start_server();
    let path = "/tests/none?now=true";
    assert_eq!(delete(&addr, path).0, 404);
    let id = submit(&addr, "127.0.0.1:1", "3s");
    let info = || {
        state
            .queue
            .get_info(&netanvil_distributed::TestId(id.clone()))
    };
    assert_eq!(info().unwrap().status, TestStatus::Queued);
    let nonsense = format!("/tests/{id}?now=soon");
    assert_eq!(http_request(&addr, "DELETE", &nonsense, None).0, 400);
    assert_eq!(info().unwrap().status, TestStatus::Queued);

    // One that answers late.
    let addr = start_leader_and_agent();
    let server = recording::http_after(Duration::from_secs(100));
    let id = submit(&addr, &server.addr.to_string(), "300s");
    wait_for_status(&addr, &id, "running");
    let started = std::time::Instant::now();
    while server.requests().is_empty() {
        assert!(started.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(20));
    }
    let gently = format!("/tests/{id}?now=false");
    assert_eq!(delete(&addr, &gently).1["action"], "stopping");
    for _ in 0..2 {
        let (_, answer) = delete(&addr, &gently);
        assert_eq!(answer["action"], "waiting");
        assert!(answer["message"].as_str().unwrap().contains("?now=true"));
    }
    let (_, info) = get(&addr, &format!("/tests/{id}"));
    assert_eq!(info["status"], "running");
    let at_once = std::time::Instant::now();
    assert_eq!(
        delete(&addr, &format!("/tests/{id}?now=true")).1["action"],
        "stopping"
    );
    wait_for_status(&addr, &id, "cancelled");
    assert!(at_once.elapsed() < Duration::from_secs(15));
}

#[test]
fn a_running_test_can_be_controlled_and_cancelled_twice() {
    let addr = start_leader_and_agent();
    let server = recording::http();
    let spec = format!(
        r#"{{"targets": ["http://{}/"], "duration": "300s", "cores": 1,
            "rate": {{"type": "Static", "rps": 20}}}}"#,
        server.addr
    );
    let (_, created) = post(&addr, "/tests", &spec);
    let id = created["test"]["id"].as_str().unwrap().to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    while server.requests().is_empty() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }

    let asked = std::time::Instant::now();
    let (status, controller) = get(&addr, &format!("/tests/{id}/controller"));
    assert_eq!(status, 200, "{controller}");
    assert_eq!(controller["controller_type"], "static");
    let update = r#"{"action": "no_such_action"}"#;
    let path = format!("/tests/{id}/controller");
    let (status, _) = http_request(&addr, "PUT", &path, Some(update));
    assert_eq!(status, 400);
    let path = format!("/tests/{id}/hold");
    let (status, _) = http_request(&addr, "PUT", &path, Some(r#"{"rps": 30}"#));
    assert_eq!(status, 200);
    let (_, controller) = get(&addr, &format!("/tests/{id}/controller"));
    assert_eq!(controller["held_rps"], 30.0);
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "{:?}",
        asked.elapsed()
    );

    let (_, agents) = get(&addr, "/agents");
    assert_eq!(agents["agents"][0]["state"], "Running");
    for known in ["last_seen", "certificate_until"] {
        assert!(agents["agents"][0][known].is_string(), "{agents}");
    }

    let path = format!("/tests/{id}");
    for attempt in 0..3 {
        let (status, reply) = delete(&addr, &path);
        if attempt > 0 && status == 409 {
            // It has ended in the meantime.
            break;
        }
        assert_eq!((status, &reply["action"]), (200, &"stopping".into()));
    }
    assert_eq!(get(&addr, "/health").0, 200);
    wait_for_status(&addr, &id, "cancelled");
    let (status, result) = get(&addr, &format!("/tests/{id}/result"));
    assert_eq!(status, 200);
    assert!(result["result"]["total_requests"].as_u64().unwrap() > 0);
    assert_eq!(get(&addr, "/agents").1["agents"][0]["state"], "Idle");
    assert_eq!(delete(&addr, &path).0, 409);
}

/// Without waiting for the end of a control interval.
#[test]
fn a_running_test_changes_its_rate_at_once() {
    let addr = start_leader_and_agent();
    let server = recording::http();
    let spec = format!(
        r#"{{"targets": ["http://{}/"], "duration": "300s", "cores": 1,
            "control_interval": "60s", "rate": {{"type": "Static", "rps": 2}}}}"#,
        server.addr
    );
    let (_, created) = post(&addr, "/tests", &spec);
    let id = created["test"]["id"].as_str().unwrap().to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    let wait_for = |what: &str, done: &dyn Fn() -> bool| {
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_for("no request", &|| !server.requests().is_empty());
    for (method, path, body, is_fast) in [
        ("PUT", "hold", r#"{"rps": 200}"#, true),
        ("DELETE", "hold", "", false),
        (
            "PUT",
            "controller",
            r#"{"action": "set_rate", "rps": 200}"#,
            true,
        ),
    ] {
        let path = format!("/tests/{id}/{path}");
        let body = Some(body).filter(|body| !body.is_empty());
        let (status, reply) = http_request(&addr, method, &path, body);
        assert_eq!(status, 200, "{method} {path}: {reply}");
        wait_for(&format!("{method} {path} did nothing"), &|| {
            let before = server.requests().len();
            std::thread::sleep(Duration::from_millis(500));
            (server.requests().len() - before > 20) == is_fast
        });
    }
    let path = format!("/tests/{id}");
    assert_eq!(delete(&addr, &path).0, 200);
    wait_for_status(&addr, &id, "cancelled");
}

/// As for a test on one node. The load ends by itself, or because the test is
/// cancelled, and then the agent waits for the last requests.
#[test]
fn a_test_that_is_ending_takes_no_more_commands() {
    let addr = start_leader_and_agent();
    // What is said to those who cancel it after the end of the load, and what comes of it.
    for (duration, is_cancelled, actions, expected) in [
        ("1s", false, &[][..], "completed"),
        ("1s", false, &["waiting"], "completed"),
        ("1s", false, &["waiting", "stopping"], "cancelled"),
        ("300s", true, &[], "cancelled"),
        ("300s", true, &["stopping"], "cancelled"),
    ] {
        // It waits for as long as somebody asks here, on a slow machine too.
        let (server, held_back) = recording::http_held_back();
        let spec = format!(
            r#"{{"targets": ["http://{}/"], "duration": "{duration}", "cores": 1,
                "timeout": "100s", "drain_timeout": "100s",
                "rate": {{"type": "Static", "rps": 20}}}}"#,
            server.addr
        );
        let (_, created) = post(&addr, "/tests", &spec);
        let id = created["test"]["id"].as_str().unwrap().to_string();
        let deadline = std::time::Instant::now() + Duration::from_secs(40);
        while server.requests().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        let hold = format!("/tests/{id}/hold");
        let put_hold = || http_request(&addr, "PUT", &hold, Some(r#"{"rps": 20}"#));
        let cancel = || delete(&addr, &format!("/tests/{id}"));
        if is_cancelled {
            assert_eq!(put_hold().0, 200);
            let (status, reply) = cancel();
            assert_eq!((status, &reply["action"]), (200, &"stopping".into()));
        } else {
            while put_hold().0 == 200 {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        for (method, path, body) in [
            ("PUT", "rate", r#"{"rps": 5}"#),
            ("PUT", "hold", r#"{"rps": 5}"#),
            ("DELETE", "hold", ""),
            ("PUT", "signal", r#"{"name": "load", "value": 1}"#),
            ("GET", "controller", ""),
            ("PUT", "controller", r#"{"action": "a"}"#),
        ] {
            let body = Some(body).filter(|body| !body.is_empty());
            let path = format!("/tests/{id}/{path}");
            let (status, reply) = http_request(&addr, method, &path, body);
            assert_eq!(status, 409, "{method} {path}: {reply}");
            assert!(reply.contains("ending"), "{method} {path}: {reply}");
        }
        let (_, test) = get(&addr, &format!("/tests/{id}"));
        assert_eq!(test["status"], "running", "it has to wait for its requests");
        for action in actions {
            let (status, reply) = cancel();
            assert_eq!((status, &reply["action"]), (200, &(*action).into()));
        }
        // The second time ends the wait for the answers.
        let nobody_waits = usize::from(is_cancelled) + actions.len() == 2;
        if !nobody_waits {
            drop(held_back);
        }
        wait_for_status(&addr, &id, expected);
        let (_, result) = get(&addr, &format!("/tests/{id}/result"));
        let count = |name: &str| result["result"][name].as_u64().unwrap();
        let (finished, abandoned) = (count("total_requests"), count("abandoned_requests"));
        let seen = server.requests().len() as u64;
        let answered = if nobody_waits { 0 } else { seen };
        assert_eq!(finished, answered, "{result}");
        // One that is due while the test is cancelled can be abandoned without being sent.
        assert!(finished + abandoned >= seen, "{result}");
        let (status, reply) = cancel();
        let error = format!("test already {expected}");
        assert_eq!((status, &reply["error"]), (409, &error.into()));
    }
}

/// As a list of numbers, this plugin would need more than 8 MB.
#[test]
fn a_test_with_a_large_plugin_is_accepted() {
    let (addr, state) = start_server();
    let mut source = b"function generate(ctx) return { url = 'http://x/' } end\n-- ".to_vec();
    source.resize(3 * 1024 * 1024, b'x');
    let plugin = netanvil_types::PluginConfig {
        plugin_type: netanvil_types::PluginType::Lua,
        source,
        limits: Default::default(),
    };
    let mut spec: serde_json::Value = serde_json::from_str(&valid_spec_json()).unwrap();
    spec["plugin"] = serde_json::to_value(plugin).unwrap();
    let (status, reply) = post(&addr, "/tests", &spec.to_string());
    assert_eq!(status, 200, "{reply}");
    assert_eq!(state.queue.list().len(), 1);
    let id = reply["test"]["id"].as_str().unwrap();
    let (status, shown) = get(&addr, &format!("/tests/{id}"));
    assert_eq!(status, 200);
    assert!(shown["config"]["plugin"] == spec["plugin"]);
}

/// Otherwise the agents would end the test, as they would hear nothing from their leader.
#[test]
fn a_test_goes_on_while_the_api_does_not_answer() {
    let access = testing::access(Kind::Agent);
    let agent = AgentServer::new("127.0.0.1:0", 1, None, access).unwrap();
    let workers = vec![agent.local_addr().unwrap().to_string()];
    std::thread::spawn(move || agent.run());
    let dir = tempfile::tempdir().unwrap();
    let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
    let tls = testing::client(Kind::Leader, Kind::Agent);
    let leader_metrics = LeaderMetricsState::new(tls.clone());
    let config = QueueConfig {
        workers,
        tls,
        external_metrics: None,
        leader_metrics: leader_metrics.clone(),
    };
    let _ended = queue.run_on_own_thread(config).unwrap();

    let access = testing::access(Kind::Server);
    let service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
    let addr = service.local_addr().unwrap().to_string();
    let state = LeaderApiState {
        queue: queue.clone(),
        leader_metrics,
    };
    let (go_on, held_up) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        runtime.unwrap().block_on(async {
            // Like a request that takes very long.
            tokio::spawn(async move { held_up.recv() });
            leader_api::serve(service, state.into()).await
        })
    });

    let server = recording::http();
    let test = serde_json::json!({
        "targets": [format!("http://{}/", server.addr)],
        "duration": "1s", "cores": 1,
        "rate": { "type": "Static", "rps": 20.0 },
    });
    let test = serde_json::from_value(test).unwrap();
    let operator = testing::machine().caller(Port::LeaderServer, Kind::Operator, "olga");
    let id = queue.enqueue(test, &operator).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let status = || queue.get_info(&id).unwrap().status;
    while !status().is_final() {
        assert!(std::time::Instant::now() < deadline, "{}", status());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(status(), TestStatus::Completed);
    // Until now, nobody got an answer.
    go_on.send(()).unwrap();
    assert_eq!(get(&addr, &format!("/tests/{id}")).0, 200);
}

/// The leader keeps what it cannot write to the disk.
#[test]
fn a_result_that_cannot_be_stored_is_still_available() {
    for full in [true, false] {
        let (addr, dir) = start_leader_with_results();
        let server = recording::http();
        let spec = serde_json::json!({
            "targets": [format!("http://{}/", server.addr)],
            "duration": "1s", "cores": 1,
            "rate": { "type": "Static", "rps": 20.0 },
        });
        let (status, body) = post(&addr, "/tests", &spec.to_string());
        assert_eq!(status, 200, "{body}");
        let id = body["test"]["id"].as_str().unwrap();
        wait_for_status(&addr, id, "running");
        let (status, body) = get(&addr, &format!("/tests/{id}/result"));
        assert_eq!(
            (status, &body["error"]),
            (404, &"test not yet complete".into())
        );
        if full {
            // Nothing can be written, but the old file is there.
            std::fs::create_dir(dir.join(format!("{id}.tmp"))).unwrap();
        } else {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        wait_for_status(&addr, id, "completed");
        let (status, body) = get(&addr, &format!("/tests/{id}/result"));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "completed");
        assert!(body["not_stored"].is_string(), "{body}");
        assert_eq!(
            body["result"]["total_requests"],
            server.requests().len() as u64
        );
    }
}

/// Of an older version, which had no limits and another format of tests: what is over stays as it was, and a waiting
/// test says what is wrong with it and does not keep the next one from running.
#[test]
fn a_leader_with_new_limits_continues_in_an_old_directory() {
    let dir = tempfile::tempdir().unwrap();
    let store = |id: &str, test: &Value| {
        std::fs::write(dir.path().join(format!("{id}.json")), test.to_string()).unwrap();
    };
    let long = "x".repeat(300);
    let mut first: Value =
        serde_json::from_str(include_str!("../src/result_store/format1.json")).unwrap();
    // With all options, as each leader stores it.
    let mut config = first["config"].take();
    config["criteria"] = vec!["error-rate < 1"; 1500].into();
    config["tracked_response_headers"] = vec![long.as_str(); 1500].into();
    config["response_signal_headers"] =
        vec![json!({"header": "x", "signal_name": long}); 1500].into();

    first["config"] = config.clone();
    let criterion = first["result"]["verdict"]["criteria"][0].clone();
    first["result"]["verdict"]["criteria"] = vec![criterion; 1500].into();
    let values: serde_json::Map<_, _> = (0..100)
        .map(|i| (format!("{i:03}{}", "y".repeat(253)), json!(1)))
        .collect();
    let header = json!({"values": values, "other": 0});
    let headers = (0..40).map(|i| (format!("{i}{long}"), header.clone()));
    first["result"]["response_header_values"] = Value::Object(headers.collect());
    store("t-7", &first);
    // The same in the format of today.
    let mut results = ResultStore::open(dir.path(), 9).unwrap();
    let mut entry = results.load_entry(&TestId("t-7".into())).unwrap();
    entry.info.id = TestId("t-8".into());
    results.save(&entry).unwrap();

    let server = recording::http();
    let allowed = json!({
        "targets": [format!("http://{}/", server.addr)],
        "duration": "1s", "cores": 1, "rate": {"type": "Static", "rps": 20.0},
    });
    for (id, created_at, config) in [
        ("t-1", "2026-02-01", &config),
        ("t-2", "2026-02-02", &allowed),
    ] {
        let created_at = format!("{created_at}T00:00:00Z");
        let info = json!({
            "id": id, "status": "queued", "created_at": created_at, "config_summary": "",
        });
        store(id, &json!({"info": info, "config": config, "result": null}));
    }

    let (addr, _state) = serve_in(dir.path(), Some(start_agent(testing::access(Kind::Agent))));
    wait_for_status(&addr, "t-2", "completed");
    let refused = wait_for_status(&addr, "t-1", "failed");
    let error = refused["error"].as_str().unwrap();
    assert!(error.contains("no more than 1000 are supported"), "{error}");
    let (_, list) = get(&addr, "/tests");
    assert_eq!(list["tests"].as_array().unwrap().len(), 4);
    for id in ["t-7", "t-8"] {
        let (status, test) = get(&addr, &format!("/tests/{id}"));
        assert_eq!(status, 200, "{id}");
        assert_eq!(test["config"]["criteria"], config["criteria"], "{id}");
        let signals = test["config"]["protocol"]["response_signal_headers"].as_array();
        assert_eq!(signals.unwrap().len(), 1500, "{id}");
        let (status, answer) = get(&addr, &format!("/tests/{id}/result"));
        assert_eq!(status, 200, "{id}");
        for part in ["/response_header_values", "/verdict/criteria"] {
            let (old, now) = (
                first["result"].pointer(part),
                answer["result"].pointer(part),
            );
            assert!(old.is_some() && old == now, "{id}: {part}");
        }
    }
}
