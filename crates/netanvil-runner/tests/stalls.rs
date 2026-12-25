//! End-to-end: what a result says about a server that stops for a while, if there
//! are only as many connections as the test needs otherwise.
//!
//! All requests that are due meanwhile wait for a connection. Those that wait
//! longest have the highest latency, so none of them may be missing.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use netanvil_core::TestResult;
use netanvil_runner::{run, Hooks};
use netanvil_types::{
    ConnectionConfig, InFlightCap, Protocol, ProtocolConfig, RateConfig, RedisProtocolConfig,
    TcpProtocolConfig, TestConfig, UdpProtocolConfig,
};

const RPS: f64 = 300.0;

/// When the server stops, after it got its first request.
const STOPS_AFTER: Duration = Duration::from_secs(1);

/// Answers each request after 5 ms, but none during the stall.
fn server(reply: &'static [u8], stall: Duration) -> SocketAddr {
    server_with(reply, move |since| {
        let now = since + Duration::from_millis(5);
        let is_stalled = (STOPS_AFTER..STOPS_AFTER + stall).contains(&now);
        if is_stalled {
            STOPS_AFTER + stall - since
        } else {
            now - since
        }
    })
}

/// Answers each request after the time that `takes` says for when it arrived, since
/// the first connection.
fn server_with(
    reply: &'static [u8],
    takes: impl Fn(Duration) -> Duration + Copy + Send + 'static,
) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut start = None;
        for mut stream in listener.incoming().flatten() {
            stream.set_nodelay(true).unwrap();
            let start: Instant = *start.get_or_insert_with(Instant::now);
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

/// The same for datagrams. Those that arrive during the stall are answered after
/// it, or if `is_deaf`, lost.
fn udp_server(stall: Duration, is_deaf: bool) -> SocketAddr {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut stops = None;
        let mut buf = [0; 512];
        while let Ok((n, peer)) = socket.recv_from(&mut buf) {
            let now = Instant::now();
            let stops = *stops.get_or_insert(now + STOPS_AFTER);
            if (stops..stops + stall).contains(&now) {
                if is_deaf {
                    continue;
                }
                std::thread::sleep(stops + stall - now);
            }
            let (socket, reply) = (socket.clone(), buf[..n].to_vec());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(5));
                let _ = socket.send_to(&reply, peer);
            });
        }
    });
    addr
}

const PROTOCOLS: [Protocol; 3] = [Protocol::Tcp, Protocol::Redis, Protocol::Http];

fn test(protocol: Protocol, stall: Duration, timeout: Duration, secs: u64) -> TestResult {
    test_server(protocol, |reply| server(reply, stall), timeout, secs)
}

/// `server` gets the reply to send.
fn test_server(
    protocol: Protocol,
    server: impl FnOnce(&'static [u8]) -> SocketAddr,
    timeout: Duration,
    secs: u64,
) -> TestResult {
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
        Protocol::Udp => {
            let options = UdpProtocolConfig {
                payload: b"ping".to_vec(),
                max_sockets: Some(10),
                ..Default::default()
            };
            ("udp", Some(ProtocolConfig::Udp(options)), b"")
        }
        _ => (
            "http",
            None,
            b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n",
        ),
    };
    let config = TestConfig {
        targets: vec![format!("{scheme}://{}", server(reply))],
        duration: Duration::from_secs(secs),
        rate: RateConfig::Static { rps: RPS },
        num_cores: 1,
        connections: ConnectionConfig {
            // Those of UDP are its sockets.
            max_connections_per_core: (protocol != Protocol::Udp).then_some(10),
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
        let (blamed, client) = (result.timeouts as f64, result.client_errors as f64);
        assert!(blamed >= 2.0 * client, "{protocol} {blamed} {client}");
    }
}

/// While nothing is answered, a few requests are given up to find out whether that
/// is still so.
#[test]
fn a_longer_stall_does_not_look_better_over_udp() {
    for stall in [500, 1200, 1500].map(Duration::from_millis) {
        let server = |_: &_| udp_server(stall, false);
        let result = test_server(Protocol::Udp, server, Duration::from_secs(2), 4);
        assert!(result.total_errors <= 20, "{stall:?}: {:?}", result.counts);
        let p99 = result.latency_p99.unwrap();
        assert!(p99 >= stall * 8 / 10, "{stall:?}: {p99:?}");
    }
}

/// The first requests take so long that others time out while they wait. They are
/// too few to leave a percentile without a value, but it is one of the slow ones.
#[test]
fn a_slow_start_is_not_hidden_by_requests_that_it_made_time_out() {
    for protocol in PROTOCOLS {
        let server = |reply| {
            let slow = |since: Duration| since < Duration::from_millis(1500);
            server_with(reply, move |since| {
                Duration::from_millis(if slow(since) { 700 } else { 5 })
            })
        };
        let result = test_server(protocol, server, Duration::from_secs(1), 10);
        let counts = result.counts;
        // This is the fifth slowest answer. At least the first ten took 700 ms, one
        // on each connection.
        let answered = counts.requests - counts.errors;
        let all = answered + result.unanswered;
        let percentile = (answered - 4) as f64 * 100.0 / all as f64;
        let judge = |criterion: String| {
            let verdict = result.judge(&[criterion.parse().unwrap()]);
            verdict.criteria[1].clone()
        };
        let judged = judge(format!("latency-p{percentile:.3} < 100"));
        assert!(!judged.met, "{protocol} {judged}: {counts:?}");
        assert!(judged.actual.is_some(), "{protocol} {judged}: {counts:?}");
        assert_eq!(judged.unanswered, Some(result.unanswered), "{protocol}");
    }
}

/// Then all sockets are held by lost requests for a while, and others that queue up
/// may never be sent. They are not in the percentiles, but the test is not passed.
#[test]
fn a_criterion_is_not_met_if_requests_were_not_sent_because_of_losses() {
    let criteria = ["latency-p99 < 500".parse().unwrap()];
    for (stall, is_met) in [(0, true), (300, false), (900, false)] {
        let server = |_: &_| udp_server(Duration::from_millis(stall), true);
        let result = test_server(Protocol::Udp, server, Duration::from_secs(2), 4);
        let verdict = result.judge(&criteria);
        // The first is always whether anything succeeded.
        assert_eq!(
            verdict.criteria[1].met, is_met,
            "{stall}: {:?}",
            result.counts
        );
    }
}
