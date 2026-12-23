//! Distributed behavioral tests for TCP/UDP protocol integration.
//!
//! Spins up in-process agents + a TCP/UDP test server, then runs a
//! DistributedCoordinator to verify end-to-end distributed protocol testing.

use std::time::Duration;

use netanvil_agent::AgentServer;
use netanvil_distributed::{DistributedCoordinator, DistributedTestResult, HttpNodeClient};
use netanvil_proto::cluster::TestRef;
use netanvil_types::{
    ConnectionConfig, ProtocolConfig, RateConfig, TcpProtocolConfig, TcpTestMode, TestConfig,
    UdpProtocolConfig,
};

/// Start an agent on a free port and return its address. It serves until the
/// process exits.
fn start_agent() -> String {
    let server = AgentServer::new("127.0.0.1:0", 1, None).expect("start agent");
    let addr = server.local_addr().unwrap().to_string();
    std::thread::spawn(move || server.run());
    addr
}

/// Run a test on these agents.
fn run(agents: Vec<String>, config: TestConfig) -> DistributedTestResult {
    let test = TestRef {
        test_id: "test".into(),
        leader_id: "leader".into(),
    };
    let client = HttpNodeClient::new(None, None).unwrap();
    let mut coordinator = DistributedCoordinator::new(client, agents, config, test);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let result = rt.block_on(coordinator.run()).unwrap();
    assert_eq!(result.error, None);
    result
}

fn make_tcp_test_config(
    tcp_addr: std::net::SocketAddr,
    rps: f64,
    duration_secs: u64,
) -> TestConfig {
    TestConfig {
        targets: vec![format!("tcp://{}", tcp_addr)],
        duration: Duration::from_secs(duration_secs),
        rate: RateConfig::Static { rps },
        num_cores: 1,
        error_status_threshold: 0,
        connections: ConnectionConfig {
            request_timeout: Duration::from_secs(10),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        protocol: Some(ProtocolConfig::Tcp(TcpProtocolConfig {
            mode: TcpTestMode::RR,
            payload: b"PING".to_vec(),
            request_size: netanvil_types::ValueDistribution::Fixed(4),
            response_size: netanvil_types::ValueDistribution::Fixed(4),
            ..Default::default()
        })),
        ..Default::default()
    }
}

#[test]
fn distributed_tcp_test_with_two_agents() {
    let tcp_server = netanvil_test_servers::tcp::start_tcp_echo();

    let agent1 = start_agent();
    let agent2 = start_agent();

    let config = make_tcp_test_config(tcp_server.addr, 100.0, 8);

    let result = run(vec![agent1, agent2], config);

    let total = result.counts.requests;
    let duration_secs = result.duration.as_secs_f64();

    eprintln!("Distributed TCP test: {total} requests in {duration_secs:.1}s");
    for node in &result.nodes {
        let (id, m) = (&node.id, &node.result);
        eprintln!(
            "  {id}: {} requests, {:.1} RPS",
            m.counts.requests,
            m.counts.requests as f64 / m.duration_secs
        );
    }

    // Should have generated requests (100 RPS for 3s = ~300 expected)
    assert!(
        total > 50,
        "expected >50 requests across 2 agents, got {total}"
    );

    // Both agents should have contributed
    assert!(
        result.nodes.len() == 2,
        "expected metrics from 2 nodes, got {}",
        result.nodes.len()
    );

    for node in &result.nodes {
        let (id, m) = (&node.id, &node.result);
        assert!(
            m.counts.requests > 0,
            "node {id} should have contributed TCP requests, got {}",
            m.counts.requests
        );
    }
}

#[test]
fn distributed_udp_test_with_two_agents() {
    let udp_server = netanvil_test_servers::udp::start_udp_echo();

    let agent1 = start_agent();
    let agent2 = start_agent();

    std::thread::sleep(Duration::from_millis(500));

    let config = TestConfig {
        targets: vec![format!("udp://{}", udp_server.addr)],
        duration: Duration::from_secs(8),
        rate: RateConfig::Static { rps: 80.0 },
        num_cores: 1,
        error_status_threshold: 0,
        connections: ConnectionConfig {
            request_timeout: Duration::from_secs(10),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        protocol: Some(ProtocolConfig::Udp(UdpProtocolConfig {
            payload: b"HELLO".to_vec(),
            expect_response: true,
        })),
        ..Default::default()
    };

    let result = run(vec![agent1, agent2], config);

    let total = result.counts.requests;
    eprintln!(
        "Distributed UDP test: {total} requests in {:.1}s",
        result.duration.as_secs_f64()
    );

    assert!(
        total > 20,
        "expected >20 UDP requests across 2 agents, got {total}"
    );

    let counts = result.counts;
    assert!(counts.packets_sent >= total, "{counts:?}");
    assert!(counts.packets_received > 0, "{counts:?}");
    let by_node = result.nodes.iter().map(|n| n.result.counts.packets_sent);
    assert_eq!(by_node.sum::<u64>(), counts.packets_sent);

    assert!(
        result.nodes.len() == 2,
        "expected metrics from 2 nodes, got {}",
        result.nodes.len()
    );

    for node in &result.nodes {
        let (id, m) = (&node.id, &node.result);
        assert!(
            m.counts.requests > 0,
            "node {id} should have contributed UDP requests, got {}",
            m.counts.requests
        );
    }
}

#[test]
fn distributed_tcp_test_completes_within_duration() {
    let tcp_server = netanvil_test_servers::tcp::start_tcp_echo();

    let agent = start_agent();

    let config = make_tcp_test_config(tcp_server.addr, 50.0, 3);

    let before = std::time::Instant::now();
    let result = run(vec![agent], config);
    let elapsed = before.elapsed();

    // Should complete in roughly 3 seconds (not much longer)
    assert!(
        elapsed < Duration::from_secs(10),
        "distributed TCP test should complete within duration, took {:?}",
        elapsed
    );

    assert!(
        result.counts.requests > 0,
        "should have generated TCP requests, got {}",
        result.counts.requests
    );
}
