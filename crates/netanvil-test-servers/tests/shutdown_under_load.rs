//! Stopping a server while connected clients are using it.
//!
//! The per-client tasks can still run after the server loop has returned, so
//! they must own everything they use. A violation shows up as a crash, or
//! reliably under valgrind.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use netanvil_test_servers::dns::start_dns_echo_with_config;
use netanvil_test_servers::protocol::{
    HEADER_MIN, MODE_BIDIR, MODE_RR, MODE_SINK, MODE_SOURCE, VERSION_V2,
};
use netanvil_test_servers::udp::start_udp_echo_with_config;
use netanvil_test_servers::{ServerConfig, TestServer};

const CLIENTS_PER_MODE: usize = 6;

fn header(mode: u8) -> Vec<u8> {
    let mut header = vec![VERSION_V2, HEADER_MIN as u8, mode, 0, 0, 0];
    header.extend_from_slice(&64u32.to_be_bytes());
    header
}

/// A DNS query for `.`, which the echo server answers.
const DNS_QUERY: [u8; 17] = [0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1];

/// Open one client per datagram in `first`, then keep all of them sending that
/// datagram while `stop_server` runs.
fn stop_while_sending(target: SocketAddr, first: &[Vec<u8>], stop_server: impl FnOnce()) {
    let clients: Vec<(UdpSocket, &[u8])> = first
        .iter()
        .map(|datagram| {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            socket.connect(target).unwrap();
            socket.set_nonblocking(true).unwrap();
            socket.send(datagram).unwrap();
            (socket, datagram.as_slice())
        })
        .collect();

    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                for (socket, datagram) in &clients {
                    // Errors are expected once the server is gone.
                    let _ = socket.send(datagram);
                    let _ = socket.recv(&mut [0; 128]);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        // Long enough for every client to have its connected handler.
        std::thread::sleep(Duration::from_millis(300));
        stop_server();
        stop.store(true, Ordering::Relaxed);
    });
}

fn udp_sessions() -> Vec<Vec<u8>> {
    [
        b"echo".to_vec(),
        header(MODE_RR),
        header(MODE_SINK),
        header(MODE_SOURCE),
        header(MODE_BIDIR),
    ]
    .into_iter()
    .flat_map(|datagram| std::iter::repeat_n(datagram, CLIENTS_PER_MODE))
    .collect()
}

fn connected() -> ServerConfig {
    ServerConfig {
        udp_idle_timeout_secs: 30,
        ..ServerConfig::udp_default()
    }
}

#[test]
fn udp_echo_server_stops_with_connected_clients() {
    for _ in 0..3 {
        let server = start_udp_echo_with_config(connected());
        stop_while_sending(server.addr, &udp_sessions(), || drop(server));
    }
}

#[test]
fn dns_echo_server_stops_with_connected_clients() {
    for _ in 0..3 {
        let server = start_dns_echo_with_config(connected());
        let queries = vec![DNS_QUERY.to_vec(); CLIENTS_PER_MODE];
        stop_while_sending(server.addr, &queries, || drop(server));
    }
}

#[test]
fn test_server_stops_with_connected_clients() {
    let server = TestServer::builder()
        .udp(0)
        .workers(1)
        .pin_cores(false)
        .udp_idle_timeout(30)
        .build();
    stop_while_sending(server.udp_addr().unwrap(), &udp_sessions(), || drop(server));
}
