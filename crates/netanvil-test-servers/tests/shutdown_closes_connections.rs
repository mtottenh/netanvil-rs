//! A stopped server closes its own sockets and the TCP connections that are
//! still open.
//!
//! One test only, because it counts the sockets of the whole process.
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

use netanvil_test_servers::dns::start_dns_echo_with_config;
use netanvil_test_servers::protocol::{
    HEADER_MIN, MODE_BIDIR, MODE_RR, MODE_SINK, MODE_SOURCE, VERSION_V2,
};
use netanvil_test_servers::tcp::{start_tcp_echo, start_tcp_echo_with_config};
use netanvil_test_servers::udp::start_udp_echo_with_config;
use netanvil_test_servers::{ServerConfig, TestServer};

/// Only for a server that hangs. On a machine with many times more to do than it
/// has CPUs, accepting thousands of connections can take most of a minute.
const PATIENCE: Duration = Duration::from_secs(120);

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

fn connect(server: SocketAddr) -> TcpStream {
    let client = TcpStream::connect(server).unwrap();
    client.set_read_timeout(Some(PATIENCE)).unwrap();
    client
}

/// Both ends of thousands of connections are in this process.
fn allow_many_files() {
    let mut limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointers are valid for the duration of the calls.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits), 0);
        limits.rlim_cur = limits.rlim_max;
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limits), 0);
    }
    assert!(
        limits.rlim_cur >= 8192,
        "this test needs 8192 open files, but the hard limit (ulimit -Hn) is {}",
        limits.rlim_cur
    );
}

/// Connections that the server has got to a point where it waits: for a first
/// request, for the next one, or for the client to read what it sends.
fn clients(server: SocketAddr, silent: usize) -> Vec<TcpStream> {
    let mut clients: Vec<_> = (0..silent).map(|_| connect(server)).collect();
    // The answer to the last one shows that all have been accepted, unless there
    // are several workers.
    for first in [
        header(MODE_RR),
        header(MODE_SINK),
        header(MODE_SOURCE),
        header(MODE_BIDIR),
        b"echo".to_vec(),
    ] {
        let mut client = connect(server);
        client.write_all(&first).unwrap();
        if first == b"echo" {
            client.read_exact(&mut [0; 4]).unwrap();
        }
        clients.push(client);
    }
    std::thread::sleep(Duration::from_millis(200));
    clients
}

fn assert_closed(clients: Vec<TcpStream>, before: usize, what: &str) {
    assert_eq!(
        open_sockets(),
        before + clients.len(),
        "{what}: the server left sockets open"
    );
    for mut client in clients {
        // The end of the stream, or a reset if the server had unread data.
        let end = client.read_to_end(&mut Vec::new());
        assert!(
            !end.is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock),
            "{what}: a client was not told"
        );
    }
}

/// Let a server wait for datagrams, on its own socket and on one for a client.
fn exchange_datagram(server: SocketAddr) {
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    client.set_read_timeout(Some(PATIENCE)).unwrap();
    client.connect(server).unwrap();
    // Long enough for a DNS query.
    client.send(&[0; 32]).unwrap();
    client.recv(&mut [0; 512]).unwrap();
}

/// Without TCP connections, nothing but the grace period gives a server the
/// time to cancel what its sockets wait for.
fn assert_servers_without_connections_close(before: usize) {
    let config = || ServerConfig {
        udp_idle_timeout_secs: 60,
        ..ServerConfig::udp_default()
    };
    // Until it certainly waits for input.
    let settle = || std::thread::sleep(Duration::from_millis(50));

    let server = start_tcp_echo();
    settle();
    drop(server);
    assert_eq!(open_sockets(), before, "TCP echo server");

    let server = start_udp_echo_with_config(config());
    exchange_datagram(server.addr);
    settle();
    drop(server);
    assert_eq!(open_sockets(), before, "UDP echo server");

    let server = start_dns_echo_with_config(config());
    exchange_datagram(server.addr);
    settle();
    drop(server);
    assert_eq!(open_sockets(), before, "DNS echo server");

    let server = TestServer::builder()
        .tcp(0)
        .udp(0)
        .dns(0)
        .config(config())
        .build();
    exchange_datagram(server.udp_addr().unwrap());
    exchange_datagram(server.dns_addr().unwrap());
    settle();
    drop(server);
    assert_eq!(open_sockets(), before, "test server");
}

#[test]
fn stopping_a_server_closes_its_sockets() {
    allow_many_files();
    let before = open_sockets();
    assert_servers_without_connections_close(before);
    for silent in [3, 3000] {
        let server = start_tcp_echo_with_config(ServerConfig::default());
        let open = clients(server.addr, silent);
        drop(server);
        assert_closed(open, before, &format!("echo server, {silent} silent"));

        let server = TestServer::builder().tcp(0).workers(2).build();
        let open = clients(server.tcp_addr().unwrap(), silent);
        let deadline = Instant::now() + PATIENCE;
        while (server.metrics_snapshot().connections_accepted as usize) < open.len() {
            assert!(Instant::now() < deadline, "not all connections accepted");
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(server);
        assert_closed(open, before, &format!("test server, {silent} silent"));
    }
}
