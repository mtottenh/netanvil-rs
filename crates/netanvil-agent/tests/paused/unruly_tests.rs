//! What an agent does with tests that do not do what a test should.

use std::sync::Arc;
use std::time::Duration;

use netanvil_agent::testing::{Script, Stage, Told};
use netanvil_agent::AgentServer;
use netanvil_certs::testing;
use netanvil_proto::cluster::*;
use netanvil_serve::{ClientTls, Kind};
use netanvil_types::{Counts, FailureKind, Placement, RateConfig, TestConfig};
use serde::Serialize;
use serde_json::Value;

use crate::agent::PausedAgent;

struct Agent {
    agent: PausedAgent,
    leader: Arc<dyn ClientTls>,
}

fn start_agent(script: Script) -> Agent {
    let access = testing::access(Kind::Agent);
    let server = AgentServer::new("127.0.0.1:0", 1, None, access).unwrap();
    Agent {
        agent: PausedAgent::start(server, script),
        leader: testing::client(Kind::Leader, Kind::Agent),
    }
}

fn test_ref(id: &str) -> TestRef {
    TestRef {
        test_id: id.into(),
        leader_id: "leader".into(),
    }
}

impl Agent {
    fn send(&self, path: &str, body: &impl Serialize) -> (u16, Value) {
        self.agent.send(&*self.leader, "POST", path, body)
    }

    /// The status of the answer to a command of the leader.
    fn command(&self, command: &str, body: &impl Serialize) -> u16 {
        self.send(&format!("/cluster/{command}"), body).0
    }

    fn prepare(&self, id: &str, lease: Duration) -> u16 {
        let config = config();
        let request = PrepareRequest {
            protocol_version: PROTOCOL_VERSION,
            release: RELEASE.into(),
            test: test_ref(id),
            lease_ms: lease.as_millis() as u64,
            planned_load: config.planned_load(),
            config,
        };
        self.command("prepare", &request)
    }

    /// Start a prepared test alone, at the rate of [`config`].
    fn start(&self, id: &str) -> u16 {
        let rate = RateRequest {
            test: test_ref(id),
            seq: 1,
            rps: 10.0,
            max_requests: None,
            heard_ms: 0,
        };
        let placement = Placement::alone(1);
        self.command("start", &StartRequest { rate, placement })
    }

    /// Asked by a leader that has received no report before, so that asking
    /// does not renew the lease.
    fn report(&self, id: &str) -> TestReport {
        let request = ReportRequest {
            test: test_ref(id),
            heard_ms: 0,
            details: None,
        };
        let (status, body) = self.send("/cluster/report", &request);
        assert_eq!(status, 200, "{body}");
        serde_json::from_value(body).unwrap()
    }

    fn is_idle(&self) -> bool {
        self.agent.get(&*self.leader, "/info").1["state"] == "Idle"
    }
}

const LONG: Duration = Duration::from_secs(60);

/// Ten requests per second for three seconds.
fn config() -> TestConfig {
    TestConfig {
        targets: vec!["http://127.0.0.1:9/".into()],
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 10.0 },
        cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

#[test]
fn a_test_that_panics_has_failed_and_frees_the_agent() {
    let agent = start_agent(Script {
        panics_with: Some("a mistake".into()),
        ..Default::default()
    });
    let panicked = "the test panicked: a mistake";
    assert_eq!(agent.prepare("t", LONG), 200);
    let report = agent.report("t");
    assert_eq!(report.phase, TestPhase::Finished);
    assert_eq!(report.error.as_deref(), Some(panicked));
    assert!(!report.invalid);
    assert!(agent.is_idle());

    // Whoever starts one by hand waits for it, and is told.
    let (status, body) = agent.send("/test/start", &config());
    assert_eq!((status, body["error"].as_str()), (500, Some(panicked)));
    assert!(agent.is_idle());
    let stages = agent.agent.runner.tests();
    let stages = stages.iter().map(|test| test.stage);
    assert_eq!(stages.collect::<Vec<_>>(), [Stage::Ended; 2]);
}

/// Nothing else would end it: the leader waits for the agent, and whoever
/// started it by hand may be gone.
#[test]
fn a_test_that_never_gets_ready_ends_with_its_lease() {
    let agent = start_agent(Script {
        prepares_for: None,
        ..Default::default()
    });
    assert_eq!(agent.prepare("t", Duration::from_millis(1500)), 200);
    agent.agent.sleep(Duration::from_millis(1499));
    assert_eq!(agent.report("t").phase, TestPhase::Preparing);
    assert!(!agent.is_idle());
    agent.agent.sleep(Duration::from_millis(1));
    let report = agent.report("t");
    assert_eq!(report.phase, TestPhase::Finished);
    let error = "no contact with the leader for 1.5s";
    assert_eq!(report.error.as_deref(), Some(error));
    assert!(agent.is_idle());
    assert_eq!(agent.agent.runner.latest().stage, Stage::Preparing);
}

/// The agent does not say that a test has stopped which goes on.
#[test]
fn a_test_that_ignores_a_stop_keeps_its_agent_until_it_ends() {
    let agent = start_agent(Script {
        ignores_stop: true,
        ..Default::default()
    });
    assert_eq!(agent.prepare("t", LONG), 200);
    assert_eq!(agent.start("t"), 200);
    agent.agent.sleep(Duration::from_secs(1));
    for now in [false, true] {
        let stop = StopRequest {
            test: test_ref("t"),
            now,
            load_ended: false,
        };
        assert_eq!(agent.command("stop", &stop), 200);
        assert_eq!(agent.report("t").phase, TestPhase::Running);
        assert!(!agent.is_idle());
    }
    agent.agent.sleep(Duration::from_millis(1999));
    assert_eq!(agent.report("t").phase, TestPhase::Running);
    agent.agent.sleep(Duration::from_millis(1));
    let report = agent.report("t");
    assert_eq!((report.phase, report.error), (TestPhase::Finished, None));
    assert!(agent.is_idle());
    let test = agent.agent.runner.latest();
    // Whoever asks not to wait for the answers also asks to stop.
    let told = [Told::Rate(10.0), Told::Stop, Told::Stop, Told::StopNow];
    assert_eq!(test.told, told);
    assert_eq!(test.sent, 30);
}

/// The agent reports the requests that could not be generated while the test
/// runs, and the test fails when it ends without any other.
#[test]
fn a_test_that_generates_nothing_says_so_and_fails_at_its_end() {
    let agent = start_agent(Script {
        generator_fails_with: Some("no idea".into()),
        ..Default::default()
    });
    assert_eq!(agent.prepare("t", LONG), 200);
    assert_eq!(agent.start("t"), 200);
    agent.agent.sleep(Duration::from_secs(1));
    let report = agent.report("t");
    assert_eq!((report.phase, report.error), (TestPhase::Running, None));
    let window = report.window.unwrap();
    let counts = Counts {
        generator_errors: 10,
        ..Default::default()
    };
    assert_eq!(window.measured, counts);
    // The first request is due when the test starts.
    let first = window.first_errors.iter().collect::<Vec<_>>();
    assert_eq!(first, [(FailureKind::GeneratorError, 0.0, "no idea")]);

    agent.agent.sleep(Duration::from_millis(1999));
    assert_eq!(agent.report("t").phase, TestPhase::Running);
    agent.agent.sleep(Duration::from_millis(1));
    let report = agent.report("t");
    let failed = "engine failure: no request was sent: the generator failed all 30 times";
    assert_eq!(report.phase, TestPhase::Finished);
    assert_eq!(report.error.as_deref(), Some(failed));
    assert!(!report.invalid);
    assert!(agent.is_idle());
    let test = agent.agent.runner.latest();
    assert_eq!((test.stage, test.sent), (Stage::Ended, 0));
}
