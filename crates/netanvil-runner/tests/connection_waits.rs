//! End-to-end: requests that wait for one of too few connections do not make the
//! server look slow, but the result says that they waited.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use netanvil_core::{Report, TestResult};
use netanvil_runner::{run, Hooks};
use netanvil_types::{
    ClientSignal, ConnectionConfig, InFlightCap, Protocol, ProtocolConfig, RateConfig,
    RedisProtocolConfig, SaturationAssessment, ServerSignal, TcpProtocolConfig, TestConfig,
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
                max_sockets: connections,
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
        num_cores: 1,
        connections: ConnectionConfig {
            max_connections_per_core: connections.filter(|_| protocol != Protocol::Udp),
            request_timeout: Some(Duration::from_secs(10)),
            max_in_flight_per_core: InFlightCap::Unlimited,
            ..Default::default()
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
        assert_eq!(
            s.assessment,
            SaturationAssessment::ClientSaturated,
            "{protocol} {s:?}"
        );
        // Requests may also start late if the machine is busy.
        assert!(
            s.client_signals.contains(&ClientSignal::TooFewConnections),
            "{protocol} {s:?}"
        );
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

/// Then the connections would have been enough otherwise.
#[test]
fn a_server_that_pauses_is_blamed_for_the_waits() {
    let server = server(TCP_REPLY, |now| {
        let pause = 1000 * MS..2000 * MS;
        match pause.contains(&now) {
            true => pause.end - now,
            false => 5 * MS,
        }
    });
    let result = test(Protocol::Tcp, server, 300.0, Some(10), 4);
    let s = &result.saturation;
    assert_eq!(s.assessment, SaturationAssessment::BothSaturated, "{s:?}");
    assert_eq!(s.server_signals, [ServerSignal::Pauses], "{s:?}");
}
