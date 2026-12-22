//! Executor behaviour against servers that misbehave in a controlled way.

use std::future::Future;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_tcp::{
    ConnectOptions, SimpleTcpGenerator, TcpConfig, TcpExecutor, TcpFraming, TcpRequestSpec,
    TcpTestMode,
};
use netanvil_types::{
    ClientError, ConnectionPolicy, CountDistribution, ExecutionError, ExecutionResult,
    RequestContext, RequestExecutor, RequestGenerator, ValueDistribution,
};

const TIMEOUT: Duration = Duration::from_secs(5);

struct Server {
    addr: SocketAddr,
    /// Connections accepted.
    accepted: Arc<AtomicUsize>,
    /// Connections whose handler returned, i.e. that are closed.
    closed: Arc<AtomicUsize>,
}

/// Run `handler` on its own thread for each connection; the second argument is
/// the index of the connection.
fn serve_on(bind: &str, handler: impl Fn(TcpStream, usize) + Send + Sync + 'static) -> Server {
    let listener = TcpListener::bind(bind).unwrap();
    let addr = listener.local_addr().unwrap();
    let (accepted, closed) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (acc, clo, handler) = (accepted.clone(), closed.clone(), Arc::new(handler));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            stream.set_nodelay(true).unwrap();
            let index = acc.fetch_add(1, SeqCst);
            let (clo, handler) = (clo.clone(), handler.clone());
            std::thread::spawn(move || {
                handler(stream, index);
                clo.fetch_add(1, SeqCst);
            });
        }
    });
    Server {
        addr,
        accepted,
        closed,
    }
}

fn serve(handler: impl Fn(TcpStream, usize) + Send + Sync + 'static) -> Server {
    serve_on("127.0.0.1:0", handler)
}

/// Echo until the client closes, passing each chunk through `reply`.
fn echo(mut stream: TcpStream, reply: impl Fn(&mut TcpStream, &[u8]) -> std::io::Result<()>) {
    let mut buf = vec![0; 65536];
    while let Ok(n @ 1..) = stream.read(&mut buf) {
        if reply(&mut stream, &buf[..n]).is_err() {
            return;
        }
    }
}

fn echo_server() -> Server {
    serve(|s, _| echo(s, |s, data| s.write_all(data)))
}

fn context() -> RequestContext {
    let now = Instant::now();
    RequestContext {
        request_id: 0,
        intended_time: now,
        sent_time: now,
        actual_time: now,
        dispatch_time: now,
        core_id: 0,
        is_sampled: false,
        session_id: None,
    }
}

fn echo_spec(target: SocketAddr, payload: &[u8]) -> TcpRequestSpec {
    TcpRequestSpec {
        target,
        payload: payload.to_vec(),
        framing: TcpFraming::Raw,
        expect_response: true,
        response_max_bytes: 65536,
        mode: TcpTestMode::Echo,
        request_size: 0,
        response_size: 0,
        latency_us: None,
        error_rate: None,
    }
}

async fn run(executor: &TcpExecutor, spec: &TcpRequestSpec) -> ExecutionResult {
    executor.execute(spec, &context()).await
}

async fn run_ok(executor: &TcpExecutor, spec: &TcpRequestSpec) -> ExecutionResult {
    let result = run(executor, spec).await;
    assert!(result.error.is_none(), "{:?}", result.error);
    result
}

fn pool_of(max_connections: usize, timeout: Duration) -> TcpExecutor {
    TcpExecutor::with_pool(timeout, max_connections, ConnectionPolicy::KeepAlive)
}

/// Poll `condition` until it holds; server threads run independently.
async fn eventually(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        compio::time::sleep(Duration::from_millis(1)).await;
    }
}

async fn join_all<F: Future>(futures: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    futures::future::join_all(futures).await
}

#[compio::test]
async fn raw_echo_waits_for_the_whole_reply() {
    let gap = Duration::from_millis(20);
    let server = serve(move |s, _| {
        echo(s, |s, data| {
            let (first, second) = data.split_at(data.len() / 2);
            s.write_all(first)?;
            std::thread::sleep(gap);
            s.write_all(second)
        })
    });
    let executor = pool_of(1, TIMEOUT);
    for _ in 0..5 {
        let r = run_ok(&executor, &echo_spec(server.addr, b"0123456789abcdef")).await;
        assert_eq!((r.bytes_sent, r.response_size), (16, 16));
        assert!(r.timing.total >= gap, "stopped after {:?}", r.timing.total);
        assert!(r.timing.content_transfer >= gap / 2);
    }
    assert_eq!(server.accepted.load(SeqCst), 1);
}

#[compio::test]
async fn close_without_reply_is_an_error() {
    let server = serve(|mut s, _| {
        let _ = s.read(&mut [0; 64]);
    });
    let executor = pool_of(1, TIMEOUT);
    for _ in 0..3 {
        let r = run(&executor, &echo_spec(server.addr, b"ping")).await;
        assert!(
            matches!(&r.error, Some(ExecutionError::Protocol(m)) if m.contains("closed by peer")),
            "{:?}",
            r.error
        );
        assert_eq!((r.bytes_sent, r.response_size), (4, 0));
    }
}

#[compio::test]
async fn each_target_gets_its_own_requests() {
    let servers = [echo_server(), echo_server()];
    let targets = servers.iter().map(|s| s.addr).collect();
    let mut generator = SimpleTcpGenerator::new(targets, b"ping".to_vec(), TcpFraming::Raw, true);

    // With room for both, and with a limit that forces them to share a slot.
    for (limit, expected_connections) in [(10, 1), (1, 5)] {
        let before: Vec<_> = servers.iter().map(|s| s.accepted.load(SeqCst)).collect();
        let executor = pool_of(limit, TIMEOUT);
        for _ in 0..10 {
            run_ok(&executor, &generator.generate(&context())).await;
        }
        for (server, before) in servers.iter().zip(before) {
            let new = server.accepted.load(SeqCst) - before;
            assert_eq!(new, expected_connections, "limit {limit}");
        }
    }
}

#[compio::test]
async fn slots_are_released_after_a_stall() {
    let stalled = Arc::new(AtomicBool::new(true));
    let flag = stalled.clone();
    let server = serve(move |s, _| {
        echo(s, |s, data| {
            while flag.load(SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            s.write_all(data)
        })
    });
    let executor = pool_of(3, Duration::from_millis(50));
    let spec = echo_spec(server.addr, b"ping");
    for _ in 0..2 {
        for r in join_all((0..3).map(|_| run(&executor, &spec))).await {
            assert!(matches!(r.error, Some(ExecutionError::Timeout)));
            assert_eq!(r.bytes_sent, 4);
        }
    }

    stalled.store(false, SeqCst);
    for r in join_all((0..3).map(|_| run(&executor, &spec))).await {
        assert!(r.error.is_none(), "still failing after recovery: {r:?}");
    }
}

#[compio::test]
async fn cancelled_request_releases_its_slot() {
    let server = echo_server();
    let silent = serve(|mut s, _| while let Ok(1..) = s.read(&mut [0; 64]) {});
    let executor = pool_of(1, TIMEOUT);
    let spec = echo_spec(silent.addr, b"ping");
    let short = Duration::from_millis(20);
    assert!(compio::time::timeout(short, run(&executor, &spec))
        .await
        .is_err());
    run_ok(&executor, &echo_spec(server.addr, b"ping")).await;
}

#[compio::test]
async fn waiting_for_a_connection_counts_as_latency() {
    let service_time = Duration::from_millis(30);
    let server = serve(move |s, _| {
        echo(s, |s, data| {
            std::thread::sleep(service_time);
            s.write_all(data)
        })
    });
    let executor = pool_of(1, TIMEOUT);
    let spec = echo_spec(server.addr, b"ping");
    let mut latencies: Vec<_> = join_all((0..4).map(|_| run_ok(&executor, &spec)))
        .await
        .iter()
        .map(|r| r.timing.total)
        .collect();
    latencies.sort();
    for (i, latency) in latencies.iter().enumerate() {
        assert!(*latency >= service_time * (i as u32 + 1), "{latencies:?}");
    }
    assert_eq!(server.accepted.load(SeqCst), 1);
}

#[compio::test]
async fn never_getting_a_connection_is_a_client_error() {
    let silent = serve(|mut s, _| while let Ok(1..) = s.read(&mut [0; 64]) {});
    let executor = pool_of(1, Duration::from_millis(50));
    let spec = echo_spec(silent.addr, b"ping");
    let results = join_all((0..2).map(|_| run(&executor, &spec))).await;

    assert!(matches!(results[0].error, Some(ExecutionError::Timeout)));
    let exhausted = &results[1];
    let error = exhausted.error.as_ref().unwrap();
    assert!(
        matches!(
            error,
            ExecutionError::Client(ClientError::PoolExhausted { limit: 1 })
        ),
        "{error:?}"
    );
    assert!(error.failed_before_send());
    assert_eq!(exhausted.bytes_sent, 0);
    assert!(exhausted.timing.total >= Duration::from_millis(50));
}

#[compio::test]
async fn connection_with_surplus_data_is_not_reused() {
    let server = serve(|s, _| {
        echo(s, |s, data| {
            s.write_all(data)?;
            s.write_all(b"surplus")
        })
    });
    let executor = pool_of(1, TIMEOUT);
    for i in 1..=3 {
        run_ok(&executor, &echo_spec(server.addr, b"ping")).await;
        // The surplus may arrive with the reply or after it.
        compio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(server.accepted.load(SeqCst), i);
    }
}

#[compio::test]
async fn connection_closed_while_idle_is_replaced() {
    let server = serve(|mut s, _| {
        let mut buf = [0; 4];
        s.read_exact(&mut buf).unwrap();
        s.write_all(&buf).unwrap();
    });
    let executor = pool_of(1, TIMEOUT);
    for i in 1..=3 {
        run_ok(&executor, &echo_spec(server.addr, b"ping")).await;
        eventually("server closed", || server.closed.load(SeqCst) == i).await;
    }
}

#[compio::test]
async fn framed_replies_may_be_split_anywhere() {
    let server = serve(|s, _| {
        echo(s, |s, data| {
            data.chunks(1).try_for_each(|byte| s.write_all(byte))
        })
    });
    let executor = pool_of(1, TIMEOUT);
    for framing in [
        TcpFraming::Delimiter(b"\r\n".to_vec()),
        TcpFraming::LengthPrefixed { width: 2 },
        TcpFraming::FixedSize(4),
    ] {
        let spec = TcpRequestSpec {
            framing,
            ..echo_spec(server.addr, b"ping")
        };
        for _ in 0..3 {
            assert_eq!(run_ok(&executor, &spec).await.response_size, 4);
        }
    }
    assert_eq!(server.accepted.load(SeqCst), 1);
}

#[compio::test]
async fn unencodable_payload_fails_without_connecting() {
    let server = echo_server();
    let spec = TcpRequestSpec {
        framing: TcpFraming::LengthPrefixed { width: 1 },
        ..echo_spec(server.addr, &[0; 256])
    };
    let r = run(&pool_of(1, TIMEOUT), &spec).await;
    assert!(matches!(
        r.error,
        Some(ExecutionError::Client(ClientError::InvalidRequest(_)))
    ));
    assert_eq!(server.accepted.load(SeqCst), 0);
}

#[compio::test]
async fn large_echo_does_not_deadlock() {
    let server = echo_server();
    let payload = vec![7; 16 * 1024 * 1024];
    let r = run_ok(&pool_of(1, TIMEOUT), &echo_spec(server.addr, &payload)).await;
    assert_eq!(r.response_size, payload.len() as u64);
}

#[compio::test]
async fn ignored_replies_do_not_stall_the_connection() {
    let server = echo_server();
    let executor = pool_of(1, Duration::from_secs(2));
    let spec = TcpRequestSpec {
        expect_response: false,
        ..echo_spec(server.addr, &[7; 256 * 1024])
    };
    // Far more than the socket buffers of both sides can hold.
    let mut received = 0;
    for _ in 0..200 {
        received += run_ok(&executor, &spec).await.response_size;
    }
    assert!(received > 0);
    assert_eq!(server.accepted.load(SeqCst), 1);
}

#[compio::test]
async fn bidir_counts_received_bytes_and_closes_its_socket() {
    let server = netanvil_test_servers::TestServer::builder()
        .tcp(0)
        .workers(1)
        .pin_cores(false)
        .build();
    let spec = TcpRequestSpec {
        mode: TcpTestMode::Bidir,
        request_size: 100,
        response_size: 300,
        ..echo_spec(server.tcp_addr().unwrap(), b"")
    };
    let executor = pool_of(1, TIMEOUT);
    let (mut sent, mut received) = (0, 0);
    while received < 3000 {
        let r = run_ok(&executor, &spec).await;
        sent += r.bytes_sent;
        received += r.response_size;
        compio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(received <= sent * 3, "received {received}, sent {sent}");

    assert_eq!(server.metrics_snapshot().connections_active, 1);
    drop(executor);
    eventually("connection closed", || {
        server.metrics_snapshot().connections_active == 0
    })
    .await;
}

#[compio::test]
async fn rr_sizes_match_on_client_and_server() {
    let server = netanvil_test_servers::TestServer::builder()
        .tcp(0)
        .workers(1)
        .pin_cores(false)
        .build();
    let mut generator = SimpleTcpGenerator::new(
        vec![server.tcp_addr().unwrap()],
        b"payload".to_vec(),
        TcpFraming::Raw,
        true,
    )
    .with_mode(TcpTestMode::RR)
    .with_request_size_dist(ValueDistribution::Uniform { min: 0, max: 2000 })
    .with_response_size_dist(ValueDistribution::Uniform {
        min: 0,
        max: 100_000,
    });

    let executor = pool_of(4, TIMEOUT);
    let specs: Vec<_> = (0..200).map(|_| generator.generate(&context())).collect();
    for batch in specs.chunks(8) {
        let results = join_all(batch.iter().map(|spec| run_ok(&executor, spec))).await;
        for (r, spec) in results.iter().zip(batch) {
            assert_eq!(r.bytes_sent, u64::from(spec.request_size));
            assert_eq!(r.response_size, u64::from(spec.response_size));
        }
    }

    let requested: u64 = specs.iter().map(|s| u64::from(s.request_size)).sum();
    let replied: u64 = specs.iter().map(|s| u64::from(s.response_size)).sum();
    // A request without a reply completes before the server has counted it.
    eventually("server counted every transaction", || {
        server.metrics_snapshot().requests_completed >= specs.len() as u64
    })
    .await;
    let metrics = server.metrics_snapshot();
    assert_eq!(metrics.requests_completed, specs.len() as u64);
    assert_eq!(metrics.bytes_received, requested);
    assert_eq!(metrics.bytes_sent, replied);
}

#[compio::test]
async fn fixed_rr_sizes_add_nothing_to_the_wire() {
    // Understands only the original protocol: one header, then fixed sizes.
    let server = serve(|mut s, _| {
        let mut header = [0; 10];
        s.read_exact(&mut header).unwrap();
        assert_eq!(header, [0xF0, 10, 1, 0, 0, 5, 0, 0, 0, 3]);
        let mut request = [0; 5];
        while s.read_exact(&mut request).is_ok() {
            assert_eq!(&request, b"abc\0\0");
            s.write_all(b"xyz").unwrap();
        }
    });
    let executor = pool_of(1, TIMEOUT);
    let spec = TcpRequestSpec {
        mode: TcpTestMode::RR,
        request_size: 5,
        response_size: 3,
        ..echo_spec(server.addr, b"abc")
    };
    for _ in 0..3 {
        assert_eq!(run_ok(&executor, &spec).await.response_size, 3);
    }
    assert_eq!(server.accepted.load(SeqCst), 1);
}

#[compio::test]
async fn connection_lifetime_is_counted_per_connection() {
    let server = echo_server();
    let policy = ConnectionPolicy::Mixed {
        persistent_ratio: 1.0,
        connection_lifetime: Some(CountDistribution::Fixed(3)),
    };
    let executor = TcpExecutor::with_pool(TIMEOUT, 0, policy);
    for _ in 0..9 {
        run_ok(&executor, &echo_spec(server.addr, b"ping")).await;
    }
    assert_eq!(server.accepted.load(SeqCst), 3);
}

/// The kernel is told that a socket may only use one local port, which is
/// already taken for the same destination.
#[compio::test]
async fn running_out_of_ports_is_a_client_error() {
    let server = echo_server();
    let restrict_ports = |stream: &socket2::Socket, port: u32| {
        const IP_LOCAL_PORT_RANGE: libc::c_int = 51;
        let range = port << 16 | port;
        // SAFETY: the option takes a u32, whose address and size are passed.
        let rc = unsafe {
            libc::setsockopt(
                std::os::fd::AsRawFd::as_raw_fd(stream),
                libc::IPPROTO_IP,
                IP_LOCAL_PORT_RANGE,
                (&range as *const u32).cast(),
                4,
            )
        };
        (rc == 0)
            .then_some(())
            .ok_or_else(std::io::Error::last_os_error)
    };
    let new_socket =
        || socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();

    // Take a port, then try to use the same one for the same destination.
    let first = new_socket();
    first.connect(&server.addr.into()).unwrap();
    let port = first.local_addr().unwrap().as_socket().unwrap().port();
    let second = new_socket();
    if restrict_ports(&second, port.into()).is_err() {
        eprintln!("IP_LOCAL_PORT_RANGE is not supported by this kernel; nothing to test");
        return;
    }
    let os_error = second.connect(&server.addr.into()).unwrap_err();
    let error = netanvil_net::classify_connect(os_error);
    assert!(
        matches!(
            error,
            ExecutionError::Client(ClientError::PortsExhausted(_))
        ),
        "{error:?}"
    );
}

#[compio::test]
async fn unusable_source_address_is_reported() {
    let server = echo_server();
    let executor = TcpExecutor::with_config(TcpConfig {
        connect: ConnectOptions {
            source_addr: Some("::1".parse().unwrap()),
            ..Default::default()
        },
        ..Default::default()
    });
    let r = run(&executor, &echo_spec(server.addr, b"ping")).await;
    assert!(r.error.unwrap().failed_before_send());
}

#[compio::test]
async fn ipv6_target() {
    if TcpListener::bind("[::1]:0").is_err() {
        eprintln!("no IPv6 loopback; nothing to test");
        return;
    }
    let server = serve_on("[::1]:0", |s, _| echo(s, |s, data| s.write_all(data)));
    run_ok(&pool_of(1, TIMEOUT), &echo_spec(server.addr, b"ping")).await;
}
