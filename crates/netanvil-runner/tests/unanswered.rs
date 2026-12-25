//! End-to-end: what a result says about targets that do not answer, and that
//! requests reach the target they are for.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use netanvil_core::{Report, TestResult, WorkerCommand};
use netanvil_runner::{run, Hooks};
use netanvil_test_servers::recording::{self, Recording};
use netanvil_types::target::Targets;
use netanvil_types::{
    ConnectionConfig, DnsProtocolConfig, InFlightCap, Protocol, ProtocolConfig, RateConfig,
    RedisProtocolConfig, SaturationAssessment, TcpProtocolConfig, TestConfig, UdpMatching,
    UdpProtocolConfig,
};

fn tcp() -> ProtocolConfig {
    ProtocolConfig::Tcp(TcpProtocolConfig {
        payload: b"ping".to_vec(),
        ..Default::default()
    })
}

fn udp() -> ProtocolConfig {
    ProtocolConfig::Udp(UdpProtocolConfig {
        payload: b"ping".to_vec(),
        ..Default::default()
    })
}

fn dns() -> ProtocolConfig {
    ProtocolConfig::Dns(DnsProtocolConfig {
        domains: vec!["a.example".into()],
        ..Default::default()
    })
}

fn redis() -> ProtocolConfig {
    ProtocolConfig::Redis(RedisProtocolConfig {
        command: "PING".into(),
        ..Default::default()
    })
}

/// 100 requests. They time out only after the drain.
fn config(targets: &[SocketAddr], protocol: ProtocolConfig) -> TestConfig {
    TestConfig {
        targets: targets.iter().map(SocketAddr::to_string).collect(),
        duration: Duration::from_millis(500),
        rate: RateConfig::Static { rps: 200.0 },
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(30)),
            ..Default::default()
        },
        drain_timeout: Some(Duration::from_millis(500)),
        control_interval: Duration::from_secs(1),
        protocol: Some(protocol),
        ..Default::default()
    }
}

/// The same requests, but every one gets an outcome.
fn with_timeout(config: TestConfig) -> TestConfig {
    TestConfig {
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_millis(300)),
            ..Default::default()
        },
        drain_timeout: Some(Duration::from_secs(10)),
        ..config
    }
}

/// One at a time: tests pin their timer thread to the same CPU, and would
/// starve each other.
fn result_of(config: TestConfig) -> TestResult {
    result_with(config, Hooks::new())
}

fn result_with(config: TestConfig, hooks: Hooks) -> TestResult {
    static RUNNING: Mutex<()> = Mutex::new(());
    let _alone = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    run(config, hooks).unwrap()
}

/// `(sent, received, lost)`
fn packets(r: &TestResult) -> (u64, u64, u64) {
    (r.packets_sent, r.packets_received, r.packets_lost)
}

#[track_caller]
fn assert_summary_says(result: &TestResult, expected: &str) {
    let summary = Report::new(result).to_string();
    assert!(summary.contains(expected), "no {expected:?} in {summary}");
}

/// Receives datagrams and never answers.
fn silent_udp() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").unwrap()
}

/// Accepts connections, reads, and never answers. Counts the connections.
fn silent_tcp() -> (SocketAddr, Arc<AtomicU64>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicU64::new(0));
    let count = accepted.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            count.fetch_add(1, SeqCst);
            std::thread::spawn(move || while stream.read(&mut [0; 512]).is_ok_and(|n| n > 0) {});
        }
    });
    (addr, accepted)
}

/// An echo server that ignores every `n`th datagram. Counts those.
fn udp_dropping_every(n: u64) -> (SocketAddr, Arc<AtomicU64>) {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    let dropped = Arc::new(AtomicU64::new(0));
    let count = dropped.clone();
    std::thread::spawn(move || {
        let mut buf = [0; 2048];
        for i in 1.. {
            let (len, peer) = socket.recv_from(&mut buf).unwrap();
            if i % n == 0 {
                count.fetch_add(1, SeqCst);
            } else {
                let _ = socket.send_to(&buf[..len], peer);
            }
        }
    });
    (addr, dropped)
}

#[test]
fn a_udp_server_that_drops_one_percent_shows_one_percent_loss() {
    let one_percent = |config: TestConfig| TestConfig {
        duration: Duration::from_secs(2),
        rate: RateConfig::Static { rps: 500.0 },
        ..config
    };

    // Lost to the request timeout: errors.
    let (addr, dropped) = udp_dropping_every(100);
    let result = result_of(one_percent(with_timeout(config(&[addr], udp()))));
    assert_eq!(dropped.load(SeqCst), 10);
    assert_eq!(packets(&result), (1000, 990, 10));
    assert_eq!(
        (result.total_requests, result.total_errors),
        (1000, 10),
        "{:?}",
        result.counts
    );
    assert_summary_says(&result, "1.00% (10 of 1000 datagrams got no reply)");

    // Still waited for at the end of the test.
    let (addr, _) = udp_dropping_every(100);
    let result = result_of(one_percent(config(&[addr], udp())));
    assert_eq!(packets(&result), (1000, 990, 10));
    assert_eq!(
        (result.total_requests, result.total_errors),
        (990, 0),
        "{:?}",
        result.counts
    );
    assert_eq!(result.abandoned_requests, 10);
    assert_summary_says(&result, "1.00% (10 of 1000 datagrams got no reply)");
}

#[test]
fn replies_that_arrive_during_the_drain_are_not_lost() {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    let result = std::thread::scope(|scope| {
        let test = scope.spawn(|| {
            result_of(TestConfig {
                drain_timeout: Some(Duration::from_secs(20)),
                ..config(&[addr], udp())
            })
        });
        // Answer nothing before the last request was sent.
        let mut buf = [0; 64];
        let peers: Vec<_> = (0..100)
            .map(|_| socket.recv_from(&mut buf).unwrap().1)
            .collect();
        std::thread::sleep(Duration::from_millis(300));
        for peer in peers {
            socket.send_to(b"pong", peer).unwrap();
        }
        test.join().unwrap()
    });
    assert_eq!(packets(&result), (100, 100, 0));
    assert_eq!(
        (result.total_requests, result.total_errors),
        (100, 0),
        "{:?}",
        result.counts
    );
}

#[test]
fn a_silent_datagram_server_shows_total_loss() {
    for protocol in [udp(), dns()] {
        let server = silent_udp();
        let config = config(&[server.local_addr().unwrap()], protocol);

        let result = result_of(config.clone());
        assert_eq!(packets(&result), (100, 0, 100));
        assert_eq!((result.total_requests, result.abandoned_requests), (0, 100));
        assert_summary_says(&result, "100.00% (100 of 100 datagrams got no reply)");

        let result = result_of(with_timeout(config));
        assert_eq!(packets(&result), (100, 0, 100));
        assert_eq!(
            (result.total_requests, result.total_errors),
            (100, 100),
            "{:?}",
            result.counts
        );
        assert_eq!(result.abandoned_requests, 0);
        assert_summary_says(&result, "100.00% (100 of 100 datagrams got no reply)");
    }
}

#[test]
fn a_silent_stream_server_shows_up_in_the_result() {
    let (addr, _) = silent_tcp();
    for protocol in [tcp(), redis()] {
        let config = config(&[addr], protocol);

        let result = result_of(config.clone());
        assert_eq!((result.total_requests, result.abandoned_requests), (0, 100));
        assert_eq!(result.packet_loss, None);
        assert_summary_says(&result, "Abandoned:            100");
        assert_summary_says(&result, "Error rate:              n/a\n");

        let result = result_of(with_timeout(config));
        assert_eq!(
            (result.total_requests, result.total_errors),
            (100, 100),
            "{:?}",
            result.counts
        );
        assert_eq!(result.latency_max, None);
    }
}

/// The reason for a timeout may be known. It is still a timeout.
#[test]
fn timeouts_with_an_explanation_have_no_latency() {
    let incomplete = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                std::thread::spawn(move || {
                    while stream.read(&mut [0; 512]).is_ok_and(|n| n > 0) {
                        let _ = stream.write_all(b"po");
                    }
                });
            }
        });
        addr
    };
    // Returns the query itself, which is not a response.
    let (not_a_response, _) = udp_dropping_every(u64::MAX);
    for (addr, protocol) in [(incomplete, tcp()), (not_a_response, dns())] {
        let result = result_of(with_timeout(config(&[addr], protocol)));
        assert_eq!(
            (result.total_requests, result.total_errors),
            (100, 100),
            "{:?}",
            result.counts
        );
        assert_eq!(result.latency_max, None);
    }
}

#[test]
fn connections_to_removed_targets_are_closed_during_the_test() {
    let closed_at = Arc::new(Mutex::new(None));
    let (reached, was_reached) = std::sync::mpsc::channel();
    let removed = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let closed_at = closed_at.clone();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0; 512];
            while let Ok(n @ 1..) = stream.read(&mut buf) {
                let _ = stream.write_all(&buf[..n]);
                let _ = reached.send(());
            }
            *closed_at.lock().unwrap() = Some(Instant::now());
        });
        addr
    };
    let kept = recording::tcp_echo();
    let mut config = config(&[removed], tcp());
    config.duration = Duration::from_secs(3);
    config.connections.max_connections_per_core = Some(1);
    let (tx, rx) = flume::unbounded();
    let updates = std::thread::spawn({
        let kept = kept.addr.to_string();
        move || {
            // The start can take a while on a busy machine.
            was_reached.recv().unwrap();
            let targets = Targets::resolve(vec![kept], Protocol::Tcp).unwrap();
            tx.send(WorkerCommand::UpdateTargets(targets)).unwrap();
        }
    });
    let result = result_with(config, Hooks::new().commands(rx));
    let end = Instant::now();
    updates.join().unwrap();
    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
    assert!(!kept.requests().is_empty());
    let closed_at = closed_at.lock().unwrap().expect("never closed");
    assert!(end - closed_at > Duration::from_secs(1));
}

#[test]
fn the_connection_limit_applies() {
    for protocol in [tcp(), redis()] {
        let (addr, accepted) = silent_tcp();
        let mut config = config(&[addr], protocol);
        config.connections.max_connections_per_core = Some(3);
        assert_eq!(result_of(config).abandoned_requests, 100);
        assert_eq!(accepted.load(SeqCst), 3);
    }
}

#[test]
fn datagrams_of_the_warmup_do_not_count_as_lost() {
    for protocol in [udp(), dns()] {
        let server = silent_udp();
        let result = result_of(TestConfig {
            duration: Duration::from_secs(1),
            warmup_duration: Some(Duration::from_millis(500)),
            ..config(&[server.local_addr().unwrap()], protocol)
        });
        // Where exactly the warmup ends depends on when the worker notices.
        let (sent, received, lost) = packets(&result);
        assert_eq!((received, lost), (0, sent));
        assert!(sent.abs_diff(100) <= 20, "{sent}");
    }
}

#[test]
fn datagrams_are_not_declared_lost_without_waiting_for_a_reply() {
    for protocol in [udp(), dns()] {
        let server = silent_udp();
        let result = result_of(TestConfig {
            graceful_shutdown: false,
            ..config(&[server.local_addr().unwrap()], protocol)
        });
        assert_eq!(result.packets_lost, 0);
        assert_eq!(result.abandoned_requests, 100);
    }
}

/// A port that refuses connections. It is in use as long as the descriptor is
/// open, so nothing else gets it.
fn closed_port() -> (OwnedFd, SocketAddr) {
    // SAFETY: plain system calls; the address struct is valid for its length.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        assert!(fd >= 0);
        let socket = TcpListener::from_raw_fd(fd);
        let addr = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: 0,
            sin_addr: libc::in_addr {
                s_addr: u32::from(Ipv4Addr::LOCALHOST).to_be(),
            },
            sin_zero: [0; 8],
        };
        let len = std::mem::size_of_val(&addr) as libc::socklen_t;
        assert_eq!(libc::bind(fd, std::ptr::addr_of!(addr).cast(), len), 0);
        let addr = socket.local_addr().unwrap();
        (socket.into(), addr)
    }
}

/// A closed port answers at once, which must not look like a fast server.
#[test]
fn refused_connections_have_no_latency() {
    let (_reserved, addr) = closed_port();
    for protocol in [tcp(), redis()] {
        let result = result_of(config(&[addr], protocol));
        assert_eq!(
            (result.total_requests, result.total_errors),
            (100, 100),
            "{:?}",
            result.counts
        );
        assert_eq!(result.latency_max, None);
    }
}

/// Give this thread, and those that it starts, a network of their own. It has
/// nothing but a loopback interface and the local ports from 40000 to 40015.
fn enter_private_network() -> std::io::Result<()> {
    let check = |result: libc::c_int| match result {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    };
    let current = || std::fs::read_link("/proc/thread-self/ns/net");
    let before = current()?;
    // SAFETY: only concerns the calling thread.
    check(unsafe { libc::unshare(libc::CLONE_NEWNET) })?;
    // The next lines must not change the network of this machine.
    assert_ne!(current()?, before);
    std::fs::write("/proc/sys/net/ipv4/ip_local_port_range", "40000 40015")?;
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    // SAFETY: a zeroed request is valid, and the pointer is to it.
    check(unsafe {
        let mut up: libc::ifreq = std::mem::zeroed();
        up.ifr_name[0] = b'l' as _;
        up.ifr_name[1] = b'o' as _;
        up.ifr_ifru.ifru_flags = libc::IFF_UP as _;
        libc::ioctl(socket.as_raw_fd(), libc::SIOCSIFFLAGS, &up)
    })
}

/// Far more requests wait for a reply than there are local ports. The target has
/// nothing to do with that.
#[test]
fn a_lack_of_local_ports_is_an_error_of_the_client() {
    let test = || {
        if let Err(e) = enter_private_network() {
            eprintln!("needs to be root, nothing is tested: {e}");
            return;
        }
        // With another port for each, as closed TCP connections keep theirs.
        for (port, protocol) in (9000..).zip([udp(), dns(), tcp(), redis()]) {
            let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            let _udp = UdpSocket::bind(addr).unwrap();
            let _tcp = TcpListener::bind(addr).unwrap();
            let name = format!("{protocol:?}");
            let mut config = with_timeout(config(&[addr], protocol));
            // All that end after one and a half times this are the fault of the
            // target, as it never answered. Before, there have to be enough others.
            config.connections.request_timeout = Some(Duration::from_millis(400));
            let result = result_of(config);
            assert_eq!(result.total_errors, 100, "{name}");
            assert_eq!(result.not_connected, 0, "{name}");
            let (timeouts, limited) = (result.timeouts, result.client_errors);
            assert!(
                timeouts >= 16 && limited >= 16,
                "{name} {timeouts} {limited}"
            );
            assert_eq!(timeouts + limited, 100, "{name}");
        }
    };
    // Not on a thread that is used for other tests.
    std::thread::spawn(test).join().unwrap();
}

/// The same for the connections over which a truncated answer is requested again.
#[test]
fn a_lack_of_local_ports_for_dns_over_tcp_is_an_error_of_the_client() {
    let test = || {
        if let Err(e) = enter_private_network() {
            eprintln!("needs to be root, nothing is tested: {e}");
            return;
        }
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 9000));
        let udp = UdpSocket::bind(addr).unwrap();
        let listener = TcpListener::bind(addr).unwrap();
        std::thread::spawn(move || {
            let mut query = [0; 512];
            while let Ok((len, peer)) = udp.recv_from(&mut query) {
                // A response, and truncated.
                query[2] |= 0x82;
                let _ = udp.send_to(&query[..len], peer);
            }
        });
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut query = [0; 512];
                if let Ok(len @ 3..) = stream.read(&mut query) {
                    query[4] |= 0x80;
                    let _ = stream.write_all(&query[..len]);
                }
                // The client closes first, and its port rests.
                let _ = stream.read(&mut query);
            }
        });
        let result = result_of(with_timeout(config(&[addr], dns())));
        let (failed, limited) = (result.total_errors, result.client_errors);
        assert_eq!(result.total_requests, 100);
        assert!((16..100).contains(&failed), "{failed} {limited}");
        assert_eq!(limited, failed);
    };
    std::thread::spawn(test).join().unwrap();
}

#[test]
fn every_target_gets_its_own_requests() {
    let share = |make: fn() -> Recording, protocol: ProtocolConfig| {
        let servers = [make(), make(), make()];
        let addrs = servers.each_ref().map(|s| s.addr);
        let result = result_of(TestConfig {
            rate: RateConfig::Static { rps: 180.0 },
            ..config(&addrs, protocol)
        });
        assert_eq!(
            (result.total_requests, result.total_errors),
            (90, 0),
            "{:?}",
            result.counts
        );
        for server in &servers {
            assert_eq!(server.requests().len(), 30);
            assert!(server.connections() >= 1);
        }
    };
    share(recording::tcp_echo, tcp());
    share(recording::redis, redis());
}

#[test]
fn ipv6_targets_are_reached() {
    let loopback = SocketAddr::from((Ipv6Addr::LOCALHOST, 0));
    let Ok(socket) = UdpSocket::bind(loopback) else {
        return;
    };
    let udp_addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 2048];
        while let Ok((len, peer)) = socket.recv_from(&mut buf) {
            // Makes it an answer in DNS, and does not matter in UDP.
            buf[2] |= 0x80;
            let _ = socket.send_to(&buf[..len], peer);
        }
    });
    let listener = TcpListener::bind(loopback).unwrap();
    let tcp_addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut reader = stream.try_clone().unwrap();
                std::io::copy(&mut reader, &mut stream)
            });
        }
    });
    assert_eq!(tcp_addr.ip(), IpAddr::from(Ipv6Addr::LOCALHOST));
    for (addr, protocol) in [
        (udp_addr, udp()),
        (udp_addr, dns()),
        (tcp_addr, tcp()),
        // The echoed command is an array, which is a valid reply.
        (tcp_addr, redis()),
    ] {
        let result = result_of(config(&[addr], protocol));
        assert_eq!(
            (result.total_requests, result.total_errors),
            (100, 0),
            "{:?}",
            result.counts
        );
    }
}

/// Handles datagrams by `behaviour`: `None` drops one, otherwise the answer is
/// sent after that time. All have to take equally long.
fn udp_server(behaviour: impl Fn(Duration) -> Option<Duration> + Send + 'static) -> SocketAddr {
    punctual_udp_server(behaviour, Duration::MAX).0
}

/// Receive a datagram. Returns its length, its sender, and for how long it has
/// been in the socket by the clock of the kernel.
fn receive_with_age(socket: &UdpSocket, buf: &mut [u8]) -> (usize, SocketAddr, Duration) {
    let mut data = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    // SAFETY: All of them are plain data. `message` refers to the others, which
    // outlive its use, and `control` is aligned for the headers in it.
    unsafe {
        let mut peer: libc::sockaddr_in = std::mem::zeroed();
        let mut control = [0u64; 16];
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_name = std::ptr::addr_of_mut!(peer).cast();
        message.msg_namelen = std::mem::size_of_val(&peer) as _;
        message.msg_iov = &mut data;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = std::mem::size_of_val(&control) as _;
        let len = libc::recvmsg(socket.as_raw_fd(), &mut message, 0);
        assert!(len >= 0, "{}", std::io::Error::last_os_error());
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();

        let header = libc::CMSG_FIRSTHDR(&message);
        assert!(!header.is_null());
        assert_eq!((*header).cmsg_type, libc::SCM_TIMESTAMPNS);
        let at: libc::timespec = std::ptr::read_unaligned(libc::CMSG_DATA(header).cast());
        let at = Duration::new(at.tv_sec as u64, at.tv_nsec as u32);
        let ip = Ipv4Addr::from(u32::from_be(peer.sin_addr.s_addr));
        let peer = SocketAddr::from((ip, u16::from_be(peer.sin_port)));
        (len as usize, peer, now.saturating_sub(at))
    }
}

/// The same, and how many replies it sent this much later than it was told to,
/// because it got no processor. The time counts from when the datagram arrived.
fn punctual_udp_server(
    behaviour: impl Fn(Duration) -> Option<Duration> + Send + 'static,
    tolerance: Duration,
) -> (SocketAddr, Arc<AtomicU64>) {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    let on: libc::c_int = 1;
    // SAFETY: The option takes an int.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_TIMESTAMPNS,
            std::ptr::addr_of!(on).cast(),
            std::mem::size_of_val(&on) as _,
        )
    };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    let replies = socket.try_clone().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<(Instant, Vec<u8>, SocketAddr)>();
    let late = Arc::new(AtomicU64::new(0));
    let count = late.clone();
    std::thread::spawn(move || {
        for (due, reply, peer) in rx {
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            let _ = replies.send_to(&reply, peer);
            count.fetch_add((due.elapsed() >= tolerance).into(), SeqCst);
        }
    });
    std::thread::spawn(move || {
        let mut buf = [0; 2048];
        let mut start = None;
        loop {
            let (len, peer, age) = receive_with_age(&socket, &mut buf);
            let now = Instant::now() - age;
            let Some(delay) = behaviour(now - *start.get_or_insert(now)) else {
                continue;
            };
            // Marks a DNS query as answered.
            if len > 12 {
                buf[2] |= 0x80;
            }
            tx.send((now + delay, buf[..len].to_vec(), peer)).unwrap();
        }
    });
    (addr, late)
}

/// Everything in flight is lost, up to the limit. The requests that wait for
/// those replies until the timeout must not keep others from being sent.
#[test]
fn sending_resumes_soon_after_an_outage() {
    let udp = |matching| {
        ProtocolConfig::Udp(UdpProtocolConfig {
            payload: b"ping".to_vec(),
            matching,
            ..Default::default()
        })
    };
    for protocol in [udp(UdpMatching::Raw), udp(UdpMatching::Sequenced), dns()] {
        let outage = Duration::from_millis(500)..Duration::from_millis(900);
        let addr = udp_server(move |at| (!outage.contains(&at)).then_some(Duration::ZERO));
        let result = result_of(TestConfig {
            duration: Duration::from_secs(4),
            rate: RateConfig::Static { rps: 500.0 },
            connections: ConnectionConfig {
                max_in_flight_per_core: InFlightCap::Limit(50.try_into().unwrap()),
                request_timeout: Some(Duration::from_secs(30)),
                ..Default::default()
            },
            drain_timeout: Some(Duration::ZERO),
            ..config(&[addr], protocol.clone())
        });
        // The limit is reached within the outage. Until a second after its
        // start, all of them could still be answered.
        let dropped = result.saturation.in_flight_drops;
        assert!(dropped > 100, "{protocol:?}: only {dropped} not sent");
        // 450, or 1700 if nothing was sent afterwards. In between if this
        // machine is busy, and requests come in bursts.
        assert!(dropped < 1400, "{protocol:?}: {dropped} not sent");
        assert!(result.packets_given_up >= 5, "{protocol:?}");
    }
}

/// It decides when requests make room for others. With sequenced matching that is
/// only a matter of the in-flight limit, as they share a socket.
#[test]
fn the_loss_timeout_applies_to_both_kinds_of_matching() {
    let server = silent_udp();
    let silent = server.local_addr().unwrap();
    for matching in [UdpMatching::Raw, UdpMatching::Sequenced] {
        for (loss_timeout_ms, has_effect) in [(100, true), (20_000, false)] {
            let protocol = ProtocolConfig::Udp(UdpProtocolConfig {
                payload: b"ping".to_vec(),
                matching,
                loss_timeout: Duration::from_millis(loss_timeout_ms),
                ..Default::default()
            });
            let mut config = config(&[silent], protocol);
            config.connections.max_in_flight_per_core = InFlightCap::Limit(20.try_into().unwrap());
            let given_up = result_of(config).packets_given_up;
            let case = format!("{matching:?}, {loss_timeout_ms} ms: {given_up}");
            assert_eq!(given_up > 0, has_effect, "{case}");
        }
    }
}

/// The server answers nothing for a while. The requests that queue up behind the
/// lost ones are then not sent, to not overload it, but it could have answered
/// them. So they are neither lost nor failures of the server.
#[test]
fn a_backlog_that_is_not_sent_is_not_blamed_on_the_server() {
    let udp = ProtocolConfig::Udp(UdpProtocolConfig {
        payload: b"ping".to_vec(),
        max_sockets: Some(20),
        ..Default::default()
    });
    let dropped = Arc::new(AtomicU64::new(0));
    let count = dropped.clone();
    let outage = Duration::from_millis(1000)..Duration::from_millis(1700);
    let addr = udp_server(move |at| {
        let is_dropped = outage.contains(&at);
        count.fetch_add(is_dropped.into(), SeqCst);
        (!is_dropped).then_some(Duration::ZERO)
    });
    let result = result_of(TestConfig {
        duration: Duration::from_secs(5),
        rate: RateConfig::Static { rps: 500.0 },
        ..config(&[addr], udp)
    });
    // Nothing waited for the two seconds after which it has to fail anyway:
    // the first requests give up after one, and then there is room.
    let dropped = dropped.load(SeqCst);
    let given_up = result.packets_given_up;
    let not_sent = result.client_errors - given_up;
    assert!(not_sent > 100, "{not_sent} not sent, {dropped} dropped");
    let errors_of_server = result.total_errors - result.client_errors;
    assert!(errors_of_server <= dropped, "{errors_of_server}, {dropped}");
    assert!(result.packets_lost + given_up <= dropped, "{dropped}");
    assert_eq!(
        result.saturation.assessment,
        SaturationAssessment::ClientSaturated,
        "{:?}",
        result.saturation
    );
    assert_summary_says(&result, "too few connections");
}

/// The server answers everything, but takes most of the timeout. There are
/// sockets for a third of the requests only.
#[test]
fn a_lack_of_sockets_is_not_blamed_on_the_server() {
    // A request that is sent has more than 175 ms left for the reply. If it got
    // none, the server was held up for longer than the difference.
    let delay = Duration::from_millis(150);
    let (addr, late) = punctual_udp_server(move |_| Some(delay), Duration::from_millis(25));
    let result = result_of(TestConfig {
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 200.0 },
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_millis(250)),
            ..Default::default()
        },
        ..config(
            &[addr],
            ProtocolConfig::Udp(UdpProtocolConfig {
                payload: b"ping".to_vec(),
                max_sockets: Some(10),
                ..Default::default()
            }),
        )
    });
    assert!(result.total_errors > 200, "{}", result.total_errors);
    // None, unless the machine is so busy that the server really was too late.
    let blamed = result.total_errors - result.client_errors;
    let late = late.load(SeqCst);
    assert!(blamed <= late, "{blamed} timeouts, {late} late replies");
    assert_eq!(result.packets_lost, blamed);
    // Otherwise the server may be saturated as well.
    if blamed == 0 {
        assert_eq!(
            result.saturation.assessment,
            SaturationAssessment::ClientSaturated,
            "{:?}",
            result.saturation
        );
    }
    // 200 are possible.
    let answered = result.total_requests - result.total_errors;
    assert!(answered > 120, "only {answered}");
}
