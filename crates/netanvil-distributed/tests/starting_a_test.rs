//! How the leader brings a test up on its agents, and what happens when an
//! agent does not take part.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_distributed::{
    LeaderMetricsState, QueueConfig, ResultStore, TestId, TestInfo, TestQueue, TestSpec, TestStatus,
};
use netanvil_test_servers::recording::{self, Recording};
use netanvil_types::{RateConfig, TestConfig};

/// Start an agent that says it has `cores` cores and return its address.
fn start_agent(cores: usize) -> String {
    let server = AgentServer::new("127.0.0.1:0", cores, None).unwrap();
    let addr = server.local_addr().unwrap().to_string();
    std::thread::spawn(move || server.run());
    addr
}

/// Run the scheduler of a leader that uses these agents.
fn start_leader(agents: &[&str]) -> TestQueue {
    let dir = tempfile::tempdir().unwrap();
    let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
    let scheduler = queue.clone();
    let config = QueueConfig {
        workers: agents.iter().map(|a| a.to_string()).collect(),
        tls: None,
        external_metrics_url: None,
        external_metrics_field: None,
        agents: Arc::new(Mutex::new(Vec::new())),
        leader_metrics: LeaderMetricsState::new(),
    };
    std::thread::spawn(move || {
        let _keep = dir;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(scheduler.run_scheduler(config));
    });
    queue
}

fn wait_for(queue: &TestQueue, id: &TestId) -> TestInfo {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let info = queue.get_info(id).unwrap();
        if matches!(info.status, TestStatus::Completed | TestStatus::Failed) {
            return info;
        }
        assert!(Instant::now() < deadline, "the test does not end");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn config(server: &Recording, rate: RateConfig) -> TestConfig {
    TestConfig {
        targets: vec![format!("http://{}/", server.addr)],
        duration: Duration::from_secs(5),
        rate,
        num_cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

fn steps(steps: &[(u64, f64)]) -> RateConfig {
    RateConfig::Step {
        steps: steps
            .iter()
            .map(|&(at, rps)| (Duration::from_secs(at), rps))
            .collect(),
    }
}

fn state_of(agent: &str) -> String {
    let url = format!("http://{agent}/info");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let info: serde_json::Value = rt
        .block_on(async { reqwest::get(url).await?.json().await })
        .unwrap();
    info["state"].as_str().unwrap().to_lowercase()
}

#[test]
fn a_test_can_begin_with_a_pause() {
    let server = recording::http();
    let (a, b) = (start_agent(1), start_agent(1));
    let leader = start_leader(&[&a, &b]);
    let rate = steps(&[(0, 0.0), (2, 40.0)]);
    let id = leader
        .enqueue_config(config(&server, rate), "pause".into())
        .unwrap();
    let info = wait_for(&leader, &id);
    assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
    let result = leader.get_result(&id).unwrap();
    assert!(result.total_requests > 0);
    for node in &result.nodes {
        assert!(node.total_requests > 0, "{} sent nothing", node.node_id);
    }
    assert!(!server.requests().is_empty());
}

/// The second agent's share is far below the lowest rate that can be
/// scheduled.
#[test]
fn an_agent_with_a_tiny_share_takes_part() {
    let server = recording::http();
    let (big, small) = (start_agent(1_000_000_000), start_agent(1));
    let leader = start_leader(&[&big, &small]);
    let rate = RateConfig::Static { rps: 10.0 };
    let id = leader
        .enqueue_config(config(&server, rate), "share".into())
        .unwrap();
    let info = wait_for(&leader, &id);
    assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
    let result = leader.get_result(&id).unwrap();
    let mut sent: Vec<u64> = result.nodes.iter().map(|n| n.total_requests).collect();
    sent.sort();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], 0);
    assert!(sent[1] > 0);
}

#[test]
fn a_test_that_every_agent_rejects_has_failed() {
    let (a, b) = (start_agent(1), start_agent(1));
    let leader = start_leader(&[&a, &b]);
    let spec: TestSpec = serde_json::from_str(
        r#"{"targets": ["udp://no-such-host.invalid:80"], "duration": "5s",
            "rate": {"type": "Static", "rps": 10},
            "protocol": {"type": "Udp", "payload_hex": "00", "expect_response": true}}"#,
    )
    .unwrap();
    let id = leader.enqueue(spec).unwrap();
    let info = wait_for(&leader, &id);
    assert_eq!(info.status, TestStatus::Failed);
    let error = info.error.unwrap();
    for expected in [&a, &b, "no-such-host.invalid"] {
        let port_or_text = expected.rsplit(':').next().unwrap();
        assert!(error.contains(port_or_text), "{error:?} vs {expected:?}");
    }
    assert!(leader.get_result(&id).is_none());
    // What a daemon still knows after a restart.
    let stored = leader.get_entry(&id).unwrap();
    assert_eq!(stored.info.error, Some(error));
    assert!(stored.result.is_none());
}

#[test]
fn a_test_that_one_agent_rejects_is_stopped_on_the_others() {
    let server = recording::http();
    let (free, busy) = (start_agent(1), start_agent(1));
    let own_test = TestConfig {
        duration: Duration::from_secs(300),
        ..config(&recording::http(), RateConfig::Static { rps: 1.0 })
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let start = reqwest::Client::new()
        .post(format!("http://{busy}/test/start"))
        .json(&own_test);
    assert!(rt.block_on(start.send()).unwrap().status().is_success());

    let leader = start_leader(&[&free, &busy]);
    let long = TestConfig {
        duration: Duration::from_secs(300),
        ..config(&server, RateConfig::Static { rps: 10.0 })
    };
    let id = leader.enqueue_config(long, "one busy".into()).unwrap();
    let info = wait_for(&leader, &id);
    assert_eq!(info.status, TestStatus::Failed);
    let error = info.error.unwrap();
    assert!(error.contains("1 of 2 agents"), "{error}");
    assert!(error.contains("already running"), "{error}");
    assert!(error.contains(busy.rsplit(':').next().unwrap()), "{error}");

    let deadline = Instant::now() + Duration::from_secs(30);
    while state_of(&free) != "idle" {
        assert!(Instant::now() < deadline, "the free agent keeps running");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(state_of(&busy), "running", "its own test goes on");
}

#[test]
fn a_test_without_agents_has_failed() {
    let server = recording::http();
    let leader = start_leader(&[]);
    let id = leader
        .enqueue_config(config(&server, RateConfig::Static { rps: 1.0 }), "".into())
        .unwrap();
    let info = wait_for(&leader, &id);
    assert_eq!(info.status, TestStatus::Failed);
    assert!(info.error.unwrap().contains("no agent"));
}
