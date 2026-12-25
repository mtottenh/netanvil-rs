//! End-to-end: a latency limit holds the load down when a target stops
//! answering, although there is no latency to measure then.
//!
//! The errors themselves are allowed. In each test, requests get stuck in a
//! different place: UDP requests have to give up their socket to others, TCP
//! and HTTP requests wait in vain for one of the few connections, or for the
//! server to accept them.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use netanvil_core::TestResult;
use netanvil_runner::{run, Hooks};
use netanvil_types::{
    ConnectionConfig, ProtocolConfig, RateConfig, TcpProtocolConfig, TestConfig, UdpProtocolConfig,
};

/// Grows by 10% per second from `initial_rps`. Only the latency can stop it.
fn latency_limited(target: String, initial_rps: f64, duration_secs: u64) -> TestConfig {
    let rate: RateConfig = serde_json::from_value(serde_json::json!({ "Adaptive": {
        "bounds": { "min_rps": 10.0, "max_rps": 10_000.0 },
        "initial_rps": initial_rps,
        "constraints": [{
            "type": "Threshold", "id": "latency", "metric": "LatencyP99",
            "threshold": 100.0, "persistence": 2, "self_caused_cap": 1.5,
        }],
    }}))
    .unwrap();
    TestConfig {
        targets: vec![target],
        duration: Duration::from_secs(duration_secs),
        rate,
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        },
        drain_timeout: Some(Duration::from_millis(100)),
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

/// The result, and the target rate after each second.
///
/// One at a time: tests in one process share the CPUs with their servers.
fn rates_of(config: TestConfig) -> (TestResult, Vec<f64>) {
    static RUNNING: Mutex<()> = Mutex::new(());
    let _alone = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    let rates = Arc::new(Mutex::new(Vec::new()));
    let seen = rates.clone();
    let hooks = Hooks::new().on_progress(move |p| seen.lock().unwrap().push(p.target_rps));
    let result = run(config, hooks).unwrap();
    let rates = std::mem::take(&mut *rates.lock().unwrap());
    (result, rates)
}

/// Echoes at most `per_second` datagrams, and drops the others.
///
/// It can catch up on a second. When the client or this thread got no CPU for a
/// while, requests arrive in a burst, and none is to be lost for that reason.
fn capped_udp(per_second: f64) -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let burst = per_second;
        let (mut tokens, mut last) = (burst, Instant::now());
        let mut buf = [0; 2048];
        while let Ok((len, peer)) = socket.recv_from(&mut buf) {
            let now = Instant::now();
            tokens = burst.min(tokens + (now - last).as_secs_f64() * per_second);
            last = now;
            if tokens >= 1.0 {
                tokens -= 1.0;
                let _ = socket.send_to(&buf[..len], peer);
            }
        }
    });
    addr
}

/// Answers whatever it receives with `reply`, until `mute_after` has passed
/// since the first request. Then it only reads.
fn going_mute(reply: &'static [u8], mute_after: Duration) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let first = Arc::new(Mutex::new(None));
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let first = first.clone();
            std::thread::spawn(move || {
                while stream.read(&mut [0; 4096]).is_ok_and(|n| n > 0) {
                    let first = *first.lock().unwrap().get_or_insert_with(Instant::now);
                    if first.elapsed() < mute_after {
                        let _ = stream.write_all(reply);
                    }
                }
            });
        }
    });
    addr
}

/// The answers stay fast all the time. Requests do not time out during the test
/// either, so those that were given up are the only sign. None are if the machine
/// was busy and the rate went down for that reason, before all sockets were taken
/// by requests that got lost.
#[test]
fn a_udp_server_at_its_limit_is_not_overloaded_further() {
    const CAPACITY: f64 = 1300.0;
    const SOCKETS: usize = 600;
    let addr = capped_udp(CAPACITY);
    let mut config = latency_limited(format!("udp://{addr}"), 1200.0, 17);
    config.connections.request_timeout = Some(Duration::from_secs(60));
    config.protocol = Some(ProtocolConfig::Udp(UdpProtocolConfig {
        payload: b"hello".to_vec(),
        // More than get lost in a second, or requests would have to wait for a
        // socket, which is latency that can be measured.
        max_sockets: Some(SOCKETS),
        ..Default::default()
    }));
    let (result, rates) = rates_of(config);
    let above = rates.iter().position(|&rate| rate > CAPACITY);
    let above = above.unwrap_or_else(|| panic!("never reached the limit: {rates:?}"));
    assert_eq!(result.timeouts, 0);
    let lost = result.packets_sent - result.packets_received;
    assert!(
        // The last ones may still have been on their way.
        result.packets_given_up > 0 || lost < SOCKETS as u64 * 11 / 10,
        "nothing was given up, {lost} were lost"
    );
    assert!(
        rates[above..].iter().any(|&rate| rate < CAPACITY),
        "never backed off: {rates:?}"
    );
    // Of the answers, and including the time that a request had to wait before it
    // was sent. A busy machine can delay some of them for longer.
    let p90 = result.latency_p90.unwrap();
    assert!(p90 < Duration::from_millis(100), "long waits: {p90:?}");
}

fn assert_backs_off_from_silence(config: TestConfig) {
    let (result, rates) = rates_of(config);
    // In 20 s, 5 connections carry 20 requests that take 5 s each. All others have
    // waited. If one gets a connection just before its time is up, the speed of the
    // machine decides whether it is sent, so either side can be to blame.
    assert!(
        result.unanswered > 200,
        "few requests waited for a connection: {:?}",
        result.counts
    );
    let highest = rates.iter().copied().fold(0.0, f64::max);
    let last = *rates.last().unwrap();
    assert!(last < highest / 2.0, "kept up the load: {rates:?}");
}

#[test]
fn a_tcp_server_that_goes_mute_gets_less_load() {
    let addr = going_mute(b"hello", Duration::from_secs(5));
    let mut config = latency_limited(format!("tcp://{addr}"), 300.0, 25);
    config.connections.max_connections_per_core = Some(5);
    config.protocol = Some(ProtocolConfig::Tcp(TcpProtocolConfig {
        payload: b"hello".to_vec(),
        ..Default::default()
    }));
    assert_backs_off_from_silence(config);
}

#[test]
fn an_http_server_that_goes_mute_gets_less_load() {
    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    let addr = going_mute(reply, Duration::from_secs(5));
    let mut config = latency_limited(format!("http://{addr}/"), 300.0, 25);
    config.connections.max_connections_per_core = Some(5);
    assert_backs_off_from_silence(config);
}

/// Half of the requests go to a server with a full accept queue. Whichever
/// timeout ends them, they have waited for longer than the limit.
#[test]
fn an_http_server_that_does_not_accept_gets_less_load() {
    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    let healthy = going_mute(reply, Duration::from_secs(3600));
    let full = TcpListener::bind("127.0.0.1:0").unwrap();
    // SAFETY: plain system call on a descriptor that is open.
    assert_eq!(unsafe { libc::listen(full.as_raw_fd(), 0) }, 0);
    let addr = full.local_addr().unwrap();
    let fill = |_| TcpStream::connect_timeout(&addr, Duration::from_millis(100));
    let _queued: Vec<_> = (0..4).map(fill).collect();

    let mut config = latency_limited(format!("http://{healthy}/"), 50.0, 12);
    config.targets.push(format!("http://{addr}/"));
    config.connections.connect_timeout = Duration::from_secs(1);
    let (result, rates) = rates_of(config);
    assert!(result.timeouts > 0);
    assert_eq!(result.not_connected, 0);
    let last = *rates.last().unwrap();
    assert!(last < 50.0, "kept up the load: {rates:?}");
}
