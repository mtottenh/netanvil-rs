//! The agent's side of the protocol between a leader and its agents.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_certs::testing;
use netanvil_proto::cluster::*;
use netanvil_proto::log::{Level, Log};
use netanvil_proto::watch::{Kind as Failure, Role};
use netanvil_serve::{ClientTls, Kind};
use netanvil_test_servers::json;
use netanvil_test_servers::recording::{self, Recording};
use netanvil_types::{EventLogOutput, FirstErrors, Placement, RateConfig, TestConfig, HIDDEN};
use serde::Serialize;
use serde_json::{json, Value};

/// Timer threads spin at real-time priority, and there may be few CPUs.
fn alone() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

struct Agent {
    url: String,
    leader: reqwest::blocking::Client,
    monitoring: reqwest::blocking::Client,
    /// Where there is nothing but metrics.
    metrics_url: String,
    /// `at_ms` of the latest report, which every request confirms.
    heard: Cell<u64>,
}

fn start_agent() -> Agent {
    start_agent_with(|_| ())
}

fn start_agent_in(artifacts: Option<&std::path::Path>) -> Agent {
    start_agent_with(|server| {
        if let Some(dir) = artifacts {
            server.set_artifact_dir(dir.into());
        }
    })
}

fn start_agent_with(change: impl FnOnce(&mut AgentServer)) -> Agent {
    let access = testing::access(Kind::Agent);
    let mut server = AgentServer::new("127.0.0.1:0", 1, None, access).unwrap();
    change(&mut server);
    let url = format!("https://{}", server.local_addr().unwrap());
    let metrics = server.serve_metrics("127.0.0.1:0", testing::access(Kind::Agent));
    let metrics_url = format!("https://{}", metrics.unwrap());
    std::thread::spawn(move || server.run());
    let client = |kind| {
        let certificate = testing::client(kind, Kind::Agent);
        reqwest::blocking::Client::builder()
            .use_preconfigured_tls((*certificate.config()).clone())
            .no_proxy()
            .build()
            .unwrap()
    };
    Agent {
        url,
        leader: client(Kind::Leader),
        monitoring: client(Kind::Metrics),
        metrics_url,
        heard: Cell::new(0),
    }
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
            .leader
            .request(method.parse().unwrap(), format!("{}{path}", self.url))
            .json(body)
            .send()
            .unwrap();
        (
            reply.status().as_u16(),
            json::read(reply.text().unwrap()).unwrap(),
        )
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
        let rate = self.rate_request(id, seq, rps, max_requests);
        match command {
            "start" => self.start(rate, Placement::alone(1)),
            _ => self.command(command, &rate),
        }
    }

    fn rate_request(&self, id: &str, seq: u64, rps: f64, max_requests: Option<u64>) -> RateRequest {
        RateRequest {
            test: test_ref(id),
            seq,
            rps,
            max_requests,
            heard_ms: self.heard.get(),
        }
    }

    fn start(&self, rate: RateRequest, placement: Placement) -> Option<RefusalCode> {
        self.command("start", &StartRequest { rate, placement })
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
        self.report_with(id, None)
    }

    fn report_with(&self, id: &str, details: Option<DetailsRequest>) -> TestReport {
        let request = ReportRequest {
            details,
            ..self.request(test_ref(id))
        };
        let (status, body) = self.send("POST", "/cluster/report", &request);
        assert_eq!(status, 200, "{body}");
        let report: TestReport = serde_json::from_value(body).unwrap();
        self.heard.set(report.at_ms);
        report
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

    /// Every counter that Prometheus sees, histograms included.
    fn counters(&self) -> BTreeMap<String, f64> {
        let url = format!("{}/metrics/prometheus", self.url);
        let text = self.monitoring.get(url).send().unwrap().text().unwrap();
        let samples = text.lines().filter(|line| !line.starts_with('#'));
        samples
            .map(|line| line.rsplit_once(' ').unwrap())
            .filter(|(name, _)| name.contains("_total") || name.contains("latency_seconds_"))
            .map(|(name, value)| (name.to_owned(), value.parse().unwrap()))
            .collect()
    }

    fn is_idle(&self) -> bool {
        let info = self.leader.get(format!("{}/info", self.url)).send();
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
        cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

#[test]
fn an_agent_sends_when_it_is_its_turn() {
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    assert_eq!(agent.prepare("t", LONG, &config(&server, 2)), None);
    agent.await_phase("t", TestPhase::Ready);
    let start = |id, seq, first_worker| {
        let place = Placement {
            first_worker,
            total_workers: 5,
        };
        agent.start(agent.rate_request(id, seq, 0.2, None), place)
    };
    assert_eq!(start("t", 1, 5), Some(RefusalCode::Invalid));
    // The fourth of five workers, and one request per second altogether.
    assert_eq!(start("t", 2, 3), None);
    assert_eq!(agent.result("t").result.unwrap().tally.counts.requests, 0);

    assert_eq!(agent.prepare("u", LONG, &config(&server, 5)), None);
    agent.await_phase("u", TestPhase::Ready);
    assert_eq!(start("u", 1, 3), None);
    let sent = agent.result("u").result.unwrap().tally.counts.requests;
    assert_eq!((sent, server.requests().len()), (1, 1));
}

#[test]
fn no_more_requests_are_sent_than_the_leader_allows() {
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    assert_eq!(agent.prepare("t", LONG, &config(&server, 4)), None);
    agent.await_phase("t", TestPhase::Ready);
    let command = |name, seq, n| agent.limited_rate(name, "t", seq, 200.0, Some(n));
    assert_eq!(command("start", 1, 20), None);
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(server.requests().len(), 20);
    assert_eq!(command("rate", 2, 35), None);
    let result = agent.result("t").result.unwrap();
    assert_eq!(result.tally.counts.requests, 35);
    assert_eq!(server.requests().len(), 35);
}

/// Requests are answered late, so some are only counted after the last tick.
#[test]
fn counters_only_go_up_and_agree_with_the_result() {
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    let mut test = config(&server, 5);
    test.targets.push(silent_target());
    test.timeout = Some(Duration::from_secs(2));
    test.max_in_flight = 50.into();
    assert_eq!(agent.prepare("t", LONG, &test), None);
    agent.await_phase("t", TestPhase::Ready);
    // Far more than a worker can take. Then almost nothing, so that what
    // happens per tick decreases.
    assert_eq!(agent.rate("start", "t", 1, 3_000_000.0), None);
    let started = Instant::now();
    let mut slowed_down = false;
    let mut last = BTreeMap::new();
    while agent.report("t").phase < TestPhase::Finished {
        if !slowed_down && started.elapsed() > Duration::from_millis(2500) {
            assert_eq!(agent.rate("rate", "t", 2, 5.0), None);
            slowed_down = true;
        }
        let now = agent.counters();
        for (name, before) in &last {
            assert!(now[name] >= *before, "{name}: {before} -> {}", now[name]);
        }
        last = now;
        std::thread::sleep(Duration::from_millis(100));
    }

    let result = agent.result("t").result.unwrap();
    let counters = agent.counters();
    let total = |name: &str| {
        let mut found = counters.iter().filter(|(n, _)| n.contains(name));
        let (_, value) = found.next().unwrap_or_else(|| panic!("no {name}"));
        assert!(found.next().is_none(), "several {name}");
        *value as u64
    };
    let counts = &result.tally.counts;
    assert!(result.saturation.backpressure_drops > 1000);
    assert!(counts.timeouts > 0);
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
fn a_leader_learns_about_threads_and_reads_the_log_if_it_asks() {
    let _alone = alone();
    let log = Arc::new(Log::new(100));
    let (agent, server) = (
        start_agent_with(|server| server.set_log(log.clone())),
        recording::http(),
    );
    log.write(Level::Info, None, "an earlier test".into());
    assert_eq!(agent.prepare("t", LONG, &config(&server, 20)), None);
    agent.await_phase("t", TestPhase::Ready);
    log.write(Level::Warn, Some(Role::Worker(0)), "careful".into());
    assert_eq!(agent.report("t").details, None);
    let question = DetailsRequest::default();
    let details = agent.report_with("t", Some(question)).details.unwrap();
    assert_eq!(details.threads, []);
    let line = &details.lines[0];
    assert_eq!((details.lines.len(), &*line.text), (1, "careful"));
    assert_eq!(line.thread, Some(Role::Worker(0)));

    assert_eq!(agent.rate("start", "t", 1, 200.0), None);
    let question = DetailsRequest {
        lines_after: Some(line.number),
        closely: true,
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    let ([timer, worker], window) = loop {
        std::thread::sleep(Duration::from_millis(500));
        let report = agent.report_with("t", Some(question.clone()));
        let details = report.details.unwrap();
        assert_eq!(details.lines, []);
        if let Ok(threads) = <[_; 2]>::try_from(details.threads) {
            break (
                threads,
                report.window.expect("the window that they go with"),
            );
        }
        assert!(Instant::now() < deadline, "nothing about its threads");
    };
    assert_eq!((timer.role, worker.role), (Role::Timer, Role::Worker(0)));
    assert_eq!(worker.figures.asked, Some(200.0));
    assert!(worker.figures.sent.unwrap() > 0.0);
    assert_eq!(worker.figures.failed(Failure::Rejected).unwrap().total, 0);
    // The kernel has been asked as well.
    let time = worker.time.unwrap();
    assert!(time.works > 0.0 && time.waits < 1.0, "{time:?}");
    assert!(!worker.cpus.unwrap().is_empty());
    assert!(worker.others.is_some());

    let load = window.load.unwrap();
    assert!((load.due - 200.0 * load.secs).abs() < 1.0, "{load:?}");
    assert!(load.secs <= window.elapsed_secs && load.secs > window.elapsed_secs - 1.0);
    assert_eq!(agent.about("stop", "t"), None);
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
    assert_eq!(result.tally.counts.requests, server.requests().len() as u64);
    assert_eq!(
        result.tally.histograms.response_time.len(),
        result.tally.counts.requests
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
        assert_eq!(agent.command(command, &agent.request(test)), wrong_test);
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
    let other = recording::http();
    let targets = json!({ "targets": [format!("http://{}/", other.addr)] });
    for (method, path, body) in [
        ("PUT", "/rate", json!({ "rps": 900.0 })),
        ("PUT", "/hold", json!({ "rps": 900.0 })),
        ("DELETE", "/hold", json!({})),
        ("PUT", "/targets", targets),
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
    std::thread::sleep(Duration::from_millis(300));
    assert!(other.requests().is_empty());
    assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
    let outcome = agent.result("t");
    assert!(outcome.error.unwrap().contains("own API"));
    assert!(outcome.result.unwrap().tally.counts.requests > 0);
}

/// The agent is ready, but the leader never says to start.
#[test]
fn a_test_that_was_never_started_leaves_no_files() {
    let _alone = alone();
    let dir = tempfile::tempdir().unwrap();
    let agent = start_agent_in(Some(dir.path()));
    let server = recording::http();
    let test = TestConfig {
        event_log: Some(EventLogOutput {
            output_dir: "events".into(),
            sample_rate: 1.0,
        }),
        control_trace: Some("trace".into()),
        rate: serde_json::from_str(
            r#"{"type": "Adaptive", "bounds": {"min_rps": 1.0, "max_rps": 10.0}, "constraints": []}"#,
        )
        .unwrap(),
        ..config(&server, 1)
    };
    let left = || std::fs::read_dir(dir.path()).unwrap().count();

    // Long enough to look at the files before it runs out.
    let lease = Duration::from_secs(5);
    assert_eq!(agent.prepare("lapsed", lease, &test), None);
    agent.await_phase("lapsed", TestPhase::Ready);
    assert_eq!(left(), 2);
    // Asking for a report would renew the lease.
    let deadline = Instant::now() + Duration::from_secs(20);
    while !agent.is_idle() {
        assert!(Instant::now() < deadline, "a ready test waits for ever");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(left(), 0);

    let lease = Duration::from_secs(30);
    assert_eq!(agent.prepare("stopped", lease, &test), None);
    agent.await_phase("stopped", TestPhase::Ready);
    assert_eq!(agent.about("stop", "stopped"), None);
    agent.await_phase("stopped", TestPhase::Finished);
    assert_eq!(left(), 0);

    // The same names again.
    assert_eq!(agent.prepare("run", lease, &test), None);
    agent.await_phase("run", TestPhase::Ready);
    assert_eq!(agent.rate("start", "run", 1, 20.0), None);
    agent.await_phase("run", TestPhase::Finished);
    assert!(dir.path().join("events/events_core_0.arrow").is_file());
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
    // Reports renew the lease, but only for the test that they are about.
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
    assert!(error.contains("no contact with the leader"), "{error}");
    assert!(outcome.result.unwrap().tally.counts.requests >= 40);

    let sent = server.requests().len();
    assert_eq!(agent.prepare("ready", lease, &test), None);
    agent.await_phase("ready", TestPhase::Ready);
    std::thread::sleep(Duration::from_secs(2));
    assert!(agent.is_idle(), "a ready test waits for ever");
    assert_eq!(server.requests().len(), sent);
}

/// However long the test would wait for its requests.
#[test]
fn a_second_stop_frees_an_agent_at_once_but_not_that_of_a_leader() {
    let _alone = alone();
    let agent = start_agent();
    // Accepts connections, but never answers.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let hour = Some(Duration::from_secs(3600));
    let mut test = TestConfig {
        targets: vec![format!("http://{}/", silent.local_addr().unwrap())],
        duration: Duration::from_secs(60),
        rate: RateConfig::Static { rps: 20.0 },
        cores: 1,
        drain_timeout: hour,
        ..Default::default()
    };
    test.timeout = hour;
    let await_idle = || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !agent.is_idle() {
            assert!(Instant::now() < deadline, "still busy");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let stop = || assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);

    assert_eq!(agent.prepare("t", LONG, &test), None);
    agent.await_phase("t", TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 20.0), None);
    std::thread::sleep(Duration::from_millis(500));
    // The leader does not know whether the first one has arrived.
    for _ in 0..3 {
        assert_eq!(agent.about("stop", "t"), None);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(agent.report("t").phase, TestPhase::Draining);
    }
    // Nor does whoever stops it here know what the leader does.
    let still_waits = || {
        std::thread::sleep(Duration::from_millis(500));
        assert!(!agent.is_idle(), "does not wait for its requests");
    };
    stop();
    still_waits();
    stop();
    await_idle();
    assert!(agent.result("t").result.unwrap().tally.abandoned_requests > Some(0));

    // The leader can ask for it, and whether that arrives twice does not matter.
    assert_eq!(agent.prepare("now", LONG, &test), None);
    agent.await_phase("now", TestPhase::Ready);
    assert_eq!(agent.rate("start", "now", 1, 20.0), None);
    std::thread::sleep(Duration::from_millis(500));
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
    assert!(outcome.result.unwrap().tally.abandoned_requests > Some(0));

    // One that was started by hand.
    let (status, body) = agent.send("POST", "/test/start", &test);
    assert_eq!(status, 200, "{body}");
    std::thread::sleep(Duration::from_millis(500));
    stop();
    std::thread::sleep(Duration::from_secs(1));
    assert!(!agent.is_idle(), "does not wait for its requests");
    refuses_changes(&agent, "ending");
    let state = || agent.send("GET", "/status", &json!({})).1["state"].clone();
    assert_eq!(state(), "draining");
    stop();
    await_idle();

    // One that has come to its end. Both are after that.
    test.duration = Duration::from_millis(500);
    let (status, body) = agent.send("POST", "/test/start", &test);
    assert_eq!(status, 200, "{body}");
    let deadline = Instant::now() + Duration::from_secs(20);
    while agent.send("PUT", "/hold", &json!({ "rps": 1.0 })).0 == 200 {
        assert!(Instant::now() < deadline, "still sending");
        std::thread::sleep(Duration::from_millis(50));
    }
    stop();
    still_waits();
    stop();
    await_idle();
    refuses_changes(&agent, "no test running");
    assert_ne!(state(), "draining");
    assert_eq!(agent.send("POST", "/stop", &json!({})).0, 409);
}

/// A script starts a test, waits until `/status` has another state, and gets the
/// result.
#[test]
fn whoever_waits_for_the_end_finds_the_result() {
    let _alone = alone();
    let agent = start_agent();
    let get = |path| agent.send("GET", path, &json!({}));
    let state = || {
        let state = get("/status").1["state"].clone();
        state.as_str().unwrap().to_string()
    };
    assert_eq!(state(), "");
    let server = recording::http_after(Duration::from_secs(1));
    let test = config(&server, 1);
    assert_eq!(agent.send("POST", "/test/start", &test).0, 200);
    let mut seen = vec![state()];
    while ["starting", "running", "draining"].contains(&seen.last().unwrap().as_str()) {
        assert!(seen.len() < 1000, "{seen:?}");
        std::thread::sleep(Duration::from_millis(20));
        seen.push(state());
    }
    let (status, result) = get("/test/result");
    assert_eq!(status, 200, "{result}");
    assert!(result["total_requests"].as_u64().unwrap() > 0, "{result}");
    seen.dedup();
    assert_eq!(seen, ["running", "draining", "completed"]);

    // A test of a leader, from which there is no result to get before the end.
    assert_eq!(agent.prepare("t", LONG, &config(&server, 60)), None);
    agent.await_phase("t", TestPhase::Ready);
    assert_eq!(state(), "starting");
    assert_eq!(get("/test/result").0, 404);
    let answered = server.requests().len();
    assert_eq!(agent.rate("start", "t", 1, 20.0), None);
    assert_eq!(state(), "running");
    // With a request in flight, the first one does not end the test.
    while server.requests().len() == answered {
        std::thread::sleep(Duration::from_millis(5));
    }
    // The agent is free for the next one.
    for _ in 0..2 {
        assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
    }
    agent.result("t");
}

/// Whoever sends it cannot know whether the test has ended yet.
#[test]
fn a_stop_just_after_the_end_does_not_change_the_result() {
    let _alone = alone();
    let agent = start_agent();
    let server = recording::http_after(Duration::from_secs(2));
    let mut test = config(&server, 1);
    test.rate = RateConfig::Static { rps: 20.0 };
    assert_eq!(agent.prepare("t", LONG, &test), None);
    agent.await_phase("t", TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 20.0), None);
    agent.await_phase("t", TestPhase::Draining);
    assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
    let outcome = agent.result("t");
    assert_eq!(outcome.error, None);
    let result = outcome.result.unwrap();
    assert_eq!(result.tally.abandoned_requests, Some(0));
    assert_eq!(result.tally.counts.requests, server.requests().len() as u64);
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
    let old: Value = serde_json::from_str(include_str!("prepare-version-9.json")).unwrap();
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
    let info = agent.leader.get(format!("{}/info", agent.url)).send();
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
        protocol: netanvil_types::ProtocolConfig::Udp(Default::default()),
        ..config(&server, 5)
    };
    // Found out while preparing, which the leader does not wait for.
    assert_eq!(agent.prepare("b", LONG, &unknown_host), None);
    let report = agent.await_phase("b", TestPhase::Finished);
    assert!(report.error.unwrap().contains("no-such-host.invalid"));
    assert!(agent.is_idle());
}

/// They can quote the plugin, and only the leader may see that.
#[test]
fn messages_of_errors_are_only_for_the_leader() {
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    // Without any request there would be no result.
    let source = format!(
        "n = 0 function generate(ctx) n = n + 1 if n % 2 == 0 then error('word-in-plugin') end \
         return {{ method = 'GET', url = 'http://{}/' }} end",
        server.addr
    );
    let test = TestConfig {
        plugin: Some(netanvil_types::PluginConfig {
            plugin_type: netanvil_types::PluginType::Lua,
            source: source.into(),
            limits: Default::default(),
        }),
        ..config(&server, 4)
    };
    let is_hidden = || {
        for url in [&agent.url, &agent.metrics_url] {
            let answer = agent.monitoring.get(format!("{url}/metrics")).send();
            let said: Value = answer.unwrap().json().unwrap();
            let error = json!({ "outcome": "generator_error", "message": HIDDEN });
            assert_eq!(said["first_errors"], json!([error]), "{said}");
        }
    };
    let told = |errors: &FirstErrors<f64>| errors.list()[0].message.contains("word-in-plugin");
    assert_eq!(agent.prepare("t", LONG, &test), None);
    agent.await_phase("t", TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 50.0), None);
    let deadline = Instant::now() + Duration::from_secs(10);
    let window = loop {
        assert!(Instant::now() < deadline);
        match agent.report("t").window {
            Some(window) if !window.first_errors.is_empty() => break window,
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    assert!(told(&window.first_errors));
    is_hidden();
    let result = agent.result("t").result.unwrap();
    assert!(told(&result.tally.first_errors));
    is_hidden();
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
            limits: Default::default(),
        }),
        ..config(&server, 1)
    };
    assert_eq!(agent.prepare("t", LONG, &test), None);
    agent.await_phase("t", TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 20.0), None);
    assert_eq!(agent.result("t").error, None);
    assert!(!server.requests().is_empty());
}

/// A leader that gets no answers gives the agent up and lets others take over,
/// although its requests arrive.
#[test]
fn requests_of_a_leader_that_receives_nothing_do_not_renew_the_lease() {
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    let lease = Duration::from_millis(1500);
    assert_eq!(agent.prepare("t", lease, &config(&server, 60)), None);
    let accepted = Instant::now();
    agent.await_phase("t", TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 50.0), None);
    let heard = agent.report("t").at_ms;
    let mut sent = 0;
    let mut seq = 1;
    loop {
        agent.heard.set(heard);
        let elapsed = accepted.elapsed().as_millis() as u64;
        // `accepted` is a bit late, and so is the arrival of a request.
        let expired = elapsed > heard + 1500 + 100;
        if expired && sent == 0 {
            sent = server.requests().len();
        }
        if elapsed > heard + 3000 {
            break;
        }
        seq += 1;
        let refused = agent.rate("rate", "t", seq, 50.0);
        assert!(refused.is_some() || !expired);
        let phase = agent.report("t").phase;
        assert!(phase >= TestPhase::Draining || !expired);
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(sent > 50, "{sent}");
    assert_eq!(server.requests().len(), sent, "load after the lease");
    let outcome = agent.result("t");
    assert!(outcome.error.unwrap().contains("no contact"));
    assert_eq!(outcome.result.unwrap().tally.counts.requests, sent as u64);
}

/// A target that never answers.
fn silent_target() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || listener.incoming().collect::<Vec<_>>());
    url
}

#[test]
fn a_test_that_only_waits_for_answers_needs_no_leader() {
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    let mut test = config(&server, 3);
    test.targets = vec![silent_target()];
    test.drain_timeout = Some(Duration::from_secs(4));
    test.max_in_flight = 5.into();
    let lease = Duration::from_millis(1500);
    assert_eq!(agent.prepare("t", lease, &test), None);
    agent.await_phase("t", TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 50.0), None);
    let mut last = agent.await_phase("t", TestPhase::Running);
    while last.phase == TestPhase::Running {
        std::thread::sleep(Duration::from_millis(100));
        last = agent.report("t");
    }
    assert_eq!(last.phase, TestPhase::Draining);
    let window = last.window.unwrap();
    assert!(window.measured.in_flight_drops > 50, "{window:?}");
    assert_eq!(
        window.measured.in_flight_drops,
        window.totals.in_flight_drops
    );

    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(agent.report("t").phase, TestPhase::Draining);
    let outcome = agent.result("t");
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.result.unwrap().tally.abandoned_requests, Some(5));
}

#[test]
fn stopping_a_test_before_it_is_ready_is_not_a_failure() {
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    let mut test = config(&server, 3);
    test.plugin = Some(netanvil_types::PluginConfig {
        plugin_type: netanvil_types::PluginType::Lua,
        source: b"local s = os.clock() while os.clock() - s < 1 do end
            function generate(ctx) error('unused') end"
            .to_vec(),
        limits: Default::default(),
    });
    assert_eq!(agent.prepare("t", LONG, &test), None);
    assert_eq!(agent.about("stop", "t"), None);
    let outcome = agent.result("t");
    assert!(outcome.error.is_none() && outcome.result.is_none());

    // Now only the start is missing.
    let ready = config(&server, 3);
    assert_eq!(agent.prepare("t2", LONG, &ready), None);
    agent.await_phase("t2", TestPhase::Ready);
    assert_eq!(agent.about("stop", "t2"), None);
    let outcome = agent.result("t2");
    assert!(outcome.error.is_none() && outcome.result.is_none());
    assert_eq!(server.requests().len(), 0);
}

#[test]
fn an_agent_says_whose_test_it_is_busy_with() {
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    let busy_with = || {
        let info = agent.leader.get(format!("{}/info", agent.url)).send();
        let info: NodeDescription = info.unwrap().json().unwrap();
        info.busy_with
    };
    assert_eq!(busy_with(), None);
    assert_eq!(agent.prepare("t", LONG, &config(&server, 60)), None);
    assert_eq!(busy_with(), Some(test_ref("t")));
    assert_eq!(agent.about("stop", "t"), None);
    agent.result("t");
    assert_eq!(busy_with(), None);
}

/// Both are needed: the rate controller sees the warmup, the result does not
/// contain it.
#[test]
fn reports_tell_the_warmup_apart() {
    let _alone = alone();
    let (agent, server) = (start_agent(), recording::http());
    let test = TestConfig {
        warmup: Some(Duration::from_secs(2)),
        ..config(&server, 5)
    };
    assert_eq!(agent.prepare("t", LONG, &test), None);
    agent.await_phase("t", TestPhase::Ready);
    assert_eq!(agent.rate("start", "t", 1, 50.0), None);
    let deadline = Instant::now() + Duration::from_secs(10);
    let window = loop {
        assert!(Instant::now() < deadline);
        match agent.report("t").window {
            Some(window) if window.measured.requests > 50 => break window,
            Some(window) if window.measured.requests == 0 => {
                assert_eq!(window.warmup.as_ref(), Some(&window.histograms));
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let warmup = window.warmup.unwrap();
    assert!((95..=105).contains(&warmup.response_time.len()));
    let measured = window.histograms.since(&warmup).unwrap();
    assert_eq!(measured.response_time.len(), window.measured.requests);
    assert_eq!(measured.service_time.len(), window.measured.requests);
    assert_eq!(
        window.histograms.response_time.len(),
        window.totals.requests
    );
}
