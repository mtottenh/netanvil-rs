//! End-to-end: a latency limit takes the load down when a target stops
//! answering, although there is no latency to measure then.
//!
//! The errors themselves are allowed. In each test, requests get stuck in a
//! different place: UDP requests have to give up their socket to others, TCP
//! and HTTP requests wait in vain for one of the few connections, or for the
//! server to accept them.
//!
//! None of this depends on the speed of the machine. The servers count requests
//! instead of measuring time, answers would have to take 10 s to exceed the limit
//! by themselves, and a test goes on until the load is down. How the load settles
//! at the capacity of a target is simulated in netanvil-core.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use netanvil_core::{ProgressUpdate, TestResult, WorkerCommand};
use netanvil_runner::{run, Hooks};
use netanvil_types::{
    ProtocolConfig, RateConfig, TcpProtocolConfig, TestConfig, UdpProtocolConfig,
};

/// Grows by 10% per second from `initial_rps`. Only the latency can stop it.
fn latency_limited(target: String, initial_rps: f64) -> TestConfig {
    let rate: RateConfig = serde_json::from_value(serde_json::json!({ "type": "Adaptive",
        "bounds": { "min_rps": 10.0, "max_rps": 10_000.0 },
        "initial_rps": initial_rps,
        "constraints": [{
            "type": "Threshold", "id": "latency", "metric": "LatencyP99",
            "threshold": 10_000.0, "persistence": 2, "self_caused_cap": 1.5,
        }],
    }))
    .unwrap();
    TestConfig {
        targets: vec![target],
        // Only reached if the test fails. See `run_until_halved`.
        duration: Duration::from_secs(60),
        rate,
        cores: 1,
        timeout: Some(Duration::from_secs(2)),
        drain_timeout: Some(Duration::from_millis(100)),
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

/// Run until the rate is below half of `initial_rps`, and enough requests got stuck
/// to tell why. Fails if that does not happen.
///
/// One at a time: tests in one process share the CPUs with their servers.
fn run_until_halved(
    config: TestConfig,
    initial_rps: f64,
    has_enough: impl Fn(&ProgressUpdate) -> bool + 'static,
) -> TestResult {
    static RUNNING: Mutex<()> = Mutex::new(());
    let _alone = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    let (stop, commands) = flume::unbounded();
    let seen = Rc::new(RefCell::new((false, Vec::new())));
    let progress = seen.clone();
    let hooks = Hooks::new().commands(commands).keep_in_flight_limit();
    let hooks = hooks.on_progress(move |p| {
        let (is_down, rates) = &mut *progress.borrow_mut();
        rates.push(p.target_rps);
        if p.target_rps < initial_rps / 2.0 && has_enough(p) {
            *is_down = true;
            let _ = stop.send(WorkerCommand::Stop);
        }
    });
    let result = run(config, hooks).unwrap();
    let (is_down, rates) = &*seen.borrow();
    assert!(is_down, "kept up the load: {rates:?}, {:?}", result.counts);
    result
}

/// Echoes three of four datagrams.
fn lossy_udp() -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 2048];
        for echoes in [true, true, true, false].into_iter().cycle() {
            let (len, peer) = socket.recv_from(&mut buf).unwrap();
            if echoes {
                let _ = socket.send_to(&buf[..len], peer);
            }
        }
    });
    addr
}

/// Answers the first `answers` requests with `reply`. Then it only reads.
fn going_mute(reply: &'static [u8], answers: usize) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let requests = requests.clone();
            std::thread::spawn(move || {
                while stream.read(&mut [0; 4096]).is_ok_and(|n| n > 0) {
                    if requests.fetch_add(1, SeqCst) < answers {
                        let _ = stream.write_all(reply);
                    }
                }
            });
        }
    });
    addr
}

/// The answers that arrive are fast, and no request times out. So those that gave
/// up their socket to others are the only sign.
#[test]
fn a_udp_server_that_loses_requests_gets_less_load() {
    let mut config = latency_limited(format!("udp://{}", lossy_udp()), 400.0);
    config.timeout = Some(Duration::from_secs(300));
    config.protocol = ProtocolConfig::Udp(UdpProtocolConfig {
        payload: b"hello".to_vec(),
        // More than get lost in a second. Requests that wait for a socket could end
        // without an answer, too, and here none should have to.
        max_sockets: Some(200),
        ..Default::default()
    });
    let result = run_until_halved(config, 400.0, |p| p.packets.given_up >= 50);
    assert_eq!(result.timeouts, 0);
    // A slow machine can make some wait nevertheless.
    assert!(result.counts.unanswered >= result.packets_given_up);
}

/// 5 connections carry 5 requests in 2 s. So if 200 get no answer while the rate
/// goes down, almost all of them have waited for a connection. If one gets it just
/// before its time is up, the speed of the machine decides whether it is sent, so
/// either side can be to blame.
fn assert_backs_off_from_silence(mut config: TestConfig) {
    config.protocol.connections_mut().unwrap().max_connections = Some(5);
    run_until_halved(config, 300.0, |p| p.counts.unanswered >= 200);
}

#[test]
fn a_tcp_server_that_goes_mute_gets_less_load() {
    let addr = going_mute(b"hello", 500);
    let mut config = latency_limited(format!("tcp://{addr}"), 300.0);
    config.protocol = ProtocolConfig::Tcp(TcpProtocolConfig {
        payload: b"hello".to_vec(),
        ..Default::default()
    });
    assert_backs_off_from_silence(config);
}

#[test]
fn an_http_server_that_goes_mute_gets_less_load() {
    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    let addr = going_mute(reply, 500);
    let config = latency_limited(format!("http://{addr}/"), 300.0);
    assert_backs_off_from_silence(config);
}

/// Half of the requests go to a server with a full accept queue. Whichever
/// timeout ends them, they got no answer.
#[test]
fn an_http_server_that_does_not_accept_gets_less_load() {
    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    let healthy = going_mute(reply, usize::MAX);
    let full = TcpListener::bind("127.0.0.1:0").unwrap();
    // SAFETY: plain system call on a descriptor that is open.
    assert_eq!(unsafe { libc::listen(full.as_raw_fd(), 0) }, 0);
    let addr = full.local_addr().unwrap();
    let fill = |_| TcpStream::connect_timeout(&addr, Duration::from_millis(100));
    let _queued: Vec<_> = (0..4).map(fill).collect();

    let mut config = latency_limited(format!("http://{healthy}/"), 50.0);
    config.targets.push(format!("http://{addr}/"));
    config.protocol.http_mut().unwrap().connect_timeout = Duration::from_secs(1);
    let result = run_until_halved(config, 50.0, |p| p.counts.timeouts > 0);
    assert_eq!(result.not_connected, 0);
}
