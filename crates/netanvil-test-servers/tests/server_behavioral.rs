//! Behavioral tests for Phase 1 hardening.
//!
//! These tests verify that the test servers survive sustained load, handle
//! connection storms gracefully, and tolerate transient errors without crashing.
//!
//! The tests measure rates and latencies, so they do not share the machine with
//! each other: all of them are serial, whatever the test runner's thread count.

use std::io::{Read, Write};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use netanvil_core::GenericTestBuilder;
use netanvil_tcp::{
    SimpleTcpGenerator, TcpExecutor, TcpFraming, TcpNoopTransformer, TcpRequestSpec, TcpTestMode,
};
use netanvil_test_servers::ServerConfig;
use netanvil_types::{
    ConnectionPolicy, GenerateError, HttpProtocolConfig, InFlightCap, ProtocolConfig, RateConfig,
    RequestContext, RequestGenerator, RequestTransformer, TestConfig,
};

/// Executor for tests where the client must be a single peer of the server per
/// core, or has too many requests in flight for a socket each.
fn sequenced_udp(request_timeout: Duration) -> netanvil_udp::UdpExecutor {
    netanvil_udp::UdpExecutor::with_config(netanvil_udp::UdpConfig {
        request_timeout,
        matching: netanvil_udp::UdpMatching::Sequenced,
        ..Default::default()
    })
}

/// Datagrams the kernel discarded because the server did not read them in time.
///
/// How many datagrams per second a server can take depends on the machine and
/// on what else runs there. This tells loss for that reason, which the client
/// is right to report, from requests that fail although they were answered.
fn overload_drops(server: std::net::SocketAddr) -> u64 {
    let sockets = std::fs::read_to_string("/proc/net/udp").unwrap();
    let local_port = format!(":{:04X}", server.port());
    sockets
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .filter(|fields| fields[1].ends_with(&local_port))
        .map(|fields| fields[12].parse::<u64>().unwrap())
        .sum()
}

/// More than it takes a slow server to work through a full receive buffer, so
/// that a late reply is not mistaken for a lost one.
const OVERLOAD_TIMEOUT: Duration = Duration::from_secs(10);

/// Assert that hardly any reply is missing other than by [`overload_drops`].
///
/// Counts datagrams rather than failed requests: a request whose reply went
/// missing shortly before the end of the test never fails.
///
/// Drops explain anything, but a server that stopped reading drops everything.
/// So at least `min_answered` requests must have been answered whatever the
/// reason, and the server must still answer when the load is over.
fn assert_only_overload_loss(
    result: &netanvil_core::TestResult,
    server: std::net::SocketAddr,
    min_answered: u64,
) {
    let drops = overload_drops(server);
    let (sent, answered) = (result.packets_sent, result.packets_received);
    assert!(
        (answered + drops) as f64 >= sent as f64 * 0.99,
        "{answered} of {sent} datagrams were answered, but the server only missed {drops}"
    );
    assert!(
        result.total_errors <= sent - answered,
        "{} requests failed, but only {} datagrams got no reply: {:?}",
        result.total_errors,
        sent - answered,
        result.counts
    );
    assert!(
        answered >= min_answered,
        "only {answered} requests were answered, expected {min_answered}; \
         {drops} datagrams were dropped"
    );
    assert_udp_server_is_responsive(server);
}

/// Assert that a datagram from any of several clients is echoed. With one
/// client, only the worker that the kernel picks for it would be checked.
fn assert_udp_server_is_responsive(server: std::net::SocketAddr) {
    for client in 0..16 {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.connect(server).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        // Repeated because the server may still be busy with its backlog.
        let answered = (0..25).any(|_| {
            socket.send(b"\0alive?").unwrap();
            matches!(socket.recv(&mut [0; 64]), Ok(7))
        });
        assert!(answered, "server does not answer client {client}");
    }
}

#[test]
#[serial_test::serial]
fn test_tcp_sustained_load() {
    let server = netanvil_test_servers::tcp::start_tcp_echo();
    let targets = vec![server.addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", server.addr)],
        duration: Duration::from_secs(10),
        rate: RateConfig::Static { rps: 5000.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| TcpExecutor::with_pool(Duration::from_secs(5), 100, ConnectionPolicy::KeepAlive),
        Box::new(move |_| {
            Box::new(
                SimpleTcpGenerator::new(targets.clone(), payload.clone(), TcpFraming::Raw, true)
                    .with_mode(TcpTestMode::RR)
                    .with_request_size(64)
                    .with_response_size(256),
            ) as Box<dyn RequestGenerator<Spec = TcpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(TcpNoopTransformer) as Box<dyn RequestTransformer<Spec = TcpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert_eq!(
        result.total_errors, 0,
        "expected 0 errors under sustained TCP load, got {:?}",
        result.counts
    );
    assert_eq!(result.abandoned_requests, 0);
    // Of 50,000. How many are sent in time depends on the machine.
    assert!(
        result.total_requests >= 10_000,
        "only {} requests were answered",
        result.total_requests
    );
}

/// Without TCP_NODELAY, a reply can be held back until the client has
/// acknowledged the one before, which it may delay by 40 ms.
#[test]
#[serial_test::serial]
fn accepted_connections_have_tcp_nodelay() {
    use std::io::{Read, Write};
    use std::os::fd::BorrowedFd;

    let server = netanvil_test_servers::tcp::start_tcp_echo();
    let mut client = std::net::TcpStream::connect(server.addr).unwrap();
    client.write_all(b"ping").unwrap();
    client.read_exact(&mut [0; 4]).unwrap();

    // The server runs in this process, so its end of the connection is here.
    let peer = client.local_addr().unwrap();
    let nodelay = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .find_map(|entry| {
            let fd = entry.unwrap().file_name().into_string().unwrap();
            // SAFETY: at worst, the number belongs to no file any more or to
            // another one, and then the calls below fail or do not match.
            let fd = unsafe { BorrowedFd::borrow_raw(fd.parse().unwrap()) };
            let socket = socket2::SockRef::from(&fd);
            let is_it = socket.peer_addr().ok()?.as_socket()? == peer;
            is_it.then(|| socket.tcp_nodelay().unwrap())
        });
    assert_eq!(nodelay, Some(true));
}

/// Request-response exchanges in one batch of
/// [`assert_keeps_up_with_a_plain_peer`].
const EXCHANGES: usize = 100;

/// Batches of exchanges with each of the two peers.
const BATCHES: usize = 40;

/// Assert that a server does not hold up even a few of its responses: a batch of
/// exchanges takes no longer than a few times what it takes with a plain
/// blocking peer on the same machine, in the same run.
///
/// The two take turns, and the best batch of each counts, so that a busy moment
/// does not decide.
fn assert_keeps_up_with_a_plain_peer(mut ours: impl FnMut(), mut plain: impl FnMut()) {
    let time = |exchange: &mut dyn FnMut()| {
        let start = std::time::Instant::now();
        for _ in 0..EXCHANGES {
            exchange();
        }
        start.elapsed()
    };
    let (mut our_best, mut plain_best) = (Duration::MAX, Duration::MAX);
    for _ in 0..BATCHES {
        our_best = our_best.min(time(&mut ours));
        plain_best = plain_best.min(time(&mut plain));
    }
    assert!(
        our_best < plain_best * 4 + Duration::from_millis(100),
        "{EXCHANGES} exchanges took {our_best:?}, with a plain peer {plain_best:?}"
    );
}

/// One exchange of 64 bytes for 256.
fn exchange_tcp(stream: &mut std::net::TcpStream) {
    let (request, mut response) = ([1u8; 64], [0u8; 256]);
    stream.write_all(&request).unwrap();
    stream.read_exact(&mut response).unwrap();
}

/// See [`assert_keeps_up_with_a_plain_peer`]. This covers one connection only.
#[test]
#[serial_test::serial]
fn test_tcp_server_keeps_up_with_a_plain_one() {
    let server = netanvil_test_servers::tcp::start_tcp_echo();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let plain_addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_nodelay(true).unwrap();
        let (mut request, response) = ([0u8; 64], [2u8; 256]);
        while stream.read_exact(&mut request).is_ok() {
            stream.write_all(&response).unwrap();
        }
    });
    let connect = |addr| {
        let stream = std::net::TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        stream
    };
    let mut ours = connect(server.addr);
    let header = netanvil_tcp::encode_header(
        &TcpRequestSpec {
            target: server.addr,
            payload: Default::default(),
            framing: TcpFraming::Raw,
            expect_response: true,
            response_max_bytes: 256,
            mode: TcpTestMode::RR,
            request_size: 64,
            response_size: 256,
            latency_us: None,
            error_rate: None,
        },
        false,
    );
    ours.write_all(&header).unwrap();
    let mut plain = connect(plain_addr);

    assert_keeps_up_with_a_plain_peer(|| exchange_tcp(&mut ours), || exchange_tcp(&mut plain));
}

/// An echo of 64 bytes.
fn exchange_udp(socket: &std::net::UdpSocket) {
    let mut reply = [0u8; 64];
    socket.send(&[0u8; 64]).unwrap();
    assert_eq!(socket.recv(&mut reply).expect("no reply"), 64);
}

/// See [`assert_keeps_up_with_a_plain_peer`]. This covers one client only, which
/// has one datagram on the way at a time.
#[test]
#[serial_test::serial]
fn test_udp_server_keeps_up_with_a_plain_one() {
    let server = netanvil_test_servers::udp::start_udp_echo();
    let echo = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let plain_addr = echo.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut datagram = [0u8; 64];
        while let Ok((len, client)) = echo.recv_from(&mut datagram) {
            echo.send_to(&datagram[..len], client).unwrap();
        }
    });
    let connect = |addr| {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.connect(addr).unwrap();
        socket.set_read_timeout(Some(PATIENT)).unwrap();
        socket
    };
    let (ours, plain) = (connect(server.addr), connect(plain_addr));
    assert_keeps_up_with_a_plain_peer(|| exchange_udp(&ours), || exchange_udp(&plain));
}

/// Thousands of short connections are all served, with a limit on how many the
/// server holds at once.
#[test]
#[serial_test::serial]
fn test_tcp_connection_storm() {
    // The server closes connections above its limit at once, which would be
    // errors. Until it notices that one has ended, it still counts it, and may
    // already have the next: if it stalls, up to twice as many as are open.
    // A client that is too slow does not send all requests. They are not errors,
    // unless they wait for a connection until their time is up, so none may wait.
    let max_connections = NonZeroUsize::new(50).unwrap();
    // Nor is it an error of either side that a busy machine takes seconds, so
    // requests are PATIENT.
    let server = netanvil_test_servers::tcp::start_tcp_echo_with_config(ServerConfig {
        max_connections: 2 * max_connections.get(),
        ..Default::default()
    });
    let targets = vec![server.addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", server.addr)],
        duration: Duration::from_secs(5),
        rate: RateConfig::Static { rps: 2000.0 },
        cores: 1,
        drain_timeout: Some(PATIENT),
        timeout: Some(PATIENT),
        max_in_flight: InFlightCap::Limit(max_connections),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            connections: netanvil_types::ConnectionConfig {
                connection_policy: ConnectionPolicy::AlwaysNew,
                ..Default::default()
            },
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        move |_| {
            let policy = ConnectionPolicy::AlwaysNew;
            TcpExecutor::with_pool(PATIENT, max_connections.get(), policy)
        },
        Box::new(move |_| {
            Box::new(
                SimpleTcpGenerator::new(targets.clone(), payload.clone(), TcpFraming::Raw, true)
                    .with_mode(TcpTestMode::RR)
                    .with_request_size(64)
                    .with_response_size(128),
            ) as Box<dyn RequestGenerator<Spec = TcpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(TcpNoopTransformer) as Box<dyn RequestTransformer<Spec = TcpRequestSpec>>
        }),
    )
    .run()
    .expect("server crashed under connection storm — test framework error");

    // No connection was turned away, reset or left unanswered.
    assert_server_failed_none(&result, 500);
}

#[test]
#[serial_test::serial]
fn test_udp_sustained_load() {
    use netanvil_udp::{SimpleUdpGenerator, UdpNoopTransformer, UdpRequestSpec};

    let server = netanvil_test_servers::udp::start_udp_echo();
    let targets = vec![server.addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", server.addr)],
        duration: Duration::from_secs(10),
        rate: RateConfig::Static { rps: 5000.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| sequenced_udp(OVERLOAD_TIMEOUT),
        Box::new(move |_| {
            Box::new(SimpleUdpGenerator::new(
                targets.clone(),
                payload.clone(),
                true,
            )) as Box<dyn RequestGenerator<Spec = UdpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(UdpNoopTransformer) as Box<dyn RequestTransformer<Spec = UdpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert!(
        result.total_requests > 0,
        "expected some UDP requests completed"
    );

    // Half of what was offered.
    assert_only_overload_loss(&result, server.addr, 5_000 * 10 / 2);
}

#[test]
#[serial_test::serial]
fn test_udp_transient_errors_survive() {
    use netanvil_udp::{SimpleUdpGenerator, UdpExecutor, UdpNoopTransformer, UdpRequestSpec};

    let server = netanvil_test_servers::udp::start_udp_echo();
    let targets = vec![server.addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", server.addr)],
        duration: Duration::from_secs(5),
        rate: RateConfig::Static { rps: 1000.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| UdpExecutor::with_timeout(Duration::from_secs(2)),
        Box::new(move |_| {
            Box::new(SimpleUdpGenerator::new(
                targets.clone(),
                payload.clone(),
                true,
            )) as Box<dyn RequestGenerator<Spec = UdpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(UdpNoopTransformer) as Box<dyn RequestTransformer<Spec = UdpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    // Server must stay alive and serve requests.
    assert!(
        result.total_requests > 0,
        "expected requests to succeed after transient errors"
    );
    assert_eq!(
        result.total_errors, 0,
        "expected 0 errors at moderate UDP rate, got {:?}",
        result.counts
    );
}

/// Slow machines must not turn requests into timeouts in the tests below,
/// which are about whether they are answered at all.
const PATIENT: Duration = Duration::from_secs(30);

/// Assert that each request was answered, completely.
///
/// How many requests a machine manages to send in the time is not checked, only
/// that it was enough to mean something.
fn assert_all_answered(result: &netanvil_core::TestResult, response_size: u64, at_least: u64) {
    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
    assert_eq!(result.abandoned_requests, 0, "requests were never answered");
    assert!(
        result.total_requests >= at_least,
        "only {} requests were answered, expected {at_least}",
        result.total_requests
    );
    assert_eq!(
        result.total_bytes_received,
        result.total_requests * response_size,
        "responses were cut short"
    );
}

/// Assert that every failed request is one that the load generator could not
/// issue, for want of a port for example, and return how many were answered.
fn assert_server_failed_none(result: &netanvil_core::TestResult, at_least: u64) -> u64 {
    assert_eq!(result.abandoned_requests, 0, "requests were never answered");
    assert_eq!(
        result.total_errors,
        result.client_errors,
        "{} of {} requests failed, {} of them in the client: {} rejected, {} not connected, \
         {} broken, {} timed out",
        result.total_errors,
        result.total_requests,
        result.client_errors,
        result.rejected,
        result.not_connected,
        result.broken,
        result.timeouts
    );
    let answered = result.total_requests - result.total_errors;
    assert!(
        answered >= at_least,
        "only {answered} requests were answered, expected {at_least}"
    );
    answered
}

/// Counts the requests each core generated.
struct CountingGenerator {
    inner: SimpleTcpGenerator,
    generated: Arc<[AtomicU64; 2]>,
    core: usize,
}

impl RequestGenerator for CountingGenerator {
    type Spec = TcpRequestSpec;

    fn generate(&mut self, context: &RequestContext) -> Result<Self::Spec, GenerateError> {
        self.generated[self.core].fetch_add(1, Ordering::Relaxed);
        self.inner.generate(context)
    }
}

// ---------------------------------------------------------------------------
// Phase 2: Multi-core behavioral tests
// ---------------------------------------------------------------------------

/// All client cores send and all server workers serve, under sustained load.
#[test]
#[serial_test::serial]
fn test_tcp_multicore_throughput() {
    let server = netanvil_test_servers::TestServer::builder()
        .tcp(0)
        .workers(4)
        .pin_cores(false)
        .build();
    let tcp_addr = server.tcp_addr().unwrap();
    let targets = vec![tcp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", tcp_addr)],
        duration: Duration::from_secs(10),
        rate: RateConfig::Static { rps: 10000.0 },
        cores: 2,
        drain_timeout: Some(PATIENT),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };
    let generated: Arc<[AtomicU64; 2]> = Arc::default();
    let by_core = generated.clone();

    let result = GenericTestBuilder::new(
        config,
        |_| TcpExecutor::with_pool(PATIENT, 100, ConnectionPolicy::KeepAlive),
        Box::new(move |core| {
            // The server waits before it answers, so that many requests are in
            // flight and each core needs many connections, which the kernel
            // then spreads over the server's workers.
            let inner =
                SimpleTcpGenerator::new(targets.clone(), payload.clone(), TcpFraming::Raw, true)
                    .with_mode(TcpTestMode::RR)
                    .with_request_size(64)
                    .with_response_size(256)
                    .with_latency_us(5_000);
            Box::new(CountingGenerator {
                inner,
                generated: by_core.clone(),
                core,
            }) as Box<dyn RequestGenerator<Spec = TcpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(TcpNoopTransformer) as Box<dyn RequestTransformer<Spec = TcpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert_all_answered(&result, 256, 2_000);
    for (core, generated) in generated.iter().enumerate() {
        let generated = generated.load(Ordering::Relaxed);
        assert!(
            generated >= result.total_requests / 10,
            "core {core} generated only {generated} of {} requests",
            result.total_requests
        );
    }
    let served: Vec<u64> = server
        .worker_snapshots()
        .iter()
        .map(|worker| worker.requests_completed)
        .collect();
    assert!(
        served.len() == 4 && served.iter().all(|&requests| requests > 0),
        "not every server worker served requests: {served:?}"
    );
    assert!(served.iter().sum::<u64>() >= result.total_requests);
}

#[test]
#[serial_test::serial]
fn test_tcp_multicore_connections_distributed() {
    /// The test is about the server. On a busy machine, connections may wait
    /// for longer than usual.
    const TIMEOUT: Duration = Duration::from_secs(30);
    let server = netanvil_test_servers::TestServer::builder()
        .tcp(0)
        .workers(4)
        .pin_cores(false)
        .build();
    let tcp_addr = server.tcp_addr().unwrap();
    let targets = vec![tcp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", tcp_addr)],
        duration: Duration::from_secs(5),
        rate: RateConfig::Static { rps: 5000.0 },
        cores: 2,
        timeout: Some(TIMEOUT),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            connections: netanvil_types::ConnectionConfig {
                connection_policy: ConnectionPolicy::AlwaysNew,
                ..Default::default()
            },
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| TcpExecutor::with_pool(TIMEOUT, 200, ConnectionPolicy::AlwaysNew),
        Box::new(move |_| {
            Box::new(
                SimpleTcpGenerator::new(targets.clone(), payload.clone(), TcpFraming::Raw, true)
                    .with_mode(TcpTestMode::RR)
                    .with_request_size(64)
                    .with_response_size(128),
            ) as Box<dyn RequestGenerator<Spec = TcpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(TcpNoopTransformer) as Box<dyn RequestTransformer<Spec = TcpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert_eq!(
        result.total_errors, 0,
        "expected 0 errors with distributed connections, got {:?}",
        result.counts
    );
    // The kernel picks a worker by a hash of the client's port, so with
    // thousands of connections each gets about a quarter.
    let accepted: Vec<_> = server
        .worker_snapshots()
        .iter()
        .map(|w| w.connections_accepted)
        .collect();
    let total: u64 = accepted.iter().sum();
    assert_eq!(accepted.len(), 4);
    assert!(
        total >= 1000 && total >= result.total_requests,
        "{accepted:?}"
    );
    assert!(accepted.iter().all(|&n| n >= total / 8), "{accepted:?}");
}

#[test]
#[serial_test::serial]
fn test_udp_multicore_throughput() {
    use netanvil_udp::{SimpleUdpGenerator, UdpNoopTransformer, UdpRequestSpec};

    let server = netanvil_test_servers::TestServer::builder()
        .udp(0)
        .workers(4)
        .pin_cores(false)
        .build();
    let udp_addr = server.udp_addr().unwrap();
    let targets = vec![udp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", udp_addr)],
        duration: Duration::from_secs(10),
        rate: RateConfig::Static { rps: 10000.0 },
        cores: 2,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| sequenced_udp(OVERLOAD_TIMEOUT),
        Box::new(move |_| {
            Box::new(SimpleUdpGenerator::new(
                targets.clone(),
                payload.clone(),
                true,
            )) as Box<dyn RequestGenerator<Spec = UdpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(UdpNoopTransformer) as Box<dyn RequestTransformer<Spec = UdpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert!(
        result.total_requests > 0,
        "expected some UDP requests completed"
    );

    // Enough to mean something: how much a machine manages is not checked.
    assert_only_overload_loss(&result, udp_addr, 1_000);
}

#[test]
#[serial_test::serial]
fn test_backward_compat_single_worker() {
    let server = netanvil_test_servers::tcp::start_tcp_echo();
    let targets = vec![server.addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", server.addr)],
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 1000.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| TcpExecutor::with_pool(Duration::from_secs(5), 100, ConnectionPolicy::KeepAlive),
        Box::new(move |_| {
            Box::new(
                SimpleTcpGenerator::new(targets.clone(), payload.clone(), TcpFraming::Raw, true)
                    .with_mode(TcpTestMode::RR)
                    .with_request_size(64)
                    .with_response_size(256),
            ) as Box<dyn RequestGenerator<Spec = TcpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(TcpNoopTransformer) as Box<dyn RequestTransformer<Spec = TcpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert_eq!(
        result.total_errors, 0,
        "expected 0 errors with backward-compat single worker, got {:?}",
        result.counts
    );
    assert!(
        result.total_requests > 0,
        "expected some requests completed"
    );
}

// ---------------------------------------------------------------------------
// Phase 3: Buffer management behavioral tests
// ---------------------------------------------------------------------------

/// Large responses over reused connections arrive whole, for a sustained time,
/// and nothing holds every one of them up.
#[test]
#[serial_test::serial]
fn test_tcp_large_payload_sustained() {
    let server = netanvil_test_servers::TestServer::builder()
        .tcp(0)
        .workers(2)
        .pin_cores(false)
        .build();
    let tcp_addr = server.tcp_addr().unwrap();
    let targets = vec![tcp_addr];
    let payload = vec![0u8; 1024];

    let config = TestConfig {
        targets: vec![format!("{}", tcp_addr)],
        duration: Duration::from_secs(15),
        rate: RateConfig::Static { rps: 2000.0 },
        cores: 2,
        drain_timeout: Some(PATIENT),
        // One exchange at a time per core: a machine that cannot keep up with
        // the rate then skips requests instead of queueing them, and the time
        // of one exchange stays that of one exchange.
        max_in_flight: InFlightCap::Limit(NonZeroUsize::MIN),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| TcpExecutor::with_pool(PATIENT, 100, ConnectionPolicy::KeepAlive),
        Box::new(move |_| {
            Box::new(
                SimpleTcpGenerator::new(targets.clone(), payload.clone(), TcpFraming::Raw, true)
                    .with_mode(TcpTestMode::RR)
                    .with_request_size(1024)
                    .with_response_size(65536),
            ) as Box<dyn RequestGenerator<Spec = TcpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(TcpNoopTransformer) as Box<dyn RequestTransformer<Spec = TcpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert_all_answered(&result, 65536, 1_000);
    // A busy machine delays many requests, but not every one. Something that
    // holds up each exchange (a delayed acknowledgement, say) also delays the
    // fastest tenth.
    let fast = Duration::from_nanos(result.histograms.service_time.value_at_quantile(0.1));
    assert!(
        fast < Duration::from_millis(20),
        "even the fastest tenth of the requests took {fast:?} (expected < 20ms)"
    );
}

#[test]
#[serial_test::serial]
fn test_tcp_source_sustained() {
    let server = netanvil_test_servers::TestServer::builder()
        .tcp(0)
        .workers(2)
        .pin_cores(false)
        .build();
    let tcp_addr = server.tcp_addr().unwrap();
    let targets = vec![tcp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", tcp_addr)],
        duration: Duration::from_secs(10),
        rate: RateConfig::Static { rps: 500.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| TcpExecutor::with_pool(Duration::from_secs(5), 100, ConnectionPolicy::KeepAlive),
        Box::new(move |_| {
            Box::new(
                SimpleTcpGenerator::new(targets.clone(), payload.clone(), TcpFraming::Raw, true)
                    .with_mode(TcpTestMode::Source)
                    .with_response_size(65536),
            ) as Box<dyn RequestGenerator<Spec = TcpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(TcpNoopTransformer) as Box<dyn RequestTransformer<Spec = TcpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert_eq!(
        result.total_errors, 0,
        "expected 0 errors in SOURCE mode, got {:?}",
        result.counts
    );
    assert!(
        result.total_requests > 0,
        "expected some SOURCE requests completed"
    );
}

#[test]
#[serial_test::serial]
fn test_udp_small_packet_flood() {
    use netanvil_udp::{SimpleUdpGenerator, UdpNoopTransformer, UdpRequestSpec};

    let server = netanvil_test_servers::TestServer::builder()
        .udp(0)
        .workers(4)
        .pin_cores(false)
        .build();
    let udp_addr = server.udp_addr().unwrap();
    let targets = vec![udp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", udp_addr)],
        duration: Duration::from_secs(10),
        rate: RateConfig::Static { rps: 30000.0 },
        cores: 2,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| sequenced_udp(OVERLOAD_TIMEOUT),
        Box::new(move |_| {
            Box::new(SimpleUdpGenerator::new(
                targets.clone(),
                payload.clone(),
                true,
            )) as Box<dyn RequestGenerator<Spec = UdpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(UdpNoopTransformer) as Box<dyn RequestTransformer<Spec = UdpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert!(
        result.total_requests > 0,
        "expected some UDP requests completed"
    );

    // This is meant to be more than a busy machine can take, and most of it may
    // be dropped. It is still a lot that has to be answered.
    assert_only_overload_loss(&result, udp_addr, 10_000);
}

/// Validates that server-generated write buffers contain non-zero data
/// (PRNG fill is working, not sending all-zeros).
#[compio::test]
#[serial_test::serial]
async fn test_response_data_has_entropy() {
    use compio::buf::BufResult;
    use compio::io::{AsyncReadExt, AsyncWriteExt};
    use netanvil_test_servers::protocol;

    let server = netanvil_test_servers::tcp::start_tcp_echo();

    let stream = compio::net::TcpStream::connect(server.addr).await.unwrap();
    let mut stream = stream;

    // Send v2 protocol header: RR mode, request_size=64, response_size=256
    let mut header = vec![0u8; protocol::HEADER_MIN];
    header[0] = protocol::VERSION_V2;
    header[1] = protocol::HEADER_MIN as u8;
    header[2] = protocol::MODE_RR;
    header[3] = 0; // no flags
                   // request_size = 64 (big-endian u16 at offset 4..6)
    header[4] = 0;
    header[5] = 64;
    // response_size = 256 (big-endian u32 at offset 6..10)
    header[6] = 0;
    header[7] = 0;
    header[8] = 1;
    header[9] = 0;
    let BufResult(result, _) = stream.write_all(header).await;
    result.unwrap();

    // Send 64 bytes of request payload
    let request = vec![0xABu8; 64];
    let BufResult(result, _) = stream.write_all(request).await;
    result.unwrap();

    // Read 256 bytes of response
    let response = vec![0u8; 256];
    let BufResult(result, response) = stream.read_exact(response).await;
    result.unwrap();

    // Assert response is not all zeros
    let nonzero_count = response.iter().filter(|&&b| b != 0).count();
    assert!(
        nonzero_count > 100,
        "response should contain PRNG data, not zeros. \
         Only {} of 256 bytes are non-zero",
        nonzero_count
    );

    // Assert reasonable entropy: count unique byte values
    let mut seen = [false; 256];
    for &b in &response {
        seen[b as usize] = true;
    }
    let unique_values = seen.iter().filter(|&&s| s).count();
    assert!(
        unique_values > 50,
        "response should have reasonable entropy. Only {} unique byte values in 256 bytes",
        unique_values
    );
}

// ---------------------------------------------------------------------------
// Phase 4: Connected UDP behavioral tests
// ---------------------------------------------------------------------------

#[test]
#[serial_test::serial]
fn test_udp_connected_throughput() {
    use netanvil_udp::{SimpleUdpGenerator, UdpExecutor, UdpNoopTransformer, UdpRequestSpec};

    // Connected mode uses spawned handler tasks per client, which adds compio
    // scheduling overhead on loopback. Keep RPS moderate — the value of connected
    // sockets is kernel-level demuxing at scale, not raw PPS on loopback.
    let server = netanvil_test_servers::TestServer::builder()
        .udp(0)
        .workers(2)
        .pin_cores(false)
        .udp_idle_timeout(30)
        .build();
    let udp_addr = server.udp_addr().unwrap();
    let targets = vec![udp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", udp_addr)],
        duration: Duration::from_secs(10),
        rate: RateConfig::Static { rps: 5000.0 },
        cores: 2,
        // Each request in flight has a socket, and a lost one keeps it until
        // the timeout.
        max_in_flight: InFlightCap::Limit(NonZeroUsize::new(200).unwrap()),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        // A client that is out of sockets gives up on replies that are slow to
        // come. Here each request waits for its reply as long as it takes.
        |_| {
            UdpExecutor::with_config(netanvil_udp::UdpConfig {
                request_timeout: OVERLOAD_TIMEOUT,
                loss_timeout: OVERLOAD_TIMEOUT,
                ..Default::default()
            })
        },
        Box::new(move |_| {
            Box::new(SimpleUdpGenerator::new(
                targets.clone(),
                payload.clone(),
                true,
            )) as Box<dyn RequestGenerator<Spec = UdpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(UdpNoopTransformer) as Box<dyn RequestTransformer<Spec = UdpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert_only_overload_loss(&result, udp_addr, 1_000);
}

#[test]
#[serial_test::serial]
fn test_udp_connected_idle_cleanup() {
    use netanvil_udp::{SimpleUdpGenerator, UdpExecutor, UdpNoopTransformer, UdpRequestSpec};

    let server = netanvil_test_servers::TestServer::builder()
        .udp(0)
        .workers(1)
        .pin_cores(false)
        .udp_idle_timeout(3) // 3 second idle timeout
        .build();
    let udp_addr = server.udp_addr().unwrap();

    // First run
    {
        let targets = vec![udp_addr];
        let payload = vec![0u8; 64];
        let config = TestConfig {
            targets: vec![format!("{}", udp_addr)],
            duration: Duration::from_secs(2),
            rate: RateConfig::Static { rps: 1000.0 },
            cores: 1,
            protocol: ProtocolConfig::Http(HttpProtocolConfig {
                error_threshold: 0,
                ..Default::default()
            }),
            ..Default::default()
        };

        let result = GenericTestBuilder::new(
            config,
            |_| UdpExecutor::with_timeout(Duration::from_secs(2)),
            Box::new(move |_| {
                Box::new(SimpleUdpGenerator::new(
                    targets.clone(),
                    payload.clone(),
                    true,
                )) as Box<dyn RequestGenerator<Spec = UdpRequestSpec>>
            }),
            Box::new(|_| {
                Box::new(UdpNoopTransformer) as Box<dyn RequestTransformer<Spec = UdpRequestSpec>>
            }),
        )
        .run()
        .expect("first run failed");

        assert!(
            result.total_requests > 0,
            "first run should complete requests"
        );
        assert_eq!(
            result.total_errors, 0,
            "expected 0 errors on first run, got {:?}",
            result.counts
        );
    }

    // Wait for idle timeout to expire — connected sockets should be cleaned up.
    std::thread::sleep(Duration::from_secs(5));

    // Second run — new client, should work fine after cleanup.
    {
        let targets = vec![udp_addr];
        let payload = vec![0u8; 64];
        let config = TestConfig {
            targets: vec![format!("{}", udp_addr)],
            duration: Duration::from_secs(2),
            rate: RateConfig::Static { rps: 1000.0 },
            cores: 1,
            protocol: ProtocolConfig::Http(HttpProtocolConfig {
                error_threshold: 0,
                ..Default::default()
            }),
            ..Default::default()
        };

        let result = GenericTestBuilder::new(
            config,
            |_| UdpExecutor::with_timeout(Duration::from_secs(2)),
            Box::new(move |_| {
                Box::new(SimpleUdpGenerator::new(
                    targets.clone(),
                    payload.clone(),
                    true,
                )) as Box<dyn RequestGenerator<Spec = UdpRequestSpec>>
            }),
            Box::new(|_| {
                Box::new(UdpNoopTransformer) as Box<dyn RequestTransformer<Spec = UdpRequestSpec>>
            }),
        )
        .run()
        .expect("second run failed");

        assert!(
            result.total_requests > 0,
            "second run should complete requests after idle cleanup"
        );
        assert_eq!(
            result.total_errors, 0,
            "expected 0 errors on second run after idle cleanup, got {:?}",
            result.counts
        );
    }
}

#[test]
#[serial_test::serial]
fn test_udp_connected_multi_client() {
    use netanvil_udp::{SimpleUdpGenerator, UdpExecutor, UdpNoopTransformer, UdpRequestSpec};

    let server = netanvil_test_servers::TestServer::builder()
        .udp(0)
        .workers(2)
        .pin_cores(false)
        .udp_idle_timeout(30)
        .build();
    let udp_addr = server.udp_addr().unwrap();

    // Run two sequential netanvil runs (each gets different source ports).
    for run in 1..=2 {
        let targets = vec![udp_addr];
        let payload = vec![0u8; 64];
        let config = TestConfig {
            targets: vec![format!("{}", udp_addr)],
            duration: Duration::from_secs(3),
            rate: RateConfig::Static { rps: 5000.0 },
            cores: 1,
            protocol: ProtocolConfig::Http(HttpProtocolConfig {
                error_threshold: 0,
                ..Default::default()
            }),
            ..Default::default()
        };

        let result = GenericTestBuilder::new(
            config,
            |_| UdpExecutor::with_timeout(Duration::from_secs(2)),
            Box::new(move |_| {
                Box::new(SimpleUdpGenerator::new(
                    targets.clone(),
                    payload.clone(),
                    true,
                )) as Box<dyn RequestGenerator<Spec = UdpRequestSpec>>
            }),
            Box::new(|_| {
                Box::new(UdpNoopTransformer) as Box<dyn RequestTransformer<Spec = UdpRequestSpec>>
            }),
        )
        .run()
        .unwrap_or_else(|e| panic!("run {run} failed: {e}"));

        assert!(
            result.total_requests > 0,
            "run {run}: expected some requests completed"
        );
        let loss_rate = result.total_errors as f64 / result.total_requests as f64;
        assert!(
            loss_rate < 0.01,
            "run {run}: requests failed: {:?}",
            result.counts
        );
    }
}

#[test]
#[serial_test::serial]
fn test_backward_compat_udp_unconnected() {
    use netanvil_udp::{SimpleUdpGenerator, UdpExecutor, UdpNoopTransformer, UdpRequestSpec};

    // Use the old start_udp_echo() API — defaults to unconnected mode.
    let server = netanvil_test_servers::udp::start_udp_echo();
    let targets = vec![server.addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", server.addr)],
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 1000.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| UdpExecutor::with_timeout(Duration::from_secs(2)),
        Box::new(move |_| {
            Box::new(SimpleUdpGenerator::new(
                targets.clone(),
                payload.clone(),
                true,
            )) as Box<dyn RequestGenerator<Spec = UdpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(UdpNoopTransformer) as Box<dyn RequestTransformer<Spec = UdpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert_eq!(
        result.total_errors, 0,
        "expected 0 errors with unconnected UDP backward compat, got {:?}",
        result.counts
    );
    assert!(
        result.total_requests > 0,
        "expected some requests completed"
    );
}

// ---------------------------------------------------------------------------
// Phase 5: Server-side metrics behavioral tests
// ---------------------------------------------------------------------------

#[test]
#[serial_test::serial]
fn test_server_metrics_match_client() {
    let server = netanvil_test_servers::TestServer::builder()
        .tcp(0)
        .workers(2)
        .pin_cores(false)
        .build();
    let tcp_addr = server.tcp_addr().unwrap();
    let targets = vec![tcp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", tcp_addr)],
        duration: Duration::from_secs(10),
        rate: RateConfig::Static { rps: 5000.0 },
        cores: 2,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| TcpExecutor::with_pool(Duration::from_secs(5), 100, ConnectionPolicy::KeepAlive),
        Box::new(move |_| {
            Box::new(
                SimpleTcpGenerator::new(targets.clone(), payload.clone(), TcpFraming::Raw, true)
                    .with_mode(TcpTestMode::RR)
                    .with_request_size(64)
                    .with_response_size(256),
            ) as Box<dyn RequestGenerator<Spec = TcpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(TcpNoopTransformer) as Box<dyn RequestTransformer<Spec = TcpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    // Give server time to process final connections
    std::thread::sleep(Duration::from_millis(500));

    let metrics = server.metrics_snapshot();

    // Server requests_completed within 1% of client total_requests
    let ratio = metrics.requests_completed as f64 / result.total_requests as f64;
    assert!(
        (0.99..=1.01).contains(&ratio),
        "requests mismatch: server={}, client={}, ratio={:.2}",
        metrics.requests_completed,
        result.total_requests,
        ratio
    );

    // Server bytes_sent within 1% of expected (total_requests * 256)
    let expected_bytes_sent = result.total_requests * 256;
    let bytes_sent_ratio = metrics.bytes_sent as f64 / expected_bytes_sent as f64;
    assert!(
        (0.99..=1.01).contains(&bytes_sent_ratio),
        "bytes_sent mismatch: server={}, expected={}, ratio={:.2}",
        metrics.bytes_sent,
        expected_bytes_sent,
        bytes_sent_ratio
    );

    // Server bytes_received within 1% of expected (total_requests * 64)
    let expected_bytes_received = result.total_requests * 64;
    let bytes_received_ratio = metrics.bytes_received as f64 / expected_bytes_received as f64;
    assert!(
        (0.99..=1.01).contains(&bytes_received_ratio),
        "bytes_received mismatch: server={}, expected={}, ratio={:.2}",
        metrics.bytes_received,
        expected_bytes_received,
        bytes_received_ratio
    );
}

#[test]
#[serial_test::serial]
fn test_server_metrics_connections_tracked() {
    let server = netanvil_test_servers::TestServer::builder()
        .tcp(0)
        .workers(1)
        .pin_cores(false)
        .build();
    let tcp_addr = server.tcp_addr().unwrap();
    let targets = vec![tcp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", tcp_addr)],
        duration: Duration::from_secs(5),
        rate: RateConfig::Static { rps: 1000.0 },
        cores: 1,
        timeout: Some(Duration::from_secs(2)),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            connections: netanvil_types::ConnectionConfig {
                connection_policy: ConnectionPolicy::AlwaysNew,
                ..Default::default()
            },
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| TcpExecutor::with_pool(Duration::from_secs(2), 200, ConnectionPolicy::AlwaysNew),
        Box::new(move |_| {
            Box::new(
                SimpleTcpGenerator::new(targets.clone(), payload.clone(), TcpFraming::Raw, true)
                    .with_mode(TcpTestMode::RR)
                    .with_request_size(64)
                    .with_response_size(128),
            ) as Box<dyn RequestGenerator<Spec = TcpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(TcpNoopTransformer) as Box<dyn RequestTransformer<Spec = TcpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    // Give server time to close all connections
    std::thread::sleep(Duration::from_millis(500));

    let metrics = server.metrics_snapshot();

    assert!(
        metrics.connections_accepted >= result.total_requests,
        "connections_accepted ({}) should be >= total_requests ({})",
        metrics.connections_accepted,
        result.total_requests
    );

    assert_eq!(
        metrics.connections_active, 0,
        "connections_active should be 0 after test, got {}",
        metrics.connections_active
    );
}

#[test]
#[serial_test::serial]
fn test_server_metrics_udp_datagrams() {
    use netanvil_udp::{SimpleUdpGenerator, UdpNoopTransformer, UdpRequestSpec};

    let server = netanvil_test_servers::TestServer::builder()
        .udp(0)
        .workers(2)
        .pin_cores(false)
        .build();
    let udp_addr = server.udp_addr().unwrap();
    let targets = vec![udp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", udp_addr)],
        duration: Duration::from_secs(5),
        rate: RateConfig::Static { rps: 10000.0 },
        cores: 2,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        // One socket per core, so that every request is one datagram sent.
        |_| sequenced_udp(OVERLOAD_TIMEOUT),
        Box::new(move |_| {
            Box::new(SimpleUdpGenerator::new(
                targets.clone(),
                payload.clone(),
                true,
            )) as Box<dyn RequestGenerator<Spec = UdpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(UdpNoopTransformer) as Box<dyn RequestTransformer<Spec = UdpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    std::thread::sleep(Duration::from_millis(500));

    let metrics = server.metrics_snapshot();

    assert_udp_server_is_responsive(udp_addr);
    assert!(
        metrics.datagrams_received >= 1_000,
        "the server only read {} datagrams",
        metrics.datagrams_received
    );

    // The server counted >= 99% of what the client sent, or was too slow to
    // read it, and nothing that was not sent.
    let arrived = metrics.datagrams_received + overload_drops(udp_addr);
    assert!(
        arrived as f64 >= result.packets_sent as f64 * 0.99,
        "datagrams_received ({}) should be >= 99% of those sent ({})",
        metrics.datagrams_received,
        result.packets_sent
    );
    assert!(
        metrics.datagrams_received <= result.packets_sent,
        "datagrams_received ({}) exceeds those sent ({})",
        metrics.datagrams_received,
        result.packets_sent
    );

    // datagrams_sent within 1% of datagrams_received (echo sends one per recv)
    let recv = metrics.datagrams_received as f64;
    let sent = metrics.datagrams_sent as f64;
    let ratio = if recv > 0.0 { sent / recv } else { 0.0 };
    assert!(
        (0.99..=1.01).contains(&ratio),
        "datagrams_sent ({}) should be within 1% of datagrams_received ({}), ratio={:.2}",
        metrics.datagrams_sent,
        metrics.datagrams_received,
        ratio
    );
}

#[test]
#[serial_test::serial]
fn test_server_metrics_snapshot_accessible() {
    let server = netanvil_test_servers::TestServer::builder()
        .tcp(0)
        .workers(1)
        .pin_cores(false)
        .build();
    let tcp_addr = server.tcp_addr().unwrap();
    let targets = vec![tcp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", tcp_addr)],
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 500.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let _result = GenericTestBuilder::new(
        config,
        |_| TcpExecutor::with_pool(Duration::from_secs(5), 100, ConnectionPolicy::KeepAlive),
        Box::new(move |_| {
            Box::new(
                SimpleTcpGenerator::new(targets.clone(), payload.clone(), TcpFraming::Raw, true)
                    .with_mode(TcpTestMode::RR)
                    .with_request_size(64)
                    .with_response_size(256),
            ) as Box<dyn RequestGenerator<Spec = TcpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(TcpNoopTransformer) as Box<dyn RequestTransformer<Spec = TcpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    let metrics = server.metrics_snapshot();

    assert!(
        metrics.requests_completed > 0,
        "expected non-zero requests_completed, got {}",
        metrics.requests_completed
    );
    assert!(
        metrics.bytes_sent > 0,
        "expected non-zero bytes_sent, got {}",
        metrics.bytes_sent
    );
    assert!(
        metrics.bytes_received > 0,
        "expected non-zero bytes_received, got {}",
        metrics.bytes_received
    );
}

// ---------------------------------------------------------------------------
// Phase 6A: v2 Protocol Header + CRR Mode + TCP Injection
// ---------------------------------------------------------------------------

#[test]
#[serial_test::serial]
fn test_crr_mode() {
    let server = netanvil_test_servers::TestServer::builder()
        .tcp(0)
        .workers(2)
        .pin_cores(false)
        .build();
    let tcp_addr = server.tcp_addr().unwrap();
    let targets = vec![tcp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", tcp_addr)],
        duration: Duration::from_secs(5),
        rate: RateConfig::Static { rps: 3000.0 },
        cores: 2,
        drain_timeout: Some(PATIENT),
        timeout: Some(PATIENT),
        max_in_flight: InFlightCap::Limit(NonZeroUsize::new(50).unwrap()),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            connections: netanvil_types::ConnectionConfig {
                connection_policy: ConnectionPolicy::AlwaysNew,
                // A machine that cannot keep up skips requests instead of piling up
                // connections.
                ..Default::default()
            },
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| TcpExecutor::with_pool(PATIENT, 200, ConnectionPolicy::AlwaysNew),
        Box::new(move |_| {
            Box::new(
                SimpleTcpGenerator::new(targets.clone(), payload.clone(), TcpFraming::Raw, true)
                    .with_mode(TcpTestMode::CRR)
                    .with_request_size(64)
                    .with_response_size(128),
            ) as Box<dyn RequestGenerator<Spec = TcpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(TcpNoopTransformer) as Box<dyn RequestTransformer<Spec = TcpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    let answered = assert_server_failed_none(&result, 500);

    // CRR = one connection per request, save for those that the client could
    // not open.
    std::thread::sleep(Duration::from_millis(500));
    let metrics = server.metrics_snapshot();
    assert!(
        (answered..=result.total_requests).contains(&metrics.connections_accepted),
        "CRR: {} connections for {answered} answered of {} requests",
        metrics.connections_accepted,
        result.total_requests
    );
}

#[test]
#[serial_test::serial]
fn test_v2_backward_compat() {
    // v2 header with standard RR mode and no injection flags should behave
    // identically to the old v1 header.
    let server = netanvil_test_servers::TestServer::builder()
        .tcp(0)
        .workers(2)
        .pin_cores(false)
        .build();
    let tcp_addr = server.tcp_addr().unwrap();
    let targets = vec![tcp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", tcp_addr)],
        duration: Duration::from_secs(5),
        rate: RateConfig::Static { rps: 5000.0 },
        cores: 2,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| TcpExecutor::with_pool(Duration::from_secs(5), 100, ConnectionPolicy::KeepAlive),
        Box::new(move |_| {
            Box::new(
                SimpleTcpGenerator::new(targets.clone(), payload.clone(), TcpFraming::Raw, true)
                    .with_mode(TcpTestMode::RR)
                    .with_request_size(64)
                    .with_response_size(256),
            ) as Box<dyn RequestGenerator<Spec = TcpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(TcpNoopTransformer) as Box<dyn RequestTransformer<Spec = TcpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert_eq!(
        result.total_errors, 0,
        "expected 0 errors with v2 RR mode, got {:?}",
        result.counts
    );
    assert!(
        result.total_requests > 0,
        "expected some requests completed with v2 header"
    );
}

#[test]
#[serial_test::serial]
fn test_latency_injection() {
    let server = netanvil_test_servers::TestServer::builder()
        .tcp(0)
        .workers(1)
        .pin_cores(false)
        .build();
    let tcp_addr = server.tcp_addr().unwrap();
    let targets = vec![tcp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", tcp_addr)],
        duration: Duration::from_secs(5),
        rate: RateConfig::Static { rps: 1000.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| TcpExecutor::with_pool(Duration::from_secs(5), 100, ConnectionPolicy::KeepAlive),
        Box::new(move |_| {
            Box::new(
                SimpleTcpGenerator::new(targets.clone(), payload.clone(), TcpFraming::Raw, true)
                    .with_mode(TcpTestMode::RR)
                    .with_request_size(64)
                    .with_response_size(256)
                    .with_latency_us(5000), // 5ms injection
            ) as Box<dyn RequestGenerator<Spec = TcpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(TcpNoopTransformer) as Box<dyn RequestTransformer<Spec = TcpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert_eq!(
        result.total_errors, 0,
        "expected 0 errors with latency injection, got {:?}",
        result.counts
    );
    assert!(
        result.total_requests > 0,
        "expected some requests completed"
    );
    // p50 should reflect the 5ms injection floor.
    assert!(
        result.latency_p50 >= Some(Duration::from_millis(5)),
        "p50 latency should be >= 5ms with 5ms injection, got {:?}",
        result.latency_p50
    );
    assert!(
        result.latency_p50.unwrap() < Duration::from_millis(25),
        "p50 latency should be < 25ms (bounded above injection), got {:?}",
        result.latency_p50
    );
}

#[test]
#[serial_test::serial]
fn test_error_injection() {
    let server = netanvil_test_servers::TestServer::builder()
        .tcp(0)
        .workers(1)
        .pin_cores(false)
        .build();
    let tcp_addr = server.tcp_addr().unwrap();
    let targets = vec![tcp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", tcp_addr)],
        duration: Duration::from_secs(10),
        rate: RateConfig::Static { rps: 2000.0 },
        cores: 1,
        timeout: Some(Duration::from_secs(5)),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            connections: netanvil_types::ConnectionConfig {
                connection_policy: ConnectionPolicy::AlwaysNew,
                ..Default::default()
            },
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| TcpExecutor::with_pool(Duration::from_secs(5), 200, ConnectionPolicy::AlwaysNew),
        Box::new(move |_| {
            Box::new(
                SimpleTcpGenerator::new(targets.clone(), payload.clone(), TcpFraming::Raw, true)
                    .with_mode(TcpTestMode::RR)
                    .with_request_size(64)
                    .with_response_size(256)
                    .with_error_rate(1000), // 10% error rate
            ) as Box<dyn RequestGenerator<Spec = TcpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(TcpNoopTransformer) as Box<dyn RequestTransformer<Spec = TcpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert!(
        result.total_requests > 0,
        "expected some requests completed"
    );

    // With 10% error injection, observed error rate should be between 8% and 12%.
    // Requests that a busy machine never sent say nothing about the server.
    let not_sent = result.counts.client_errors;
    let sent = result.total_requests - not_sent;
    let error_rate = (result.total_errors - not_sent) as f64 / sent as f64;
    assert!(
        (0.08..=0.12).contains(&error_rate),
        "error rate should be between 8% and 12% with 10% injection, got {:.1}%: {:?}",
        error_rate * 100.0,
        result.counts
    );
}

// ---------------------------------------------------------------------------
// Phase 6C: UDP Protocol Modes
// ---------------------------------------------------------------------------

/// Build a v2 protocol header for UDP datagrams.
fn build_udp_protocol_header(
    mode: u8,
    request_size: u16,
    response_size: u32,
    latency_us: Option<u32>,
    error_rate: Option<u32>,
) -> Vec<u8> {
    use netanvil_test_servers::protocol;

    let mut flags: u8 = 0;
    let mut header_len = protocol::HEADER_MIN;
    if latency_us.is_some() {
        flags |= protocol::FLAG_LATENCY;
        header_len += 4;
    }
    if error_rate.is_some() {
        flags |= protocol::FLAG_ERROR;
        header_len += 4;
    }

    let mut buf = Vec::with_capacity(header_len);
    buf.push(protocol::VERSION_V2);
    buf.push(header_len as u8);
    buf.push(mode);
    buf.push(flags);
    buf.extend_from_slice(&request_size.to_be_bytes());
    buf.extend_from_slice(&response_size.to_be_bytes());
    if let Some(lat) = latency_us {
        buf.extend_from_slice(&lat.to_be_bytes());
    }
    if let Some(err) = error_rate {
        buf.extend_from_slice(&err.to_be_bytes());
    }
    buf
}

#[compio::test]
#[serial_test::serial]
async fn test_udp_rr_unconnected() {
    use compio::buf::BufResult;
    use netanvil_test_servers::protocol;

    let server = netanvil_test_servers::udp::start_udp_echo();
    let socket = compio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // Send datagram with RR header: response_size=128
    let mut payload = build_udp_protocol_header(protocol::MODE_RR, 64, 128, None, None);
    payload.extend_from_slice(&[0xAB; 64]); // request body

    let BufResult(result, _) = socket.send_to(payload, server.addr).await;
    result.unwrap();

    // Should receive a 128-byte response.
    let recv_buf = vec![0u8; 256];
    let recv_result =
        compio::time::timeout(Duration::from_secs(2), socket.recv_from(recv_buf)).await;
    let BufResult(Ok((n, _)), _) = recv_result.unwrap() else {
        panic!("recv failed");
    };
    assert_eq!(n, 128, "RR response should be 128 bytes, got {}", n);
}

#[compio::test]
#[serial_test::serial]
async fn test_udp_rr_connected() {
    use compio::buf::BufResult;
    use netanvil_test_servers::protocol;

    let server = netanvil_test_servers::udp::start_udp_echo_with_config(
        netanvil_test_servers::ServerConfig {
            addr: "127.0.0.1:0".to_string(),
            udp_idle_timeout_secs: 30,
            ..netanvil_test_servers::ServerConfig::udp_default()
        },
    );
    let socket = compio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // First datagram: RR header with response_size=256
    let mut payload = build_udp_protocol_header(protocol::MODE_RR, 64, 256, None, None);
    payload.extend_from_slice(&[0xAB; 64]);

    let BufResult(result, _) = socket.send_to(payload, server.addr).await;
    result.unwrap();

    // First response from listener: 256 bytes.
    let recv_buf = vec![0u8; 512];
    let recv_result =
        compio::time::timeout(Duration::from_secs(2), socket.recv_from(recv_buf)).await;
    let BufResult(Ok((n, _)), _) = recv_result.unwrap() else {
        panic!("recv failed");
    };
    assert_eq!(n, 256, "first RR response should be 256 bytes, got {}", n);

    // Wait for connected handler to be ready.
    compio::time::sleep(Duration::from_millis(50)).await;

    // Subsequent datagrams (no header) should still get response_size responses
    // since the session mode is stored.
    let payload2 = vec![0xCD; 64];
    let BufResult(result, _) = socket.send_to(payload2, server.addr).await;
    result.unwrap();

    let recv_buf = vec![0u8; 512];
    let recv_result =
        compio::time::timeout(Duration::from_secs(2), socket.recv_from(recv_buf)).await;
    let BufResult(Ok((n, _)), _) = recv_result.unwrap() else {
        panic!("second recv failed");
    };
    assert_eq!(
        n, 256,
        "subsequent RR response should be 256 bytes, got {}",
        n
    );
}

#[compio::test]
#[serial_test::serial]
async fn test_udp_sink_unconnected() {
    use compio::buf::BufResult;
    use netanvil_test_servers::protocol;

    let server = netanvil_test_servers::udp::start_udp_echo();
    let socket = compio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // Send SINK header — should get no response.
    let payload = build_udp_protocol_header(protocol::MODE_SINK, 0, 0, None, None);
    let BufResult(result, _) = socket.send_to(payload, server.addr).await;
    result.unwrap();

    // Verify no response within 200ms.
    let recv_buf = vec![0u8; 256];
    let recv_result =
        compio::time::timeout(Duration::from_millis(200), socket.recv_from(recv_buf)).await;
    assert!(
        recv_result.is_err(),
        "SINK mode should not send any response"
    );
}

#[compio::test]
#[serial_test::serial]
async fn test_udp_sink_connected() {
    use compio::buf::BufResult;
    use netanvil_test_servers::protocol;

    let server = netanvil_test_servers::udp::start_udp_echo_with_config(
        netanvil_test_servers::ServerConfig {
            addr: "127.0.0.1:0".to_string(),
            udp_idle_timeout_secs: 30,
            ..netanvil_test_servers::ServerConfig::udp_default()
        },
    );
    let socket = compio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // Send SINK header.
    let payload = build_udp_protocol_header(protocol::MODE_SINK, 0, 0, None, None);
    let BufResult(result, _) = socket.send_to(payload, server.addr).await;
    result.unwrap();

    // No response expected.
    let recv_buf = vec![0u8; 256];
    let recv_result =
        compio::time::timeout(Duration::from_millis(200), socket.recv_from(recv_buf)).await;
    assert!(
        recv_result.is_err(),
        "SINK mode (connected) should not send any response"
    );

    // Send more datagrams — still no response (session is SINK).
    compio::time::sleep(Duration::from_millis(50)).await;
    let payload2 = vec![0xAB; 64];
    let BufResult(result, _) = socket.send_to(payload2, server.addr).await;
    result.unwrap();

    let recv_buf = vec![0u8; 256];
    let recv_result =
        compio::time::timeout(Duration::from_millis(200), socket.recv_from(recv_buf)).await;
    assert!(
        recv_result.is_err(),
        "SINK mode (connected) should still not respond after session established"
    );
}

#[compio::test]
#[serial_test::serial]
async fn test_udp_source_connected() {
    use compio::buf::BufResult;
    use netanvil_test_servers::protocol;

    let server = netanvil_test_servers::udp::start_udp_echo_with_config(
        netanvil_test_servers::ServerConfig {
            addr: "127.0.0.1:0".to_string(),
            udp_idle_timeout_secs: 30,
            ..netanvil_test_servers::ServerConfig::udp_default()
        },
    );
    let socket = compio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // Send SOURCE header: response_size=256
    let payload = build_udp_protocol_header(protocol::MODE_SOURCE, 0, 256, None, None);
    let BufResult(result, _) = socket.send_to(payload, server.addr).await;
    result.unwrap();

    // Should receive multiple 256-byte datagrams without sending more.
    let mut received = 0;
    for _ in 0..5 {
        let recv_buf = vec![0u8; 512];
        let recv_result =
            compio::time::timeout(Duration::from_secs(2), socket.recv_from(recv_buf)).await;
        match recv_result {
            Ok(BufResult(Ok((n, _)), _)) => {
                assert_eq!(n, 256, "SOURCE datagram should be 256 bytes, got {}", n);
                received += 1;
            }
            _ => break,
        }
    }
    assert!(
        received >= 3,
        "SOURCE mode should continuously send datagrams, only received {}",
        received
    );
}

#[compio::test]
#[serial_test::serial]
async fn test_udp_source_unconnected_rejected() {
    use compio::buf::BufResult;
    use netanvil_test_servers::protocol;

    // Unconnected mode (idle_timeout=0).
    let server = netanvil_test_servers::udp::start_udp_echo();
    let socket = compio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // Send SOURCE header in unconnected mode — should be rejected.
    let payload = build_udp_protocol_header(protocol::MODE_SOURCE, 0, 256, None, None);
    let BufResult(result, _) = socket.send_to(payload, server.addr).await;
    result.unwrap();

    // No response expected.
    let recv_buf = vec![0u8; 512];
    let recv_result =
        compio::time::timeout(Duration::from_millis(200), socket.recv_from(recv_buf)).await;
    assert!(
        recv_result.is_err(),
        "SOURCE mode should be rejected in unconnected mode"
    );
}

#[compio::test]
#[serial_test::serial]
async fn test_udp_bidir_connected() {
    use compio::buf::BufResult;
    use netanvil_test_servers::protocol;

    let server = netanvil_test_servers::udp::start_udp_echo_with_config(
        netanvil_test_servers::ServerConfig {
            addr: "127.0.0.1:0".to_string(),
            udp_idle_timeout_secs: 30,
            ..netanvil_test_servers::ServerConfig::udp_default()
        },
    );
    let socket = compio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // Send BIDIR header: response_size=128
    let payload = build_udp_protocol_header(protocol::MODE_BIDIR, 0, 128, None, None);
    let BufResult(result, _) = socket.send_to(payload, server.addr).await;
    result.unwrap();

    // Should receive continuous 128-byte datagrams (SOURCE side of BIDIR).
    let mut received = 0;
    for _ in 0..5 {
        let recv_buf = vec![0u8; 256];
        let recv_result =
            compio::time::timeout(Duration::from_secs(2), socket.recv_from(recv_buf)).await;
        match recv_result {
            Ok(BufResult(Ok((n, _)), _)) => {
                assert_eq!(n, 128, "BIDIR datagram should be 128 bytes, got {}", n);
                received += 1;
            }
            _ => break,
        }
    }
    assert!(
        received >= 3,
        "BIDIR mode should continuously send datagrams, only received {}",
        received
    );

    // Also send datagrams while receiving (SINK side should absorb them).
    let payload2 = vec![0xAB; 64];
    let BufResult(result, _) = socket.send_to(payload2, server.addr).await;
    result.unwrap();

    // Can still receive SOURCE datagrams after sending.
    let recv_buf = vec![0u8; 256];
    let recv_result =
        compio::time::timeout(Duration::from_secs(2), socket.recv_from(recv_buf)).await;
    assert!(
        recv_result.is_ok(),
        "BIDIR should still send after receiving client datagrams"
    );
}

#[compio::test]
#[serial_test::serial]
async fn test_udp_bidir_unconnected_rejected() {
    use compio::buf::BufResult;
    use netanvil_test_servers::protocol;

    let server = netanvil_test_servers::udp::start_udp_echo();
    let socket = compio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // Send BIDIR header in unconnected mode — should be rejected.
    let payload = build_udp_protocol_header(protocol::MODE_BIDIR, 0, 128, None, None);
    let BufResult(result, _) = socket.send_to(payload, server.addr).await;
    result.unwrap();

    let recv_buf = vec![0u8; 256];
    let recv_result =
        compio::time::timeout(Duration::from_millis(200), socket.recv_from(recv_buf)).await;
    assert!(
        recv_result.is_err(),
        "BIDIR mode should be rejected in unconnected mode"
    );
}

#[compio::test]
#[serial_test::serial]
async fn test_udp_echo_fallback() {
    use compio::buf::BufResult;

    let server = netanvil_test_servers::udp::start_udp_echo();
    let socket = compio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // Send plain datagram (no protocol sentinel) — should echo back.
    let payload = vec![0xAB; 100];
    let BufResult(result, _) = socket.send_to(payload, server.addr).await;
    result.unwrap();

    let recv_buf = vec![0u8; 256];
    let recv_result =
        compio::time::timeout(Duration::from_secs(2), socket.recv_from(recv_buf)).await;
    let BufResult(Ok((n, _)), buf) = recv_result.unwrap() else {
        panic!("echo recv failed");
    };
    assert_eq!(n, 100, "echo should return same size, got {}", n);
    assert!(
        buf[..n].iter().all(|&b| b == 0xAB),
        "echo should return same data"
    );
}

#[compio::test]
#[serial_test::serial]
async fn test_udp_rr_error_injection() {
    use compio::buf::BufResult;
    use netanvil_test_servers::protocol;

    let server = netanvil_test_servers::udp::start_udp_echo();
    let socket = compio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // RR with 100% error rate: response_size=128, error_rate=10000
    let mut payload = build_udp_protocol_header(protocol::MODE_RR, 64, 128, None, Some(10000));
    payload.extend_from_slice(&[0xAB; 64]);

    let BufResult(result, _) = socket.send_to(payload, server.addr).await;
    result.unwrap();

    let recv_buf = vec![0u8; 256];
    let recv_result =
        compio::time::timeout(Duration::from_secs(2), socket.recv_from(recv_buf)).await;
    let BufResult(Ok((n, _)), buf) = recv_result.unwrap() else {
        panic!("error response recv failed");
    };

    // Error response should be half size (64 bytes) filled with 0xEE.
    assert_eq!(
        n, 64,
        "error response should be half of 128 = 64 bytes, got {}",
        n
    );
    assert!(
        buf[..n].iter().all(|&b| b == 0xEE),
        "error response should be filled with 0xEE"
    );
}

#[compio::test]
#[serial_test::serial]
async fn test_udp_crr_treated_as_rr() {
    use compio::buf::BufResult;
    use netanvil_test_servers::protocol;

    let server = netanvil_test_servers::udp::start_udp_echo();
    let socket = compio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // Send CRR header — should be treated as RR.
    let mut payload = build_udp_protocol_header(protocol::MODE_CRR, 64, 128, None, None);
    payload.extend_from_slice(&[0xAB; 64]);

    let BufResult(result, _) = socket.send_to(payload, server.addr).await;
    result.unwrap();

    let recv_buf = vec![0u8; 256];
    let recv_result =
        compio::time::timeout(Duration::from_secs(2), socket.recv_from(recv_buf)).await;
    let BufResult(Ok((n, _)), _) = recv_result.unwrap() else {
        panic!("CRR-as-RR recv failed");
    };
    assert_eq!(
        n, 128,
        "CRR should be treated as RR, expected 128 bytes, got {}",
        n
    );
}

// ---------------------------------------------------------------------------
// Phase 6B: UDP Behavior Control
// ---------------------------------------------------------------------------

#[test]
#[serial_test::serial]
fn test_udp_drop_simulation() {
    use netanvil_udp::{SimpleUdpGenerator, UdpExecutor, UdpNoopTransformer, UdpRequestSpec};

    // Every datagram the server drops fails the request that sent it, and no
    // other request.
    let server = netanvil_test_servers::TestServer::builder()
        .udp(0)
        .workers(1)
        .pin_cores(false)
        .udp_drop_rate(1000) // 10%
        .build();
    let udp_addr = server.udp_addr().unwrap();
    let targets = vec![udp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", udp_addr)],
        duration: Duration::from_secs(5),
        rate: RateConfig::Static { rps: 1000.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| UdpExecutor::with_timeout(Duration::from_millis(200)),
        Box::new(move |_| {
            Box::new(SimpleUdpGenerator::new(
                targets.clone(),
                payload.clone(),
                true,
            )) as Box<dyn RequestGenerator<Spec = UdpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(UdpNoopTransformer) as Box<dyn RequestTransformer<Spec = UdpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    std::thread::sleep(Duration::from_millis(500));
    let metrics = server.metrics_snapshot();

    // Server should have received datagrams
    assert!(
        metrics.datagrams_received > 0,
        "expected server datagrams_received > 0, got {}",
        metrics.datagrams_received
    );

    // Server should report dropped datagrams
    assert!(
        metrics.datagrams_dropped > 0,
        "expected server datagrams_dropped > 0, got {}",
        metrics.datagrams_dropped
    );

    // Server-side drop ratio should be approximately 10%
    let server_drop_rate = metrics.datagrams_dropped as f64 / metrics.datagrams_received as f64;
    assert!(
        (0.08..=0.12).contains(&server_drop_rate),
        "server drop rate should be ~10%, got {:.1}% ({} dropped / {} received)",
        server_drop_rate * 100.0,
        metrics.datagrams_dropped,
        metrics.datagrams_received
    );

    // Drops shortly before the end have not timed out yet when the test stops:
    // 200 ms out of 5 s.
    let (errors, dropped) = (result.total_errors, metrics.datagrams_dropped);
    assert!(
        errors <= dropped && errors as f64 >= dropped as f64 * 0.9,
        "client saw {errors} errors for {dropped} dropped datagrams"
    );
}

#[test]
#[serial_test::serial]
fn test_udp_latency_injection_udp() {
    use netanvil_udp::{SimpleUdpGenerator, UdpExecutor, UdpNoopTransformer, UdpRequestSpec};

    // In unconnected mode the echo loop is serial: recv → sleep(2ms) → send.
    // Max throughput ≈ 475 pkt/s. Keep rate well below to avoid backlog.
    let server = netanvil_test_servers::TestServer::builder()
        .udp(0)
        .workers(1)
        .pin_cores(false)
        .udp_latency_us(2000) // 2ms
        .build();
    let udp_addr = server.udp_addr().unwrap();
    let targets = vec![udp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", udp_addr)],
        duration: Duration::from_secs(8),
        rate: RateConfig::Static { rps: 200.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| UdpExecutor::with_timeout(Duration::from_secs(2)),
        Box::new(move |_| {
            Box::new(SimpleUdpGenerator::new(
                targets.clone(),
                payload.clone(),
                true,
            )) as Box<dyn RequestGenerator<Spec = UdpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(UdpNoopTransformer) as Box<dyn RequestTransformer<Spec = UdpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert_eq!(
        result.total_errors, 0,
        "expected 0 errors with UDP latency injection, got {:?}",
        result.counts
    );
    assert!(
        result.latency_p50 >= Some(Duration::from_millis(2)),
        "p50 latency should be >= 2ms with 2ms injection, got {:?}",
        result.latency_p50
    );
    assert!(
        result.latency_p50.unwrap() < Duration::from_millis(15),
        "p50 latency should be < 15ms (bounded above), got {:?}",
        result.latency_p50
    );
}

#[test]
#[serial_test::serial]
fn test_udp_pacing() {
    use netanvil_udp::{SimpleUdpGenerator, UdpNoopTransformer, UdpRequestSpec};

    // Pacing applies per client socket. 100 KB/s pacing with 64-byte payloads. Client sends at 10k RPS
    // (unconstrained ~640 KB/s), so pacing should clearly constrain.
    let server = netanvil_test_servers::TestServer::builder()
        .udp(0)
        .workers(1)
        .pin_cores(false)
        .udp_idle_timeout(30)
        .udp_pacing_bps(102400) // 100 KB/s
        .build();
    let udp_addr = server.udp_addr().unwrap();
    let targets = vec![udp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", udp_addr)],
        duration: Duration::from_secs(10),
        rate: RateConfig::Static { rps: 10000.0 },
        cores: 1,
        // Cap concurrency so the kernel's io_uring doesn't overflow pending
        // UDP recvs into io-wq workers (they'd park in blocking recvmsg and
        // stall ring teardown at test end).
        max_in_flight: 1024.into(),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let _result = GenericTestBuilder::new(
        config,
        |_| sequenced_udp(Duration::from_millis(200)),
        Box::new(move |_| {
            Box::new(SimpleUdpGenerator::new(
                targets.clone(),
                payload.clone(),
                true,
            )) as Box<dyn RequestGenerator<Spec = UdpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(UdpNoopTransformer) as Box<dyn RequestTransformer<Spec = UdpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    std::thread::sleep(Duration::from_millis(500));
    let metrics = server.metrics_snapshot();

    // Server bytes_sent per second should be near the pacing rate.
    // Allow wide tolerance for initial burst and timer jitter.
    let bytes_per_sec = metrics.bytes_sent as f64 / 10.0;
    assert!(
        bytes_per_sec >= 60_000.0,
        "bytes/sec too low: {:.0} (expected >= 60000 with 100 KB/s pacing)",
        bytes_per_sec
    );
    assert!(
        bytes_per_sec <= 180_000.0,
        "bytes/sec too high: {:.0} (expected <= 180000 with 100 KB/s pacing)",
        bytes_per_sec
    );
}

#[test]
#[serial_test::serial]
fn test_udp_behavior_backward_compat() {
    use netanvil_udp::{SimpleUdpGenerator, UdpExecutor, UdpNoopTransformer, UdpRequestSpec};

    // All behavior fields default to 0 — no drop, no latency, no pacing.
    let server = netanvil_test_servers::TestServer::builder()
        .udp(0)
        .workers(1)
        .pin_cores(false)
        .build();
    let udp_addr = server.udp_addr().unwrap();
    let targets = vec![udp_addr];
    let payload = vec![0u8; 64];

    let config = TestConfig {
        targets: vec![format!("{}", udp_addr)],
        duration: Duration::from_secs(3),
        rate: RateConfig::Static { rps: 1000.0 },
        cores: 1,
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            error_threshold: 0,
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GenericTestBuilder::new(
        config,
        |_| UdpExecutor::with_timeout(Duration::from_secs(2)),
        Box::new(move |_| {
            Box::new(SimpleUdpGenerator::new(
                targets.clone(),
                payload.clone(),
                true,
            )) as Box<dyn RequestGenerator<Spec = UdpRequestSpec>>
        }),
        Box::new(|_| {
            Box::new(UdpNoopTransformer) as Box<dyn RequestTransformer<Spec = UdpRequestSpec>>
        }),
    )
    .run()
    .expect("test run failed");

    assert_eq!(
        result.total_errors, 0,
        "expected 0 errors with default UDP behavior config, got {:?}",
        result.counts
    );
    assert!(
        result.total_requests > 0,
        "expected some requests completed"
    );
}
