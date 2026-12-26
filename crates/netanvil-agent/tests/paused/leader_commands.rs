//! The agent's side of the protocol between a leader and its agents.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use netanvil_agent::testing::{Failure, Script, Seen, Stage, Told};
use netanvil_agent::AgentServer;
use netanvil_certs::testing;
use netanvil_proto::cluster::*;
use netanvil_serve::{ClientTls, Kind};
use netanvil_types::{Placement, RateConfig, TestConfig};
use serde::Serialize;
use serde_json::{json, Value};

use crate::agent::PausedAgent;

struct Agent {
    agent: PausedAgent,
    leader: Arc<dyn ClientTls>,
    monitoring: Arc<dyn ClientTls>,
    /// `at_ms` of the latest report, which every request confirms.
    heard: Cell<u64>,
}

/// An agent whose target answers each request after a millisecond.
fn start_agent() -> Agent {
    start_agent_with(Script::default())
}

fn start_agent_with(script: Script) -> Agent {
    let access = testing::access(Kind::Agent);
    let server = AgentServer::new("127.0.0.1:0", 1, None, access).unwrap();
    Agent {
        agent: PausedAgent::start(server, script),
        leader: testing::client(Kind::Leader, Kind::Agent),
        monitoring: testing::client(Kind::Metrics, Kind::Agent),
        heard: Cell::new(0),
    }
}

/// An agent whose target answers each request after this time, or never.
fn start_agent_answered(after: Option<Duration>) -> Agent {
    start_agent_with(Script {
        answers_after: after,
        ..Default::default()
    })
}

fn test_ref(id: &str) -> TestRef {
    TestRef {
        test_id: id.into(),
        leader_id: "leader".into(),
    }
}

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

impl Agent {
    /// The answer to a request, which the agent has to give at once.
    fn send(&self, method: &str, path: &str, body: &impl Serialize) -> (u16, Value) {
        self.agent.send(&*self.leader, method, path, body)
    }

    /// `None` if the command was carried out, or the code of the refusal.
    fn command(&self, command: &str, body: &impl Serialize) -> Option<RefusalCode> {
        let (status, body) = self.send("POST", &format!("/cluster/{command}"), body);
        if status == 200 {
            return None;
        }
        let refusal: Refusal = serde_json::from_value(body).unwrap();
        assert!(!refusal.error.is_empty());
        Some(refusal.code)
    }

    fn prepare(&self, id: &str, lease: Duration, config: &TestConfig) -> Option<RefusalCode> {
        let request = PrepareRequest {
            protocol_version: PROTOCOL_VERSION,
            release: RELEASE.into(),
            test: test_ref(id),
            lease_ms: lease.as_millis() as u64,
            config: config.clone(),
            planned_load: config.planned_load(),
        };
        self.heard.set(0);
        self.command("prepare", &request)
    }

    fn rate(&self, command: &str, id: &str, seq: u64, rps: f64) -> Option<RefusalCode> {
        self.limited_rate(command, id, seq, rps, None)
    }

    fn limited_rate(
        &self,
        command: &str,
        id: &str,
        seq: u64,
        rps: f64,
        max_requests: Option<u64>,
    ) -> Option<RefusalCode> {
        let rate = RateRequest {
            test: test_ref(id),
            seq,
            rps,
            max_requests,
            heard_ms: self.heard.get(),
        };
        match command {
            "start" => {
                let placement = Placement::alone(1);
                self.command("start", &StartRequest { rate, placement })
            }
            _ => self.command(command, &rate),
        }
    }

    fn about(&self, command: &str, id: &str) -> Option<RefusalCode> {
        self.command(command, &self.request(test_ref(id)))
    }

    /// The commands that are not about the rate only differ in that some ignore
    /// `heard_ms`.
    fn request(&self, test: TestRef) -> ReportRequest {
        let heard_ms = self.heard.get();
        ReportRequest {
            test,
            heard_ms,
            details: None,
        }
    }

    fn report(&self, id: &str) -> TestReport {
        let request = self.request(test_ref(id));
        let (status, body) = self.send("POST", "/cluster/report", &request);
        assert_eq!(status, 200, "{body}");
        let report: TestReport = serde_json::from_value(body).unwrap();
        self.heard.set(report.at_ms);
        report
    }

    fn phase(&self, id: &str) -> TestPhase {
        self.report(id).phase
    }

    /// The outcome of a test that has finished by now.
    fn result(&self, id: &str) -> TestOutcome {
        assert_eq!(self.phase(id), TestPhase::Finished);
        let request = TestRequest { test: test_ref(id) };
        let (status, body) = self.send("POST", "/cluster/result", &request);
        assert_eq!(status, 200, "{body}");
        serde_json::from_value(body).unwrap()
    }

    /// Every counter that Prometheus sees, histograms included.
    fn counters(&self) -> BTreeMap<String, f64> {
        let path = "/metrics/prometheus";
        let (status, text, took) = self.agent.request(&*self.monitoring, "GET", path, None);
        assert_eq!((status, took), (200, Duration::ZERO));
        let text = String::from_utf8(text).unwrap();
        let samples = text.lines().filter(|line| !line.starts_with('#'));
        samples
            .map(|line| line.rsplit_once(' ').unwrap())
            .filter(|(name, _)| name.contains("_total") || name.contains("latency_seconds_"))
            .map(|(name, value)| (name.to_owned(), value.parse().unwrap()))
            .collect()
    }

    fn info(&self) -> NodeDescription {
        let (status, info) = self.agent.get(&*self.leader, "/info");
        assert_eq!(status, 200, "{info}");
        serde_json::from_value(info).unwrap()
    }

    fn is_idle(&self) -> bool {
        self.agent.get(&*self.leader, "/info").1["state"] == "Idle"
    }

    /// What the state of the agent's own API is.
    fn state(&self) -> String {
        let state = self.send("GET", "/status", &json!({})).1["state"].clone();
        state.as_str().unwrap().to_string()
    }

    /// Stop the test as somebody at the agent does.
    fn stop_by_hand(&self) {
        assert_eq!(self.send("POST", "/stop", &json!({})).0, 200);
    }

    fn sleep(&self, time: Duration) {
        self.agent.sleep(time);
    }

    /// What became of the latest test that the agent has passed to its runner.
    fn test(&self) -> Seen {
        self.agent.runner.latest()
    }

    /// How many requests the target of that test would have received.
    fn sent(&self) -> u64 {
        self.test().sent
    }
}

const LONG: Duration = Duration::from_secs(60);

fn config(seconds: u64) -> TestConfig {
    TestConfig {
        targets: vec!["http://127.0.0.1:9/".into()],
        duration: Duration::from_secs(seconds),
        rate: RateConfig::Static { rps: 1.0 },
        cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

/// At 200 requests per second, one is due every 5 ms from the start on.
#[test]
fn no_more_requests_are_sent_than_the_leader_allows() {
    let agent = start_agent();
    assert_eq!(agent.prepare("t", LONG, &config(4)), None);
    assert_eq!(agent.phase("t"), TestPhase::Ready);
    let command = |name, seq, n| agent.limited_rate(name, "t", seq, 200.0, Some(n));
    assert_eq!(command("start", 1, 20), None);
    agent.sleep(ms(1000));
    assert_eq!(agent.sent(), 20);
    assert_eq!(command("rate", 2, 35), None);
    agent.sleep(ms(3000));
    let result = agent.result("t").result.unwrap();
    assert_eq!(result.tally.counts.requests, 35);
    assert_eq!(agent.sent(), 35);
}

#[test]
fn a_test_goes_through_its_phases() {
    let agent = start_agent();
    assert_eq!(agent.prepare("t", LONG, &config(3)), None);
    let ready = agent.report("t");
    assert_eq!((ready.phase, ready.workers), (TestPhase::Ready, 1));
    assert!(ready.window.is_none());
    assert!(!agent.is_idle());
    assert_eq!(agent.about("result", "t"), Some(RefusalCode::WrongPhase));
    assert_eq!(
        agent.rate("rate", "t", 1, 5.0),
        Some(RefusalCode::WrongPhase)
    );
    agent.sleep(ms(1200));
    let waiting = agent.test();
    assert_eq!((waiting.stage, waiting.sent), (Stage::Ready, 0));

    assert_eq!(agent.rate("start", "t", 1, 50.0), None);
    assert_eq!(agent.phase("t"), TestPhase::Running);
    assert_eq!(
        agent.rate("start", "t", 2, 50.0),
        Some(RefusalCode::WrongPhase)
    );
    agent.sleep(ms(1500));
    let window = agent.report("t").window.unwrap();
    assert_eq!((window.seq, window.elapsed_secs), (1, 1.0));
    assert_eq!(window.target_rps, 50.0);
    assert_eq!(window.totals.requests, 50);
    assert_eq!(window.histograms.response_time.len(), 50);

    agent.sleep(ms(1499));
    assert_eq!(agent.phase("t"), TestPhase::Running);
    agent.sleep(ms(1));
    let outcome = agent.result("t");
    assert_eq!(outcome.error, None);
    let result = outcome.result.unwrap();
    // Exact, although the last window was reported before the end.
    assert_eq!((result.tally.counts.requests, agent.sent()), (150, 150));
    assert_eq!(result.tally.histograms.response_time.len(), 150);
    assert!(agent.is_idle());
}

/// Requests are answered late, so some are only counted after the last tick.
///
/// Ten times as many requests are due as the test can send, one per
/// millisecond. Every second one is never answered and times out after two
/// seconds, and 50 may be in flight. So the first 100 are sent, and then one
/// for each that has timed out, which are 100 again before 2.5 s. Of the
/// requests at the low rate, five are sent once those have timed out as well.
#[test]
fn counters_only_go_up_and_agree_with_the_result() {
    let agent = start_agent_with(Script {
        unanswered_every: Some(2),
        capacity: Some(1000.0),
        ..Default::default()
    });
    let mut test = config(5);
    test.timeout = Some(Duration::from_secs(2));
    test.max_in_flight = 50.into();
    assert_eq!(agent.prepare("t", LONG, &test), None);
    assert_eq!(agent.phase("t"), TestPhase::Ready);
    // Far more than a worker can take. Then almost nothing, so that what
    // happens per tick decreases.
    assert_eq!(agent.rate("start", "t", 1, 10_000.0), None);
    let mut last = BTreeMap::new();
    let mut steps = 0;
    while agent.phase("t") < TestPhase::Finished {
        if steps == 25 {
            assert_eq!(agent.rate("rate", "t", 2, 5.0), None);
        }
        let now = agent.counters();
        for (name, before) in &last {
            assert!(now[name] >= *before, "{name}: {before} -> {}", now[name]);
        }
        last = now;
        agent.sleep(ms(100));
        steps += 1;
    }
    // The last request that gets no answer is due 300 ms before the end.
    assert_eq!(steps, 67);

    let result = agent.result("t").result.unwrap();
    let counters = agent.counters();
    let total = |name: &str| {
        let mut found = counters.iter().filter(|(n, _)| n.contains(name));
        let (_, value) = found.next().unwrap_or_else(|| panic!("no {name}"));
        assert!(found.next().is_none(), "several {name}");
        *value as u64
    };
    let counts = &result.tally.counts;
    assert_eq!(result.saturation.backpressure_drops, 22_500);
    assert_eq!((counts.requests, counts.timeouts), (205, 102));
    assert_eq!(counts.in_flight_drops, 2307);
    for (name, expected) in [
        (
            "netanvil_backpressure_drops_total",
            result.saturation.backpressure_drops,
        ),
        ("netanvil_requests_total", counts.requests),
        ("\"timed_out\"", counts.timeouts),
        ("sent_bytes_total", counts.bytes_sent),
        ("received_bytes_total", counts.bytes_received),
        (
            "latency_seconds_count",
            result.tally.histograms.response_time.len(),
        ),
    ] {
        assert_eq!(total(name), expected, "{name}");
    }
}

#[test]
fn commands_for_another_test_are_refused() {
    // A request is in flight when the test is stopped.
    let agent = start_agent_answered(Some(ms(150)));
    let test = config(60);
    let wrong_test = Some(RefusalCode::WrongTest);
    assert_eq!(agent.about("report", "t"), wrong_test);

    assert_eq!(agent.prepare("t", LONG, &test), None);
    // The leader repeats a request whose answer was lost.
    assert_eq!(agent.prepare("t", LONG, &test), None);
    assert_eq!(agent.prepare("other", LONG, &test), Some(RefusalCode::Busy));
    let (status, body) = agent.send("POST", "/test/start", &test);
    assert_eq!(status, 409);
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("test t of leader leader"));
    assert_eq!(agent.phase("t"), TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 10.0), None);

    for command in ["start", "rate"] {
        assert_eq!(agent.rate(command, "other", 9, 500.0), wrong_test);
    }
    for command in ["report", "stop", "result"] {
        assert_eq!(agent.about(command, "other"), wrong_test);
        // Same test ID, another leader.
        let mut test = test_ref("t");
        test.leader_id = "impostor".into();
        assert_eq!(agent.command(command, &agent.request(test)), wrong_test);
    }
    agent.sleep(ms(1500));
    let report = agent.report("t");
    assert_eq!(report.phase, TestPhase::Running);
    assert_eq!(report.window.unwrap().target_rps, 10.0);
    assert_eq!(agent.test().told, [Told::Rate(10.0)]);

    assert_eq!(agent.about("stop", "t"), None);
    assert_eq!(agent.about("stop", "t"), None, "can be repeated");
    assert_eq!(agent.phase("t"), TestPhase::Draining);
    // The request of 1.4 s is answered.
    agent.sleep(ms(50));
    let outcome = agent.result("t");
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.result.unwrap().tally.counts.requests, 15);
    assert_eq!(agent.about("stop", "t"), None);
    assert_eq!(
        agent.prepare("t", LONG, &test),
        Some(RefusalCode::WrongPhase)
    );
    assert_eq!(agent.prepare("other", LONG, &test), None);
    assert_eq!(agent.about("stop", "other"), None);
}

#[test]
fn late_rate_commands_are_refused() {
    let agent = start_agent();
    assert_eq!(agent.prepare("t", LONG, &config(60)), None);
    assert_eq!(agent.phase("t"), TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 10.0), None);
    assert_eq!(agent.rate("rate", "t", 5, 30.0), None);
    for seq in [1, 4, 5] {
        let refused = agent.rate("rate", "t", seq, 700.0);
        assert_eq!(refused, Some(RefusalCode::OutOfOrder));
    }
    assert_eq!(agent.rate("rate", "t", 6, -1.0), Some(RefusalCode::Invalid));
    agent.sleep(ms(2200));
    assert_eq!(agent.report("t").window.unwrap().target_rps, 30.0);
    // Somebody without a leader's authority cannot interfere, except to stop.
    for (method, path, body) in [
        ("PUT", "/rate", json!({ "rps": 900.0 })),
        ("PUT", "/hold", json!({ "rps": 900.0 })),
        ("DELETE", "/hold", json!({})),
        (
            "PUT",
            "/targets",
            json!({ "targets": ["http://127.0.0.1:10/"] }),
        ),
        ("PUT", "/headers", json!({ "headers": [["x-load", "1"]] })),
        ("PUT", "/signal", json!({ "name": "load", "value": 1.0 })),
        ("PUT", "/controller", json!({ "action": "none" })),
    ] {
        let (status, body) = agent.send(method, path, &body);
        assert_eq!(status, 409, "{method} {path}: {body}");
        let error = body["error"].as_str().unwrap();
        assert!(error.contains("only the leader"), "{error}");
    }
    // Looking is allowed.
    let (status, controller) = agent.send("GET", "/controller", &json!({}));
    assert_eq!((status, &controller["held_rps"]), (200, &json!(30.0)));
    agent.sleep(ms(300));
    assert_eq!(agent.test().told, [Told::Rate(10.0), Told::Rate(30.0)]);
    agent.stop_by_hand();
    let outcome = agent.result("t");
    assert!(outcome.error.unwrap().contains("own API"));
    // One every 30th of a second for 2.5 s, the first one at the start. The
    // next one would be due when the test is stopped.
    assert_eq!(outcome.result.unwrap().tally.counts.requests, 75);
}

#[test]
fn a_test_ends_when_its_leader_is_gone() {
    let agent = start_agent();
    let lease = ms(1500);
    let test = config(60);
    assert_eq!(agent.prepare("running", lease, &test), None);
    assert_eq!(agent.phase("running"), TestPhase::Ready);
    assert_eq!(agent.rate("start", "running", 1, 20.0), None);
    // Reports renew the lease, but only for the test that they are about. The
    // last one says that the leader has received the report of 2.5 s.
    for _ in 0..6 {
        agent.sleep(ms(500));
        assert_eq!(agent.phase("running"), TestPhase::Running);
    }
    agent.sleep(ms(999));
    assert_eq!(agent.about("report", "other"), Some(RefusalCode::WrongTest));
    assert!(!agent.is_idle(), "the lease lasts for 1.5 s");
    agent.sleep(ms(1));
    assert!(agent.is_idle(), "still running without a leader");
    // Still there for a leader that comes back.
    let outcome = agent.result("running");
    let error = outcome.error.unwrap();
    assert!(error.contains("no contact with the leader"), "{error}");
    assert_eq!(outcome.result.unwrap().tally.counts.requests, 80);
    assert_eq!(agent.sent(), 80);

    assert_eq!(agent.prepare("ready", lease, &test), None);
    assert_eq!(agent.phase("ready"), TestPhase::Ready);
    agent.sleep(ms(1499));
    assert!(!agent.is_idle());
    agent.sleep(ms(1));
    assert!(agent.is_idle(), "a ready test waits for ever");
    assert_eq!(agent.sent(), 0);
}

/// However long the test would wait for its requests.
#[test]
fn a_second_stop_frees_an_agent_at_once_but_not_that_of_a_leader() {
    // Its target never answers.
    let agent = start_agent_answered(None);
    let hour = Some(Duration::from_secs(3600));
    let mut test = TestConfig {
        duration: Duration::from_secs(60),
        rate: RateConfig::Static { rps: 20.0 },
        drain_timeout: hour,
        ..config(60)
    };
    test.timeout = hour;

    assert_eq!(agent.prepare("t", LONG, &test), None);
    assert_eq!(agent.phase("t"), TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 20.0), None);
    agent.sleep(ms(500));
    // The leader does not know whether the first one has arrived.
    for _ in 0..3 {
        assert_eq!(agent.about("stop", "t"), None);
        agent.sleep(ms(300));
        assert_eq!(agent.phase("t"), TestPhase::Draining);
    }
    // Nor does whoever stops it here know what the leader does.
    let still_waits = || {
        agent.sleep(ms(500));
        assert!(!agent.is_idle(), "does not wait for its requests");
    };
    agent.stop_by_hand();
    still_waits();
    agent.stop_by_hand();
    assert!(agent.is_idle());
    assert_eq!(
        agent.result("t").result.unwrap().tally.abandoned_requests,
        Some(10)
    );

    // The leader can ask for it, and whether that arrives twice does not matter.
    assert_eq!(agent.prepare("now", LONG, &test), None);
    assert_eq!(agent.phase("now"), TestPhase::Ready);
    assert_eq!(agent.rate("start", "now", 1, 20.0), None);
    agent.sleep(ms(500));
    let now = StopRequest {
        test: test_ref("now"),
        now: true,
        load_ended: false,
    };
    for _ in 0..2 {
        assert_eq!(agent.command("stop", &now), None);
    }
    let outcome = agent.result("now");
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.result.unwrap().tally.abandoned_requests, Some(10));

    // One that was started by hand.
    let (status, body) = agent.send("POST", "/test/start", &test);
    assert_eq!(status, 200, "{body}");
    agent.sleep(ms(500));
    agent.stop_by_hand();
    agent.sleep(ms(1000));
    assert!(!agent.is_idle(), "does not wait for its requests");
    refuses_changes(&agent, "ending");
    assert_eq!(agent.state(), "draining");
    agent.stop_by_hand();
    assert!(agent.is_idle());

    // One that has come to its end. Both are after that.
    test.duration = ms(500);
    let (status, body) = agent.send("POST", "/test/start", &test);
    assert_eq!(status, 200, "{body}");
    let hold = || agent.send("PUT", "/hold", &json!({ "rps": 20.0 })).0;
    agent.sleep(ms(499));
    assert_eq!(hold(), 200);
    agent.sleep(ms(1));
    assert_eq!(hold(), 409, "still sending");
    agent.stop_by_hand();
    still_waits();
    agent.stop_by_hand();
    assert!(agent.is_idle());
    refuses_changes(&agent, "no test running");
    assert_ne!(agent.state(), "draining");
    assert_eq!(agent.send("POST", "/stop", &json!({})).0, 409);
}

/// A script starts a test, waits until `/status` has another state, and gets the
/// result.
#[test]
fn whoever_waits_for_the_end_finds_the_result() {
    // The test waits for the answer after its load has ended.
    let agent = start_agent_answered(Some(ms(1500)));
    let get = |path| agent.send("GET", path, &json!({}));
    assert_eq!(agent.state(), "");
    let test = config(1);
    assert_eq!(agent.send("POST", "/test/start", &test).0, 200);
    let mut seen = Vec::new();
    for wait in [0, 999, 1, 499, 1] {
        agent.sleep(ms(wait));
        seen.push(agent.state());
    }
    assert_eq!(
        seen,
        ["running", "running", "draining", "draining", "completed"]
    );
    let (status, result) = get("/test/result");
    assert_eq!(status, 200, "{result}");
    assert_eq!(result["total_requests"], 1, "{result}");

    // A test of a leader, from which there is no result to get before the end.
    assert_eq!(agent.prepare("t", LONG, &config(60)), None);
    assert_eq!(agent.phase("t"), TestPhase::Ready);
    assert_eq!(agent.state(), "starting");
    assert_eq!(get("/test/result").0, 404);
    assert_eq!(agent.rate("start", "t", 1, 20.0), None);
    assert_eq!(agent.state(), "running");
    // With a request in flight, the first one does not end the test.
    agent.sleep(ms(1));
    agent.stop_by_hand();
    assert_eq!(agent.phase("t"), TestPhase::Draining);
    // The agent is free for the next one.
    agent.stop_by_hand();
    assert_eq!(
        agent.result("t").result.unwrap().tally.abandoned_requests,
        Some(1)
    );
}

/// Whoever sends it cannot know whether the test has ended yet.
#[test]
fn a_stop_just_after_the_end_does_not_change_the_result() {
    let agent = start_agent_answered(Some(Duration::from_secs(2)));
    let mut test = config(1);
    test.rate = RateConfig::Static { rps: 20.0 };
    assert_eq!(agent.prepare("t", LONG, &test), None);
    assert_eq!(agent.phase("t"), TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 20.0), None);
    agent.sleep(ms(1000));
    assert_eq!(agent.phase("t"), TestPhase::Draining);
    agent.stop_by_hand();
    // The last request is sent after 950 ms.
    agent.sleep(ms(1949));
    assert_eq!(agent.phase("t"), TestPhase::Draining);
    agent.sleep(ms(1));
    let outcome = agent.result("t");
    assert_eq!(outcome.error, None);
    let result = outcome.result.unwrap();
    assert_eq!(result.tally.abandoned_requests, Some(0));
    assert_eq!((result.tally.counts.requests, agent.sent()), (20, 20));
}

fn refuses_changes(agent: &Agent, why: &str) {
    for (method, path, body) in [
        ("PUT", "/rate", json!({ "rps": 9.0 })),
        ("PUT", "/hold", json!({ "rps": 9.0 })),
        ("DELETE", "/hold", json!({})),
        (
            "PUT",
            "/targets",
            json!({ "targets": ["http://localhost/"] }),
        ),
        ("PUT", "/headers", json!({ "headers": [] })),
        ("PUT", "/signal", json!({ "name": "load", "value": 1.0 })),
        ("PUT", "/controller", json!({ "action": "none" })),
        ("GET", "/controller", json!({})),
    ] {
        let (status, body) = agent.send(method, path, &body);
        assert_eq!(status, 409, "{method} {path}: {body}");
        let error = body["error"].as_str().unwrap();
        assert!(error.contains(why), "{method} {path}: {error}");
    }
}

#[test]
fn a_leader_of_another_version_is_told() {
    let agent = start_agent();
    // Nothing else about a future version is known.
    let future = json!({ "protocol_version": PROTOCOL_VERSION + 1, "release": "9.9.9" });
    // As version 9 has sent it. Its configuration cannot be read any more.
    let old: Value = serde_json::from_str(include_str!("../prepare-version-9.json")).unwrap();
    assert!(serde_json::from_value::<TestConfig>(old["config"].clone()).is_err());
    for (request, version) in [(future, PROTOCOL_VERSION + 1), (old, 9)] {
        let (status, body) = agent.send("POST", "/cluster/prepare", &request);
        assert_eq!(status, 409);
        assert_eq!(body["code"], "version_mismatch");
        let error = body["error"].as_str().unwrap();
        let release = request["release"].as_str().unwrap();
        for part in [release, RELEASE, &format!("version {version} ")] {
            assert!(error.contains(part), "{error}");
        }
    }
    let info = agent.info();
    assert_eq!(info.protocol_version, PROTOCOL_VERSION);
    assert!(!info.instance.is_empty());
    assert!(agent.agent.runner.tests().is_empty());
}

#[test]
fn a_test_that_cannot_run_says_why() {
    let agent = start_agent();
    let mut invalid = config(5);
    invalid.targets = vec!["tcp://127.0.0.1:1".into()];
    assert_eq!(
        agent.prepare("a", LONG, &invalid),
        Some(RefusalCode::Invalid)
    );
    assert!(agent.agent.runner.tests().is_empty());
    // Found out while preparing, which the leader does not wait for.
    for (id, failure, is_invalid) in [
        ("b", Failure::Other("no-such-host.invalid".into()), false),
        ("c", Failure::Invalid("the plugin is wrong".into()), true),
    ] {
        let why = failure.clone();
        agent.agent.runner.script(|script| {
            script.prepares_for = Some(ms(200));
            script.fails_with = Some(failure);
        });
        assert_eq!(agent.prepare(id, LONG, &config(5)), None);
        agent.sleep(ms(199));
        assert_eq!(agent.phase(id), TestPhase::Preparing);
        agent.sleep(ms(1));
        let report = agent.report(id);
        assert_eq!(report.phase, TestPhase::Finished);
        let (Failure::Other(why) | Failure::Invalid(why)) = why;
        assert!(report.error.unwrap().contains(&why));
        assert_eq!(report.invalid, is_invalid);
        assert!(agent.is_idle());
    }
}

/// A leader that gets no answers gives the agent up and lets others take over,
/// although its requests arrive.
#[test]
fn requests_of_a_leader_that_receives_nothing_do_not_renew_the_lease() {
    let agent = start_agent();
    assert_eq!(agent.prepare("t", ms(1500), &config(60)), None);
    assert_eq!(agent.phase("t"), TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 50.0), None);
    let heard = agent.report("t").at_ms;
    assert_eq!(heard, 0);
    let mut seq = 1;
    let mut command = || {
        agent.heard.set(heard);
        seq += 1;
        let refused = agent.rate("rate", "t", seq, 50.0);
        (refused, agent.phase("t"))
    };
    // The lease ends 1.5 s after the only report that the leader has confirmed.
    for wait in [[100; 14].as_slice(), &[99]].concat() {
        agent.sleep(ms(wait));
        assert_eq!(command(), (None, TestPhase::Running));
    }
    agent.sleep(ms(1));
    let refused = Some(RefusalCode::WrongPhase);
    assert_eq!(command(), (refused, TestPhase::Finished));
    assert_eq!(agent.sent(), 75);
    agent.sleep(ms(1500));
    assert_eq!(command(), (refused, TestPhase::Finished));
    assert_eq!(agent.sent(), 75, "load after the lease");
    let outcome = agent.result("t");
    assert!(outcome.error.unwrap().contains("no contact"));
    assert_eq!(outcome.result.unwrap().tally.counts.requests, 75);
}

#[test]
fn a_test_that_only_waits_for_answers_needs_no_leader() {
    // Its target never answers.
    let agent = start_agent_answered(None);
    let mut test = config(3);
    test.drain_timeout = Some(Duration::from_secs(4));
    test.max_in_flight = 5.into();
    assert_eq!(agent.prepare("t", ms(1500), &test), None);
    assert_eq!(agent.phase("t"), TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 50.0), None);
    for _ in 0..29 {
        agent.sleep(ms(100));
        assert_eq!(agent.phase("t"), TestPhase::Running);
    }
    agent.sleep(ms(100));
    let last = agent.report("t");
    assert_eq!(last.phase, TestPhase::Draining);
    // As the test was after two of its three seconds. Five requests were sent.
    let window = last.window.unwrap();
    assert_eq!(window.measured.in_flight_drops, 95, "{window:?}");
    assert_eq!(window.totals.in_flight_drops, 95);

    // The leader has last confirmed the report of 2.9 s, so the lease ends
    // after 4.4 s.
    agent.sleep(ms(2500));
    assert_eq!(agent.phase("t"), TestPhase::Draining);
    agent.sleep(ms(1499));
    assert_eq!(agent.phase("t"), TestPhase::Draining);
    agent.sleep(ms(1));
    let outcome = agent.result("t");
    assert_eq!(outcome.error, None);
    let result = outcome.result.unwrap();
    assert_eq!(result.tally.abandoned_requests, Some(5));
    assert_eq!(result.tally.counts.in_flight_drops, 145);
}

#[test]
fn stopping_a_test_before_it_is_ready_is_not_a_failure() {
    let agent = start_agent_with(Script {
        prepares_for: Some(Duration::from_secs(1)),
        ..Default::default()
    });
    assert_eq!(agent.prepare("t", LONG, &config(3)), None);
    assert_eq!(agent.phase("t"), TestPhase::Preparing);
    assert_eq!(agent.about("stop", "t"), None);
    let outcome = agent.result("t");
    assert!(outcome.error.is_none() && outcome.result.is_none());

    // Now only the start is missing.
    assert_eq!(agent.prepare("t2", LONG, &config(3)), None);
    agent.sleep(Duration::from_secs(1));
    assert_eq!(agent.phase("t2"), TestPhase::Ready);
    assert_eq!(agent.about("stop", "t2"), None);
    let outcome = agent.result("t2");
    assert!(outcome.error.is_none() && outcome.result.is_none());
    let stages = agent.agent.runner.tests();
    let stages = stages.iter().map(|test| (test.stage, test.sent));
    assert_eq!(
        stages.collect::<Vec<_>>(),
        [(Stage::Preparing, 0), (Stage::Ended, 0)]
    );
}

#[test]
fn an_agent_says_whose_test_it_is_busy_with() {
    let agent = start_agent();
    let busy_with = || agent.info().busy_with;
    assert_eq!(busy_with(), None);
    assert_eq!(agent.prepare("t", LONG, &config(60)), None);
    assert_eq!(busy_with(), Some(test_ref("t")));
    assert_eq!(agent.about("stop", "t"), None);
    agent.result("t");
    assert_eq!(busy_with(), None);
}

/// Both are needed: the rate controller sees the warmup, the result does not
/// contain it.
#[test]
fn reports_tell_the_warmup_apart() {
    let agent = start_agent();
    let test = TestConfig {
        warmup: Some(Duration::from_secs(2)),
        ..config(5)
    };
    assert_eq!(agent.prepare("t", LONG, &test), None);
    assert_eq!(agent.phase("t"), TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 50.0), None);
    // 50 requests per window, and the warmup is the first two windows.
    for (total, measured) in [(50, 0), (100, 0), (150, 50), (200, 100)] {
        agent.sleep(ms(1000));
        let window = agent.report("t").window.unwrap();
        let counts = (window.totals.requests, window.measured.requests);
        assert_eq!(counts, (total, measured));
        let warmup = window.warmup.unwrap();
        assert_eq!(warmup.response_time.len(), total - measured);
        assert_eq!(warmup == window.histograms, measured == 0);
        let since = window.histograms.since(&warmup).unwrap();
        assert_eq!(since.response_time.len(), measured);
        assert_eq!(since.service_time.len(), measured);
        assert_eq!(window.histograms.response_time.len(), total);
    }
}
