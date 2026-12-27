//! The agent's side of the protocol between a leader and its agents.

use std::cell::Cell;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_certs::testing;
use netanvil_proto::cluster::*;
use netanvil_proto::log::{Level, Log};
use netanvil_proto::watch::{Kind as Failure, Role, Thread};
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
    // Who looks at the threads is less important than everything else. On a busy
    // machine, what it sees first may not be the first interval of the test, so
    // that it does not know what was sent, or may be too short for the kernel to
    // have counted any work. A later answer knows both.
    let deadline = Instant::now() + Duration::from_secs(60);
    let ([timer, worker], window) = loop {
        std::thread::sleep(Duration::from_millis(500));
        let report = agent.report_with("t", Some(question.clone()));
        let details = report.details.unwrap();
        assert_eq!(details.lines, []);
        if let Ok(threads) = <[Thread; 2]>::try_from(details.threads) {
            let figures = &threads[1].figures;
            let has_work = threads[1].time.is_some_and(|time| time.works > 0.0);
            if figures.sent.is_some() && has_work {
                break (
                    threads,
                    report.window.expect("the window that they go with"),
                );
            }
        }
        assert!(Instant::now() < deadline, "not enough about its threads");
    };
    assert_eq!((timer.role, worker.role), (Role::Timer, Role::Worker(0)));
    assert_eq!(worker.figures.asked, Some(200.0));
    assert!(worker.figures.sent.unwrap() > 0.0);
    assert_eq!(worker.figures.failed(Failure::Rejected).unwrap().total, 0);
    // The kernel has been asked as well.
    let time = worker.time.unwrap();
    assert!(time.waits < 1.0, "{time:?}");
    assert!(!worker.cpus.unwrap().is_empty());
    assert!(worker.others.is_some());

    let load = window.load.unwrap();
    assert!((load.due - 200.0 * load.secs).abs() < 1.0, "{load:?}");
    assert!(load.secs <= window.elapsed_secs && load.secs > window.elapsed_secs - 1.0);
    assert_eq!(agent.about("stop", "t"), None);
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
