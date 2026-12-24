//! A test closes all of its connections at the end, however many there are and
//! however little its workers get to run. This file has a single test, because
//! it looks at the sockets of the whole process.
#![cfg(target_os = "linux")]

use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use netanvil_runner::{run, Hooks};
use netanvil_types::{
    ConnectionConfig, ProtocolConfig, RateConfig, RedisProtocolConfig, TcpProtocolConfig,
    TestConfig, UdpMatching, UdpProtocolConfig,
};

/// One to each target, and one request each.
const CONNECTIONS: u32 = 3000;
const DURATION: Duration = Duration::from_secs(1);
const DRAIN: Duration = Duration::from_millis(500);

/// Sockets of this process that have a local port.
///
/// The others were created, but never used: if a request is given up at that
/// moment, compio loses the new descriptor. This happens to a few on a busy
/// machine and has nothing to do with how connections are closed.
fn open_connections() -> usize {
    let fds = std::fs::read_dir("/proc/self/fd").unwrap();
    let fds: Vec<i32> = fds
        .filter_map(|fd| fd.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    fds.into_iter().filter(|&fd| local_port(fd) > 0).count()
}

/// 0 if there is none, or if this is no socket for IPv4.
fn local_port(fd: i32) -> u16 {
    // SAFETY: all zeros is a valid address.
    let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&addr) as libc::socklen_t;
    // SAFETY: the kernel writes at most `len` bytes to `addr`. It checks the
    // descriptor itself.
    let result =
        unsafe { libc::getsockname(fd, (&mut addr as *mut libc::sockaddr_in).cast(), &mut len) };
    if result != 0 || i32::from(addr.sin_family) != libc::AF_INET {
        return 0;
    }
    u16::from_be(addr.sin_port)
}

fn config(port: u16, protocol: ProtocolConfig) -> TestConfig {
    TestConfig {
        targets: (0..CONNECTIONS)
            .map(|n| format!("{}:{port}", Ipv4Addr::from(0x7f01_0001 + n)))
            .collect(),
        duration: DURATION,
        rate: RateConfig::Static {
            rps: CONNECTIONS.into(),
        },
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(30)),
            ..Default::default()
        },
        drain_timeout: Some(DRAIN),
        control_interval: Duration::from_secs(1),
        protocol: Some(protocol),
        ..Default::default()
    }
}

/// Sockets for TCP and UDP that nobody reads from. The kernel completes the
/// connections by itself, as long as they fit into the backlog.
fn silent_target() -> (TcpListener, UdpSocket) {
    let listener = TcpListener::bind("0.0.0.0:0").unwrap();
    // SAFETY: the descriptor is open. This only changes the backlog.
    let result = unsafe { libc::listen(listener.as_raw_fd(), 4096) };
    assert_eq!(result, 0);
    (listener, UdpSocket::bind("0.0.0.0:0").unwrap())
}

/// Take the CPUs away from the worker shortly before it ends the test. Not
/// earlier, so that all requests have been sent by then.
fn compete(finished: &AtomicBool) {
    std::thread::sleep(DURATION + DRAIN * 4 / 5);
    while !finished.load(Ordering::Relaxed) {
        std::hint::spin_loop();
    }
}

#[test]
fn thousands_of_connections_are_closed() {
    // As the command line does.
    let files = netanvil_runner::raise_descriptor_limit().unwrap();
    assert!(
        files >= 4096,
        "this test needs 4096 open files, but the hard limit (ulimit -Hn) is {files}"
    );
    let before = open_connections();
    let tcp = |expect_response| {
        ProtocolConfig::Tcp(TcpProtocolConfig {
            payload: b"ping".to_vec(),
            expect_response,
            ..Default::default()
        })
    };
    let redis = ProtocolConfig::Redis(RedisProtocolConfig {
        command: "PING".into(),
        ..Default::default()
    });
    let udp = ProtocolConfig::Udp(UdpProtocolConfig {
        payload: b"ping".to_vec(),
        matching: UdpMatching::Sequenced,
        ..Default::default()
    });
    let cpus = std::thread::available_parallelism().unwrap().get();
    for (what, protocol) in [
        // These two have a background reader per connection.
        ("one-way TCP", tcp(false)),
        ("sequenced UDP", udp),
        ("TCP", tcp(true)),
        ("Redis", redis),
    ] {
        for competitors in [0, 4 * cpus] {
            let target = silent_target();
            let addr = match &protocol {
                ProtocolConfig::Udp(_) => target.1.local_addr(),
                _ => target.0.local_addr(),
            };
            let port = addr.unwrap().port();
            let config = config(port, protocol.clone());
            let finished = AtomicBool::new(false);
            let result = std::thread::scope(|scope| {
                for _ in 0..competitors {
                    scope.spawn(|| compete(&finished));
                }
                let result = run(config, Hooks::default());
                finished.store(true, Ordering::Relaxed);
                result.unwrap()
            });
            drop(target);
            assert_eq!(result.total_errors, 0, "{what}");
            assert_eq!(
                open_connections(),
                before,
                "{what}, {competitors} competitors"
            );
        }
    }
}
