//! The agent's side of the protocol between a leader and its agents.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_proto::cluster::*;
use netanvil_test_servers::recording::{self, Recording};
use netanvil_types::{RateConfig, TestConfig};
use serde::Serialize;
use serde_json::{json, Value};

/// Timer threads with real-time priority may all be pinned to one core.
fn alone() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

struct Agent {
    url: String,
    client: reqwest::blocking::Client,
}

fn start_agent() -> Agent {
    let server = AgentServer::new("127.0.0.1:0", 1, None).unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    std::thread::spawn(move || server.run());
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .build()
        .unwrap();
    Agent { url, client }
}

fn test_ref(id: &str) -> TestRef {
    TestRef {
        test_id: id.into(),
        leader_id: "leader".into(),
    }
}

impl Agent {
    fn send(&self, method: &str, path: &str, body: &impl Serialize) -> (u16, Value) {
        let reply = self
            .client
            .request(method.parse().unwrap(), format!("{}{path}", self.url))
            .json(body)
            .send()
            .unwrap();
        (reply.status().as_u16(), reply.json().unwrap())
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
        };
        self.command("prepare", &request)
    }

    fn rate(&self, command: &str, id: &str, seq: u64, rps: f64) -> Option<RefusalCode> {
        let test = test_ref(id);
        self.command(command, &RateRequest { test, seq, rps })
    }

    fn about(&self, command: &str, id: &str) -> Option<RefusalCode> {
        self.command(command, &TestRequest { test: test_ref(id) })
    }

    fn report(&self, id: &str) -> TestReport {
        let request = TestRequest { test: test_ref(id) };
        let (status, body) = self.send("POST", "/cluster/report", &request);
        assert_eq!(status, 200, "{body}");
        serde_json::from_value(body).unwrap()
    }

    fn await_phase(&self, id: &str, phase: TestPhase) -> TestReport {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let report = self.report(id);
            if report.phase >= phase {
                assert_eq!(report.phase, phase, "{report:?}");
                return report;
            }
            assert!(Instant::now() < deadline, "still {:?}", report.phase);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn result(&self, id: &str) -> TestOutcome {
        self.await_phase(id, TestPhase::Finished);
        let request = TestRequest { test: test_ref(id) };
        let (status, body) = self.send("POST", "/cluster/result", &request);
        assert_eq!(status, 200, "{body}");
        serde_json::from_value(body).unwrap()
    }

    fn is_idle(&self) -> bool {
        let info = self.client.get(format!("{}/info", self.url)).send();
        let info: Value = info.unwrap().json().unwrap();
        info["state"] == "Idle"
    }
}

const LONG: Duration = Duration::from_secs(60);

fn config(server: &Recording, seconds: u64) -> TestConfig {
    TestConfig {
        targets: vec![format!("http://{}/", server.addr)],
        duration: Duration::from_secs(seconds),
        rate: RateConfig::Static { rps: 1.0 },
        num_cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

#[test]
fn a_test_goes_through_its_phases() {
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    assert_eq!(agent.prepare("t", LONG, &config(&server, 3)), None);
    let ready = agent.await_phase("t", TestPhase::Ready);
    assert_eq!(ready.workers, 1);
    assert!(ready.window.is_none());
    assert!(!agent.is_idle());
    assert_eq!(agent.about("result", "t"), Some(RefusalCode::WrongPhase));
    assert_eq!(
        agent.rate("rate", "t", 1, 5.0),
        Some(RefusalCode::WrongPhase)
    );
    std::thread::sleep(Duration::from_millis(1200));
    assert!(server.requests().is_empty(), "load before the start");

    assert_eq!(agent.rate("start", "t", 1, 50.0), None);
    agent.await_phase("t", TestPhase::Running);
    assert_eq!(
        agent.rate("start", "t", 2, 50.0),
        Some(RefusalCode::WrongPhase)
    );
    std::thread::sleep(Duration::from_millis(1500));
    let window = agent.report("t").window.unwrap();
    assert!(window.seq >= 1 && window.elapsed_secs >= 0.9);
    assert_eq!(window.target_rps, 50.0);
    assert!(window.totals.requests > 20, "{window:?}");
    assert_eq!(
        window.histograms.response_time.len(),
        window.totals.requests
    );

    let outcome = agent.result("t");
    assert_eq!(outcome.error, None);
    let result = outcome.result.unwrap();
    // Exact, although the last window was reported before the end.
    assert_eq!(result.counts.requests, server.requests().len() as u64);
    assert_eq!(
        result.histograms.response_time.len(),
        result.counts.requests
    );
    assert!(agent.is_idle());
}

#[test]
fn commands_for_another_test_are_refused() {
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    let test = config(&server, 60);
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
    agent.await_phase("t", TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 10.0), None);

    for command in ["start", "rate"] {
        assert_eq!(agent.rate(command, "other", 9, 500.0), wrong_test);
    }
    for command in ["report", "stop", "result"] {
        assert_eq!(agent.about(command, "other"), wrong_test);
        // Same test ID, another leader.
        let mut test = test_ref("t");
        test.leader_id = "impostor".into();
        assert_eq!(agent.command(command, &TestRequest { test }), wrong_test);
    }
    // Longer than it takes to stop.
    std::thread::sleep(Duration::from_millis(1500));
    let report = agent.report("t");
    assert_eq!(report.phase, TestPhase::Running);
    assert_eq!(report.window.unwrap().target_rps, 10.0);

    assert_eq!(agent.about("stop", "t"), None);
    assert_eq!(agent.about("stop", "t"), None, "can be repeated");
    assert_eq!(agent.result("t").error, None);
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
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    assert_eq!(agent.prepare("t", LONG, &config(&server, 60)), None);
    agent.await_phase("t", TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 10.0), None);
    assert_eq!(agent.rate("rate", "t", 5, 30.0), None);
    for seq in [1, 4, 5] {
        let refused = agent.rate("rate", "t", seq, 700.0);
        assert_eq!(refused, Some(RefusalCode::OutOfOrder));
    }
    assert_eq!(agent.rate("rate", "t", 6, -1.0), Some(RefusalCode::Invalid));
    std::thread::sleep(Duration::from_millis(2200));
    assert_eq!(agent.report("t").window.unwrap().target_rps, 30.0);
    // Somebody without a leader's authority cannot interfere, except to stop.
    for (method, path) in [("PUT", "/rate"), ("PUT", "/hold"), ("DELETE", "/hold")] {
        let (status, body) = agent.send(method, path, &json!({ "rps": 900.0 }));
        assert_eq!(status, 409, "{method} {path}: {body}");
    }
    assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
    let outcome = agent.result("t");
    assert!(outcome.error.unwrap().contains("own API"));
    assert!(outcome.result.unwrap().counts.requests > 0);
}

#[test]
fn a_test_ends_when_its_leader_is_gone() {
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    let lease = Duration::from_millis(1500);
    let test = config(&server, 60);
    assert_eq!(agent.prepare("running", lease, &test), None);
    agent.await_phase("running", TestPhase::Ready);
    assert_eq!(agent.rate("start", "running", 1, 20.0), None);
    // Any command renews the lease, but only for the test that it names.
    for _ in 0..6 {
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(agent.report("running").phase, TestPhase::Running);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while !agent.is_idle() {
        assert!(Instant::now() < deadline, "still running without a leader");
        assert_eq!(agent.about("report", "other"), Some(RefusalCode::WrongTest));
        std::thread::sleep(Duration::from_millis(100));
    }
    // Still there for a leader that comes back.
    let outcome = agent.result("running");
    let error = outcome.error.unwrap();
    assert!(error.contains("nothing heard from the leader"), "{error}");
    assert!(outcome.result.unwrap().counts.requests >= 40);

    let sent = server.requests().len();
    assert_eq!(agent.prepare("ready", lease, &test), None);
    agent.await_phase("ready", TestPhase::Ready);
    std::thread::sleep(Duration::from_secs(2));
    assert!(agent.is_idle(), "a ready test waits for ever");
    assert_eq!(server.requests().len(), sent);
}

#[test]
fn a_leader_of_another_version_is_told() {
    let agent = start_agent();
    // Nothing else about a future version is known.
    let request = json!({ "protocol_version": PROTOCOL_VERSION + 1, "release": "9.9.9" });
    let (status, body) = agent.send("POST", "/cluster/prepare", &request);
    assert_eq!(status, 409);
    assert_eq!(body["code"], "version_mismatch");
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("9.9.9") && error.contains(RELEASE),
        "{error}"
    );
    let info = agent.client.get(format!("{}/info", agent.url)).send();
    let info: NodeDescription = info.unwrap().json().unwrap();
    assert_eq!(info.protocol_version, PROTOCOL_VERSION);
    assert!(!info.instance.is_empty());
}

#[test]
fn a_test_that_cannot_run_says_why() {
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    let mut invalid = config(&server, 5);
    invalid.targets = vec!["tcp://127.0.0.1:1".into()];
    assert_eq!(
        agent.prepare("a", LONG, &invalid),
        Some(RefusalCode::Invalid)
    );
    let unknown_host = TestConfig {
        targets: vec!["udp://no-such-host.invalid:80".into()],
        protocol: Some(netanvil_types::ProtocolConfig::Udp(Default::default())),
        ..config(&server, 5)
    };
    // Found out while preparing, which the leader does not wait for.
    assert_eq!(agent.prepare("b", LONG, &unknown_host), None);
    let report = agent.await_phase("b", TestPhase::Finished);
    assert!(report.error.unwrap().contains("no-such-host.invalid"));
    assert!(agent.is_idle());
}

/// The default limit for request bodies is 2 MB.
#[test]
fn a_large_plugin_can_be_sent() {
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    let mut source = format!(
        "function generate(ctx) return {{ method = 'GET', url = 'http://{}/' }} end\n-- ",
        server.addr
    )
    .into_bytes();
    source.resize(3 * 1024 * 1024, b'x');
    let test = TestConfig {
        plugin: Some(netanvil_types::PluginConfig {
            plugin_type: netanvil_types::PluginType::Lua,
            source,
        }),
        ..config(&server, 1)
    };
    assert_eq!(agent.prepare("t", LONG, &test), None);
    agent.await_phase("t", TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 20.0), None);
    assert_eq!(agent.result("t").error, None);
    assert!(!server.requests().is_empty());
}
