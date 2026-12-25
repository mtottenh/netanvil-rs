//! End-to-end: requests that wait for one of too few connections do not make the
//! server look slow, but the result says that they waited.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use netanvil_core::{Report, TestResult};
use netanvil_runner::{run, Hooks};
use netanvil_test_servers::network;
use netanvil_types::{
    ClientSignal, ConnectionConfig, ConnectionPolicy, InFlightCap, Protocol, ProtocolConfig,
    RateConfig, RedisProtocolConfig, SaturationAssessment, TcpProtocolConfig, TestConfig,
    UdpProtocolConfig,
};

const MS: Duration = Duration::from_millis(1);

/// Calls `takes` for each request, with the time since the first one, to know how
/// long to wait before the answer. Any number of requests at once.
fn server(
    reply: &'static [u8],
    takes: impl Fn(Duration) -> Duration + Send + Sync + 'static,
) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let takes = Arc::new(takes);
    std::thread::spawn(move || {
        let mut start = None;
        for mut stream in listener.incoming().flatten() {
            stream.set_nodelay(true).unwrap();
            let start = *start.get_or_insert_with(Instant::now);
            let takes = takes.clone();
            std::thread::spawn(move || {
                // Requests are small and arrive in one piece.
                while let Ok(1..) = stream.read(&mut [0; 4096]) {
                    std::thread::sleep(takes(start.elapsed()));
                    if stream.write_all(reply).is_err() {
                        return;
                    }
                }
            });
        }
    });
    addr
}

fn udp_server(takes: Duration) -> SocketAddr {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 512];
        while let Ok((n, peer)) = socket.recv_from(&mut buf) {
            let (socket, reply) = (socket.clone(), buf[..n].to_vec());
            std::thread::spawn(move || {
                std::thread::sleep(takes);
                let _ = socket.send_to(&reply, peer);
            });
        }
    });
    addr
}

const TCP_REPLY: &[u8] = b"pong";

/// `connections` are sockets for UDP.
fn test(
    protocol: Protocol,
    server: SocketAddr,
    rps: f64,
    connections: Option<usize>,
    secs: u64,
) -> TestResult {
    let connections = ConnectionConfig {
        max_connections: connections,
        ..Default::default()
    };
    test_with(protocol, server, rps, connections, secs)
}

fn test_with(
    protocol: Protocol,
    server: SocketAddr,
    rps: f64,
    connections: ConnectionConfig,
    secs: u64,
) -> TestResult {
    // One at a time, as they need the CPU at certain times.
    static RUNNING: Mutex<()> = Mutex::new(());
    let _alone = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    let (scheme, options) = match protocol {
        Protocol::Tcp => {
            let options = TcpProtocolConfig {
                payload: b"ping".to_vec(),
                ..Default::default()
            };
            ("tcp", Some(ProtocolConfig::Tcp(options)))
        }
        Protocol::Redis => {
            let options = RedisProtocolConfig {
                command: "PING".into(),
                ..Default::default()
            };
            ("redis", Some(ProtocolConfig::Redis(options)))
        }
        Protocol::Udp => {
            let options = UdpProtocolConfig {
                payload: b"ping".to_vec(),
                max_sockets: connections.max_connections,
                ..Default::default()
            };
            ("udp", Some(ProtocolConfig::Udp(options)))
        }
        _ => ("http", None),
    };
    let config = TestConfig {
        targets: vec![format!("{scheme}://{server}")],
        duration: Duration::from_secs(secs),
        rate: RateConfig::Static { rps },
        cores: 1,
        timeout: Some(Duration::from_secs(10)),
        max_in_flight: InFlightCap::Unlimited,
        connections: match protocol {
            Protocol::Udp => ConnectionConfig::default(),
            _ => connections,
        },
        protocol: options,
        ..Default::default()
    };
    run(config, Hooks::default()).unwrap()
}

/// The server answers all requests in 100 ms, but only one can wait for that at a
/// time, and twice as many are due. The longer the test, the longer they wait.
#[test]
fn too_few_connections_do_not_make_the_server_look_slow() {
    for protocol in [
        Protocol::Http,
        Protocol::Tcp,
        Protocol::Redis,
        Protocol::Udp,
    ] {
        let server = match protocol {
            Protocol::Http => server(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n", |_| {
                100 * MS
            }),
            Protocol::Redis => server(b"+PONG\r\n", |_| 100 * MS),
            Protocol::Udp => udp_server(100 * MS),
            _ => server(TCP_REPLY, |_| 100 * MS),
        };
        let result = test(protocol, server, 20.0, Some(1), 3);
        let service = result.service_time_p50.unwrap();
        assert!(
            (95 * MS..200 * MS).contains(&service),
            "{protocol} {service:?}"
        );
        let latency = result.latency_p50.unwrap();
        assert!(latency >= 500 * MS, "{protocol} {latency:?}");
        let s = &result.saturation;
        assert!(
            s.client_signals.contains(&ClientSignal::TooFewConnections),
            "{protocol} {s:?}"
        );
        // Requests may also start late if the machine is busy.
        let expected = match s.client_signals.len() {
            1 => SaturationAssessment::WaitedForConnections,
            _ => SaturationAssessment::ClientSaturated,
        };
        assert_eq!(s.assessment, expected, "{protocol} {s:?}");
        assert!(s.connection_wait_ratio > 0.5, "{protocol} {s:?}");
        assert!(s.connection_wait_max_ns > 1_000_000_000, "{protocol} {s:?}");
        let report = Report { result: &result }.to_string();
        assert!(report.contains("Wait for a connection"), "{report}");
    }
}

/// How long is a wait that matters? That depends on what the server takes.
#[test]
fn enough_connections_are_healthy_with_fast_and_slow_servers() {
    for (takes, rps, connections) in [
        (Duration::ZERO, 1000.0, 10),
        (5 * MS, 500.0, 10),
        (1000 * MS, 50.0, 100),
    ] {
        let server = server(TCP_REPLY, move |_| takes);
        let result = test(Protocol::Tcp, server, rps, Some(connections), 3);
        let s = &result.saturation;
        assert!(
            !s.client_signals.contains(&ClientSignal::TooFewConnections),
            "{takes:?} {s:?}"
        );
        assert_eq!(s.server_signals, [], "{takes:?} {s:?}");
    }
}

/// The connections would have been enough otherwise: for 250 requests per second in
/// the last three cases. The result cannot tell, but has what one needs to see it.
#[test]
fn the_result_shows_that_a_server_was_slower_than_usual() {
    let once = |now: Duration| match (1000 * MS..2000 * MS).contains(&now) {
        true => 2000 * MS - now,
        false => 5 * MS,
    };
    let from_half = |now| if now < 2000 * MS { 20 * MS } else { 200 * MS };
    let again_and_again = |now: Duration| match now.subsec_millis() {
        0..250 => 20 * MS,
        ms => (1020 - ms) * MS,
    };
    let count = AtomicU64::new(0);
    let some_requests = move |_| match count.fetch_add(1, Relaxed) % 50 {
        0..3 => 1000 * MS,
        _ => 20 * MS,
    };
    for (case, server, rps, connections) in [
        ("one pause", server(TCP_REPLY, once), 300.0, 10),
        ("slow from half", server(TCP_REPLY, from_half), 100.0, 5),
        ("pauses", server(TCP_REPLY, again_and_again), 100.0, 5),
        ("6% are slow", server(TCP_REPLY, some_requests), 100.0, 5),
    ] {
        let result = test(Protocol::Tcp, server, rps, Some(connections), 4);
        let s = &result.saturation;
        assert!(
            s.client_signals.contains(&ClientSignal::TooFewConnections),
            "{case} {s:?}"
        );
        let (usual, mean) = (s.service_time_usual_ns, s.service_time_mean_ns);
        let (usual, mean) = (usual.unwrap(), mean.unwrap());
        assert!(mean > usual + usual / 2, "{case} {usual} {mean}");
        let report = Report { result: &result }.to_string();
        assert!(report.contains("a faster server would have"), "{report}");
        assert!(report.contains(" usual, "), "{report}");
    }
}

/// Like one with a cache: some answers take fifty times as long as others. It is as
/// fast as ever, and has too few connections, but answers everything in the end.
#[test]
fn a_server_with_varying_service_times_is_not_blamed_for_the_waits() {
    for connections in [1, 5] {
        let count = AtomicU64::new(0);
        let server = server(TCP_REPLY, move |_| {
            match count.fetch_add(1, Relaxed) * 7 % 10 {
                0..6 => 2 * MS,
                _ => 100 * MS,
            }
        });
        let rps = 50.0 * connections as f64;
        let result = test(Protocol::Tcp, server, rps, Some(connections), 4);
        assert_eq!((result.total_errors, result.abandoned_requests), (0, 0));
        let s = &result.saturation;
        assert!(
            s.client_signals.contains(&ClientSignal::TooFewConnections),
            "{s:?}"
        );
        assert_eq!(s.server_signals, [], "{s:?}");
    }
}

/// The server knows when it got each request, and the test when it was due.
#[test]
fn the_wait_for_a_connection_is_the_one_that_the_server_sees() {
    let one = ConnectionConfig {
        max_connections: Some(1),
        ..Default::default()
    };
    check_waits(one.clone());

    // The connection is then opened by the request itself.
    network::private(&[("tcp_fastopen", "1027")], || {
        let result = check_waits(ConnectionConfig {
            connection_policy: ConnectionPolicy::AlwaysNew,
            tcp_fast_open: true,
            ..one
        });
        assert!(result.tcp_fast_open.unwrap().accepted >= 59);
    });
}

#[track_caller]
fn check_waits(connections: ConnectionConfig) -> TestResult {
    let arrivals = Arc::new(Mutex::new(Vec::new()));
    let log = arrivals.clone();
    let server = server(TCP_REPLY, move |now| {
        log.lock().unwrap().push(now);
        100 * MS
    });
    let result = test_with(Protocol::Tcp, server, 20.0, connections, 3);
    let arrivals = arrivals.lock().unwrap();
    assert_eq!(arrivals.len(), 60);
    let waits = (0..)
        .zip(&*arrivals)
        .map(|(n, at)| at.saturating_sub(50 * MS * n));
    let mean = waits.clone().sum::<Duration>().as_secs_f64() / 60.0;
    let max = waits.max().unwrap().as_secs_f64();
    let s = &result.saturation;
    for (measured_ns, seen) in [
        (s.connection_wait_mean_ns, mean),
        (s.connection_wait_max_ns, max),
    ] {
        let measured = measured_ns as f64 / 1e9;
        assert!((measured - seen).abs() < 0.1 * seen, "{measured} {seen}");
    }
    result
}
