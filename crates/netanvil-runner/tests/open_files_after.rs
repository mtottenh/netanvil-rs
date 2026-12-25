//! A finished test must leave no sockets, rings or event files behind; an
//! agent runs many tests in one process.
//!
//! In a binary of its own because it counts the open files of the process.

use std::time::{Duration, Instant};

use netanvil_runner::{run, Hooks};
use netanvil_test_servers::recording;
use netanvil_types::{
    ConnectionConfig, ConnectionPolicy, HttpProtocolConfig, ProtocolConfig, RateConfig, TestConfig,
};

fn open_files() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

#[test]
fn finished_http_tests_leave_no_open_files() {
    // The server is part of this process: its sockets close after ours.
    let server = recording::http();
    let run = |connection_policy| {
        let config = TestConfig {
            targets: vec![format!("http://{}/", server.addr)],
            duration: Duration::from_millis(500),
            rate: RateConfig::Static { rps: 100.0 },
            cores: 2,
            control_interval: Duration::from_secs(1),
            protocol: ProtocolConfig::Http(HttpProtocolConfig {
                connections: ConnectionConfig {
                    connection_policy,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        let result = run(config, Hooks::default()).unwrap();
        assert!(result.total_requests > 10);
        assert_eq!(result.total_errors, 0, "{:?}", result.counts);
    };
    // Whatever is only created once.
    run(ConnectionPolicy::KeepAlive);
    std::thread::sleep(Duration::from_millis(300));
    let before = open_files();
    for policy in [
        ConnectionPolicy::KeepAlive,
        ConnectionPolicy::AlwaysNew,
        ConnectionPolicy::NoReuse,
    ] {
        run(policy.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while open_files() > before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let after = open_files();
        assert!(
            after <= before,
            "{policy:?}: {before} files before, {after} after"
        );
    }
}
