//! The connection policy of an HTTP test decides how many connections the server
//! sees.

use std::time::Duration;

use netanvil_runner::{run, Hooks};
use netanvil_test_servers::recording;
use netanvil_types::{
    ConnectionConfig, ConnectionPolicy, HttpProtocolConfig, ProtocolConfig, RateConfig, TestConfig,
};

/// The numbers of requests and of connections in a test with this policy.
fn requests_and_connections(connection_policy: ConnectionPolicy) -> (usize, usize) {
    let server = recording::http();
    let config = TestConfig {
        targets: vec![format!("http://{}/", server.addr)],
        duration: Duration::from_secs(1),
        rate: RateConfig::Static { rps: 100.0 },
        cores: 1,
        timeout: Some(Duration::from_secs(10)),
        control_interval: Duration::from_secs(1),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            connections: ConnectionConfig {
                connection_policy,
                // A slow machine sends requests at the same time, which would need
                // more connections than the policy.
                max_connections: Some(1),
                ..Default::default()
            },
            ..Default::default()
        }),
        ..Default::default()
    };
    let result = run(config, Hooks::new()).unwrap();
    assert_eq!(result.total_errors, 0);
    let requests = result.total_requests as usize;
    assert!(requests > 50, "{requests}");
    (requests, server.connections())
}

#[test]
fn always_new_policy_creates_many_connections() {
    let (requests, connections) = requests_and_connections(ConnectionPolicy::AlwaysNew);
    assert_eq!(connections, requests);
}

#[test]
fn keepalive_policy_reuses_connections() {
    let (_, connections) = requests_and_connections(ConnectionPolicy::KeepAlive);
    assert_eq!(connections, 1);
}

#[test]
fn mixed_policy_produces_both_new_and_reused_connections() {
    let (requests, connections) = requests_and_connections(ConnectionPolicy::Mixed {
        persistent_ratio: 0.5,
        connection_lifetime: None,
    });
    // Half of them on average. About 100 random choices are never that far off.
    let expected = requests / 5..=requests * 4 / 5;
    assert!(
        expected.contains(&connections),
        "{connections} of {requests}"
    );
}
