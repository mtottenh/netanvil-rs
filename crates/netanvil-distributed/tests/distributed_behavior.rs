//! Distributed behavioral tests.
//!
//! Spins up in-process agents + a target server, then runs a
//! DistributedCoordinator to verify end-to-end distributed load testing.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use netanvil_agent::AgentServer;
use netanvil_certs::testing;
use netanvil_distributed::{
    DistributedCoordinator, DistributedTestResult, HttpNodeClient, NodeClient,
};
use netanvil_proto::cluster::TestRef;
use netanvil_serve::Kind;
use netanvil_types::{ConnectionConfig, DnsProtocolConfig, ProtocolConfig, RateConfig, TestConfig};

fn start_target_server() -> (SocketAddr, Arc<AtomicU64>) {
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let count = Arc::new(AtomicU64::new(0));
    let server_count = count.clone();

    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            use axum::extract::State;
            use axum::routing::get;

            let app = axum::Router::new()
                .route(
                    "/",
                    get(|State(c): State<Arc<AtomicU64>>| async move {
                        c.fetch_add(1, Ordering::Relaxed);
                        "OK"
                    }),
                )
                .with_state(server_count);

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            addr_tx.send(addr).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });

    let addr = addr_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    (addr, count)
}

/// Start an agent on a free port and return its address. It serves until the
/// process exits.
fn start_agent() -> String {
    let access = testing::access(Kind::Agent);
    let server = AgentServer::new("127.0.0.1:0", 1, None, access).expect("start agent");
    let addr = server.local_addr().unwrap().to_string();
    std::thread::spawn(move || server.run());
    addr
}

/// How the leader reaches them.
fn new_client() -> HttpNodeClient {
    HttpNodeClient::new(Some(testing::client(Kind::Leader, Kind::Agent)), None).unwrap()
}

/// Run a test on these agents.
fn run(agents: Vec<String>, config: TestConfig) -> DistributedTestResult {
    let test = TestRef {
        test_id: "test".into(),
        leader_id: "leader".into(),
    };
    let client = new_client();
    let mut coordinator = DistributedCoordinator::new(client, agents, config, test);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let result = rt.block_on(coordinator.run()).unwrap();
    assert_eq!(result.error, None);
    result
}

fn make_test_config(target_addr: SocketAddr, rps: f64, duration_secs: u64) -> TestConfig {
    TestConfig {
        targets: vec![format!("http://{}/", target_addr)],
        duration: Duration::from_secs(duration_secs),
        rate: RateConfig::Static { rps },
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

#[test]
fn distributed_test_with_two_agents() {
    // Start target server
    let (target_addr, server_count) = start_target_server();

    let agent1 = start_agent();
    let agent2 = start_agent();

    // Build config — duration must be long enough for agents to start generating
    // requests and for the distributed coordinator to fetch metrics (control_interval=1s).
    let config = make_test_config(target_addr, 200.0, 8);

    // Build distributed coordinator
    let result = run(vec![agent1, agent2], config);

    // Verify results
    let total = result.counts.requests;
    let duration_secs = result.duration.as_secs_f64();

    eprintln!("Distributed test: {total} requests in {duration_secs:.1}s");
    for node in &result.nodes {
        let (id, m) = (&node.id, &node.result);
        eprintln!(
            "  {id}: {} requests, {:.1} RPS",
            m.counts.requests,
            m.counts.requests as f64 / m.duration_secs
        );
    }

    // Should have generated a reasonable number of requests
    // 200 RPS for 8 seconds = ~1600 expected
    assert!(
        total > 300,
        "expected >300 requests across 2 agents, got {total}"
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
            m.counts.requests > 50,
            "node {id} should have contributed requests, got {}",
            m.counts.requests
        );
    }

    // Server should have seen the requests
    let server_total = server_count.load(Ordering::Relaxed);
    assert!(
        server_total > 300,
        "server should have received >300 requests, got {server_total}"
    );
}

/// The run ends when its time is up, and leaves no agent busy.
#[test]
fn distributed_stop_terminates_all_agents() {
    let (target_addr, _server_count) = start_target_server();

    let agent = start_agent();

    let config = make_test_config(target_addr, 100.0, 8);

    let (done, result) = std::sync::mpsc::channel();
    let agents = vec![agent.clone()];
    std::thread::spawn(move || {
        // Nobody listens any more if the run took too long.
        let _ = done.send(run(agents, config));
    });
    // Ample even for a busy machine. What ran too long shows in the count.
    let result = result
        .recv_timeout(Duration::from_secs(120))
        .expect("the run did not end");

    // 100 requests a second for 8 seconds: one that went on would send more.
    let requests = result.counts.requests;
    assert!((101..=802).contains(&requests), "{requests} requests");

    let client = new_client();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let description = rt.block_on(client.describe(&agent)).unwrap();
    assert_eq!(description.busy_with, None);
}

#[test]
fn distributed_dns_test_with_two_agents() {
    // Start DNS echo server
    let dns_server = netanvil_test_servers::dns::start_dns_echo();

    // Start two agents
    let agent1 = start_agent();
    let agent2 = start_agent();

    // Build DNS test config
    let config = TestConfig {
        targets: vec![format!("dns://{}", dns_server.addr)],
        duration: Duration::from_secs(8),
        rate: RateConfig::Static { rps: 200.0 },
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        error_status_threshold: 0,
        protocol: Some(ProtocolConfig::Dns(DnsProtocolConfig {
            domains: vec!["example.com".into(), "test.com".into(), "foo.bar".into()],
            ..Default::default()
        })),
        ..Default::default()
    };

    let result = run(vec![agent1, agent2], config);

    eprintln!(
        "Distributed DNS test: {} requests in {:.1}s",
        result.counts.requests,
        result.duration.as_secs_f64()
    );
    for node in &result.nodes {
        let (id, m) = (&node.id, &node.result);
        eprintln!(
            "  {id}: {} requests, {:.1} RPS",
            m.counts.requests,
            m.counts.requests as f64 / m.duration_secs
        );
    }

    // Should have generated a reasonable number of DNS queries
    assert!(
        result.counts.requests > 200,
        "expected >200 DNS requests across 2 agents, got {}",
        result.counts.requests
    );

    // Both agents should have contributed
    assert_eq!(
        result.nodes.len(),
        2,
        "expected metrics from 2 nodes, got {}",
        result.nodes.len()
    );

    for node in &result.nodes {
        let (id, m) = (&node.id, &node.result);
        assert!(
            m.counts.requests > 30,
            "node {id} should have contributed DNS requests, got {}",
            m.counts.requests
        );
    }
}
