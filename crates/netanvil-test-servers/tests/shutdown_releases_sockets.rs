//! A stopped server leaves no socket behind.
//!
//! One test only, because it counts the sockets of the whole process.

use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;

use netanvil_test_servers::dns::start_dns_echo_with_config;
use netanvil_test_servers::protocol::{
    HEADER_MIN, MODE_BIDIR, MODE_RR, MODE_SINK, MODE_SOURCE, VERSION_V2,
};
use netanvil_test_servers::udp::start_udp_echo_with_config;
use netanvil_test_servers::ServerConfig;

/// A DNS query for `.`, which the echo server answers.
const DNS_QUERY: [u8; 17] = [0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1];

fn header(mode: u8) -> Vec<u8> {
    let mut header = vec![VERSION_V2, HEADER_MIN as u8, mode, 0, 0, 0];
    header.extend_from_slice(&64u32.to_be_bytes());
    header
}

fn open_sockets() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
        .filter(|target| target.to_string_lossy().starts_with("socket:"))
        .count()
}

/// Send each datagram from a client of its own, and wait for the answers that
/// are due, so that the server has set up its sessions.
fn talk(server: SocketAddr, datagrams: &[(Vec<u8>, bool)]) {
    for (datagram, answered) in datagrams {
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.connect(server).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.send(datagram).unwrap();
        if *answered {
            client.recv(&mut [0; 128]).unwrap();
        }
    }
    // For the sessions that do not answer the first datagram.
    std::thread::sleep(Duration::from_millis(100));
}

fn assert_released(port: SocketAddr, before: usize, what: &str) {
    // Fails while any socket of the server still holds the port.
    if let Err(error) = UdpSocket::bind(port) {
        panic!("{what}: cannot bind {port} again: {error}");
    }
    assert_eq!(open_sockets(), before, "{what}: sockets left open");
}

#[test]
fn stopping_a_server_closes_its_sockets() {
    let udp_sessions = [
        (b"echo".to_vec(), true),
        (header(MODE_RR), true),
        (header(MODE_SINK), false),
        (header(MODE_SOURCE), false),
        (header(MODE_BIDIR), false),
    ];
    let before = open_sockets();

    for (what, idle_timeout, sessions) in [
        ("unconnected UDP", 0, &udp_sessions[..2]),
        ("connected UDP", 30, &udp_sessions[..]),
    ] {
        for _ in 0..3 {
            let server = start_udp_echo_with_config(ServerConfig {
                udp_idle_timeout_secs: idle_timeout,
                ..ServerConfig::udp_default()
            });
            let addr = server.addr;
            talk(addr, sessions);
            drop(server);
            assert_released(addr, before, what);
        }
    }

    for (what, idle_timeout) in [("unconnected DNS", 0), ("connected DNS", 30)] {
        for _ in 0..3 {
            let server = start_dns_echo_with_config(ServerConfig {
                udp_idle_timeout_secs: idle_timeout,
                ..ServerConfig::udp_default()
            });
            let addr = server.addr;
            talk(addr, &[(DNS_QUERY.to_vec(), true)]);
            drop(server);
            assert_released(addr, before, what);
        }
    }
}
