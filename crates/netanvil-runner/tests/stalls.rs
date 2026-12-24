//! End-to-end: what a result says about a server that stops for a while, if there
//! are only as many connections as the test needs otherwise.
//!
//! All requests that are due meanwhile wait for a connection. Those that wait
//! longest have the highest latency, so none of them may be missing.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use netanvil_core::TestResult;
use netanvil_runner::{run, Hooks};
use netanvil_types::{
    ConnectionConfig, InFlightCap, Protocol, ProtocolConfig, RateConfig, RedisProtocolConfig,
    TcpProtocolConfig, TestConfig,
};

const RPS: f64 = 300.0;

/// When the server stops, after it got its first request.
const STOPS_AFTER: Duration = Duration::from_secs(1);

/// Answers each request after 5 ms, but none during the stall.
fn server(reply: &'static [u8], stall: Duration) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut start = None;
        for mut stream in listener.incoming().flatten() {
            stream.set_nodelay(true).unwrap();
            let stops = *start.get_or_insert_with(Instant::now) + STOPS_AFTER;
            std::thread::spawn(move || {
                // Requests are small and arrive in one piece.
                while let Ok(1..) = stream.read(&mut [0; 4096]) {
                    std::thread::sleep(Duration::from_millis(5));
                    let now = Instant::now();
                    if (stops..stops + stall).contains(&now) {
                        std::thread::sleep(stops + stall - now);
                    }
                    if stream.write_all(reply).is_err() {
                        return;
                    }
                }
            });
        }
    });
    addr
}

const PROTOCOLS: [Protocol; 3] = [Protocol::Tcp, Protocol::Redis, Protocol::Http];

fn test(protocol: Protocol, stall: Duration, timeout: Duration, secs: u64) -> TestResult {
    // One at a time, as they need the CPU at certain times.
    static RUNNING: Mutex<()> = Mutex::new(());
    let _alone = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    let (scheme, options, reply): (_, _, &[u8]) = match protocol {
        Protocol::Tcp => {
            let options = TcpProtocolConfig {
                payload: b"ping".to_vec(),
                ..Default::default()
            };
            ("tcp", Some(ProtocolConfig::Tcp(options)), b"pong")
        }
        Protocol::Redis => {
            let options = RedisProtocolConfig {
                command: "PING".into(),
                ..Default::default()
            };
            ("redis", Some(ProtocolConfig::Redis(options)), b"+PONG\r\n")
        }
        _ => (
            "http",
            None,
            b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n",
        ),
    };
    let config = TestConfig {
        targets: vec![format!("{scheme}://{}", server(reply, stall))],
        duration: Duration::from_secs(secs),
        rate: RateConfig::Static { rps: RPS },
        num_cores: 1,
        connections: ConnectionConfig {
            max_connections_per_core: Some(10),
            request_timeout: Some(timeout),
            max_in_flight_per_core: InFlightCap::Unlimited,
            ..Default::default()
        },
        protocol: options,
        ..Default::default()
    };
    run(config, Hooks::default()).unwrap()
}

#[test]
fn a_longer_stall_does_not_look_better() {
    for protocol in PROTOCOLS {
        for stall in [500, 1000, 1500].map(Duration::from_millis) {
            let result = test(protocol, stall, Duration::from_secs(2), 4);
            assert!(
                result.total_errors <= 5,
                "{protocol} {stall:?}: {:?}",
                result.counts
            );
            // More than a percent of the requests were due at the beginning.
            let p99 = result.latency_p99.unwrap();
            assert!(p99 >= stall * 8 / 10, "{protocol} {stall:?}: {p99:?}");
        }
    }
}

#[test]
fn requests_are_answered_at_once_after_an_outage() {
    for protocol in PROTOCOLS {
        let (outage, timeout) = (Duration::from_millis(2500), Duration::from_secs(1));
        let result = test(protocol, outage, timeout, 5);
        // Those of the last second of the outage are answered late.
        let lost = RPS * (outage - timeout).as_secs_f64();
        let answered = (result.total_requests - result.total_errors) as f64;
        let expected = 5.0 * RPS - lost;
        assert!(
            answered >= expected * 0.85,
            "{protocol} {answered} of {expected}: {:?}",
            result.counts
        );
        assert!(result.latency_p99.unwrap() >= timeout * 8 / 10);
        // The queue is not empty in the first moment, but soon the server has
        // answered nothing for longer than the timeout.
        if protocol != Protocol::Http {
            let (blamed, client) = (result.timeouts as f64, result.client_errors as f64);
            assert!(blamed >= 2.0 * client, "{protocol} {blamed} {client}");
        }
    }
}
