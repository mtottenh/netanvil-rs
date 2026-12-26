//! What an agent answers to those who start and control a test by hand.

use std::sync::Arc;
use std::time::Duration;

use netanvil_agent::testing::{Script, Stage, Told};
use netanvil_agent::AgentServer;
use netanvil_certs::testing;
use netanvil_serve::{ClientTls, Kind};
use netanvil_test_servers::json;
use netanvil_types::{HttpProtocolConfig, ProtocolConfig, RateConfig, RequestBody, TestConfig};
use serde_json::{json, Value};

use crate::agent::PausedAgent;

fn new_server() -> AgentServer {
    AgentServer::new("127.0.0.1:0", 1, None, testing::access(Kind::Agent)).unwrap()
}

struct Agent {
    agent: PausedAgent,
    client: Arc<dyn ClientTls>,
}

impl Agent {
    fn start() -> Self {
        Self::serve(new_server(), Script::default())
    }

    fn serve(server: AgentServer, script: Script) -> Self {
        Self {
            agent: PausedAgent::start(server, script),
            client: testing::client(Kind::Leader, Kind::Agent),
        }
    }

    fn get(&self, path: &str) -> Value {
        self.agent.get(&*self.client, path).1
    }

    /// The status and the error message, if any, of an answer that the agent
    /// gives at once.
    fn send(&self, method: &str, path: &str, body: &impl serde::Serialize) -> (u16, String) {
        let (status, body) = self.agent.send(&*self.client, method, path, body);
        (status, body["error"].as_str().unwrap_or("").into())
    }

    fn start_test(&self, config: &TestConfig) -> (u16, String) {
        self.send("POST", "/test/start", config)
    }

    fn stop(&self) {
        assert_eq!(self.send("POST", "/stop", &json!({})).0, 200);
    }

    fn is_idle(&self) -> bool {
        self.get("/info")["state"]
            .as_str()
            .unwrap()
            .eq_ignore_ascii_case("idle")
    }

    /// What the latest test was told, in its order.
    fn told(&self) -> Vec<Told> {
        self.agent.runner.latest().told
    }
}

fn config(scheme: &str, protocol: ProtocolConfig) -> TestConfig {
    TestConfig {
        targets: vec![format!("{scheme}://127.0.0.1:9")],
        duration: Duration::from_secs(1),
        rate: RateConfig::Static { rps: 10.0 },
        cores: 1,
        control_interval: Duration::from_secs(1),
        protocol,
        ..Default::default()
    }
}

fn udp() -> ProtocolConfig {
    ProtocolConfig::Udp(Default::default())
}

#[test]
fn a_test_in_the_format_of_an_older_release_is_refused_with_the_new_one() {
    let agent = Agent::start();
    let old = json!({
        "targets": ["http://127.0.0.1:9/"], "num_cores": 1,
        "duration": {"secs": 1, "nanos": 0}, "rate": {"Static": {"rps": 20.0}},
    });
    let (status, error) = agent.send("POST", "/test/start", &old);
    assert_eq!(status, 400, "{error}");
    let (_, new) = error.split_once("current format: ").expect(&error);
    let new: Value = serde_json::from_str(new).unwrap();
    assert_eq!(agent.send("POST", "/test/start", &new), (200, "".into()));
    // What the agent passes on is what the old one meant.
    let passed_on = agent.agent.runner.latest().config;
    assert_eq!(passed_on.targets, ["http://127.0.0.1:9/"]);
    assert_eq!(passed_on.cores, 1);
    agent.agent.sleep(Duration::from_millis(999));
    assert!(!agent.is_idle());
    agent.agent.sleep(Duration::from_millis(1));
    assert!(agent.is_idle());
    assert_eq!(agent.get("/test/result")["total_requests"], 20);
}

#[test]
fn a_test_that_takes_too_long_to_start_is_abandoned() {
    let mut server = new_server();
    server.set_start_timeout(Duration::from_secs(15));
    let slow_to_load = Script {
        prepares_for: Some(Duration::from_secs(25)),
        ..Default::default()
    };
    let agent = Agent::serve(server, slow_to_load);

    let test = serde_json::to_vec(&config("http", ProtocolConfig::default())).unwrap();
    let content = Some(("application/json", test));
    let leader = &*agent.client;
    let (status, error, took) = agent.agent.request(leader, "POST", "/test/start", content);
    assert_eq!((status, took), (500, Duration::from_secs(15)));
    let error = json::read(&error).unwrap();
    assert!(error["error"].as_str().unwrap().contains("timed out"));
    // The test is still being prepared, but the node is free.
    assert!(agent.is_idle());
    let result = agent.get("/test/result");
    assert!(result["error"].as_str().unwrap().contains("timed out"));

    // Neither the end of the preparation nor the next test revives it.
    agent
        .agent
        .runner
        .script(|script| *script = Script::default());
    assert_eq!(
        agent
            .start_test(&config("http", ProtocolConfig::default()))
            .0,
        200
    );
    agent.agent.sleep(Duration::from_secs(1));
    assert!(agent.is_idle());
    assert_eq!(agent.get("/test/result")["total_requests"], 10);
    agent.agent.sleep(Duration::from_secs(11));
    assert_eq!(agent.agent.elapsed(), Duration::from_secs(27));
    let tests = agent.agent.runner.tests();
    let tests = tests.iter().map(|test| (test.stage, test.sent));
    assert_eq!(
        tests.collect::<Vec<_>>(),
        [(Stage::Preparing, 0), (Stage::Ended, 10)]
    );
}

#[test]
fn unusable_headers_are_refused() {
    let agent = Agent::start();
    let headers = |name: &str| json!({ "headers": [[name, "1"]] });
    let long = Duration::from_secs(300);
    let http_test = TestConfig {
        duration: long,
        ..config("http", ProtocolConfig::default())
    };
    let udp_test = TestConfig {
        duration: long,
        ..config("udp", udp())
    };
    for (test, name, expected) in [
        (http_test, "bad name", "invalid header name (header 1)"),
        (udp_test, "x-fine", "only supported for HTTP"),
    ] {
        assert_eq!(agent.start_test(&test).0, 200);
        let (status, error) = agent.send("PUT", "/headers", &headers(name));
        assert_eq!(status, 400, "{error}");
        assert!(error.contains(expected), "{error}");
        agent.stop();
        assert!(agent.is_idle());
        assert_eq!(agent.told(), [Told::Stop]);
    }
}

/// What a header is checked against is that of the test that runs.
#[test]
fn a_content_length_is_checked_against_the_body_of_the_running_test() {
    let agent = Agent::start();
    let test = TestConfig {
        duration: Duration::from_secs(300),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            method: "POST".into(),
            body: Some(RequestBody(b"abc".to_vec())),
            ..Default::default()
        }),
        ..config("http", ProtocolConfig::default())
    };
    assert_eq!(agent.start_test(&test).0, 200);
    for (length, expected) in [("5", 400), ("3", 200)] {
        let headers = json!({ "headers": [["content-length", length]] });
        let (status, error) = agent.send("PUT", "/headers", &headers);
        assert_eq!(status, expected, "{length}: {error}");
    }
    agent.stop();
    assert!(agent.is_idle());
    let accepted = Told::Headers(vec![("content-length".into(), "3".into())]);
    assert_eq!(agent.told(), [accepted, Told::Stop]);
}

#[test]
fn control_requests_reach_the_running_test() {
    let agent = Agent::start();
    let long = TestConfig {
        duration: Duration::from_secs(300),
        ..config("udp", udp())
    };
    assert_eq!(agent.start_test(&long).0, 200);
    assert_eq!(agent.start_test(&long).0, 409);

    let targets = |t: &str| json!({ "targets": [t] });
    assert_eq!(agent.send("PUT", "/targets", &targets("nonsense")).0, 400);
    let other = "udp://127.0.0.1:10";
    assert_eq!(
        agent.send("PUT", "/targets", &targets(other)),
        (200, "".into())
    );

    for path in ["/rate", "/hold"] {
        for (rps, expected) in [(-1.0, 400), (1e300, 400), (0.0, 200), (20.0, 200)] {
            let (status, error) = agent.send("PUT", path, &json!({ "rps": rps }));
            assert_eq!(status, expected, "{path} {rps}: {error}");
        }
    }
    agent.stop();
    assert!(agent.is_idle());
    // What was refused has not reached it.
    let rates = [0.0, 20.0, 0.0, 20.0].map(Told::Rate);
    let mut told = vec![Told::Targets(vec![other.into()])];
    told.extend(rates);
    told.push(Told::Stop);
    assert_eq!(agent.told(), told);
    assert_eq!(agent.agent.runner.tests().len(), 1);
}

/// It may be a password or a key in the wrong place.
#[test]
fn an_error_about_a_test_names_the_field_and_not_its_value() {
    let agent = Agent::start();
    let url = "http://me:c2VjcmV0@a/";
    let source = |url| serde_json::json!({"url": url, "field": "load"});
    for (field, value) in [
        ("external_metrics", url.into()),
        ("external_metrics", source(url)),
        ("external_metrics", source("http://me:c2VjcmV0@a:x/")),
        ("headers", serde_json::json!(["Authorization: c2VjcmV0"])),
        ("headers", serde_json::json!([["X-Api-Key", 8675309]])),
        (
            "header",
            serde_json::json!([["Authorization: c2VjcmV0", ""]]),
        ),
    ] {
        let mut test = serde_json::to_value(TestConfig::default()).unwrap();
        test["targets"] = serde_json::json!(["http://127.0.0.1:1/"]);
        test[if field == "header" { "headers" } else { field }] = value;
        let (status, error) = agent.send("POST", "/test/start", &test);
        assert_eq!(status, 400, "{error}");
        assert!(error.replace(' ', "_").contains(field), "{error}");
        assert!(
            !error.contains("c2VjcmV0") && !error.contains("8675309"),
            "{error}"
        );
        assert!(!error.contains("--"), "{error}");
    }
    assert!(agent.agent.runner.tests().is_empty());
}
