//! Closed connections must not keep their sockets while a test runs.
//!
//! In a binary of its own because it counts the open files of the process.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use netanvil_runner::{run, Hooks};
use netanvil_test_servers::recording;
use netanvil_types::{
    ConnectionConfig, ConnectionPolicy, HttpProtocolConfig, ProtocolConfig, RateConfig, TestConfig,
};

fn open_files() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

#[test]
fn closed_connections_do_not_pile_up_during_a_test() {
    // The server is part of this process: its sockets count as well, and close
    // after ours.
    let server = recording::http();
    let before = open_files();
    let last = Rc::new(Cell::new(0));
    let seen = last.clone();
    let config = TestConfig {
        targets: vec![format!("http://{}/", server.addr)],
        duration: Duration::from_secs(2),
        rate: RateConfig::Static { rps: 200.0 },
        cores: 1,
        control_interval: Duration::from_secs(1),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            connections: ConnectionConfig {
                connection_policy: ConnectionPolicy::AlwaysNew,
                ..Default::default()
            },
            ..Default::default()
        }),
        ..Default::default()
    };
    let hooks = Hooks::new().on_progress(move |_| seen.set(open_files()));
    let result = run(config, hooks).unwrap();
    assert!(result.total_requests > 200, "{}", result.total_requests);
    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
    // The runtime needs a few of its own; the rest is room for a slow server.
    let last = last.get();
    assert!(
        last > 0 && last < before + 60,
        "{before} files before, {last} at the end of the test"
    );
}
