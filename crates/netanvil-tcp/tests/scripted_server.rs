//! Executor behaviour against servers that misbehave in a controlled way.

use std::future::Future;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::{select, Either};
use netanvil_tcp::{
    ConnectOptions, SimpleTcpGenerator, TcpConfig, TcpExecutor, TcpFraming, TcpRequestSpec,
    TcpTestMode,
};
use netanvil_types::target::Targets;
use netanvil_types::{
    ClientError, ConnectionPolicy, CountDistribution, ExecutionError, ExecutionResult, Outcome,
    Protocol, RequestContext, RequestExecutor, RequestGenerator, ValueDistribution,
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

fn silent_server() -> Server {
    serve(|mut s, _| while let Ok(1..) = s.read(&mut [0; 65536]) {})
}

fn test_server() -> netanvil_test_servers::TestServer {
    netanvil_test_servers::TestServer::builder()
        .tcp(0)
        .workers(1)
        .pin_cores(false)
        .build()
}

fn assert_protocol_error(result: &ExecutionResult, parts: &[&str]) {
    let Some(ExecutionError::Protocol(message)) = &result.error else {
        panic!("{:?}", result.error);
    };
    assert_parts(message, parts);
}

fn assert_timeout_with(result: &ExecutionResult, parts: &[&str]) {
    let Some(ExecutionError::TimedOut(message)) = &result.error else {
        panic!("{:?}", result.error);
    };
    assert_parts(message, parts);
}

fn assert_parts(message: &str, parts: &[&str]) {
    for part in parts {
        assert!(message.contains(part), "{part:?} not in {message:?}");
    }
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
        payload: payload.to_vec().into(),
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
    // Much longer than a busy machine takes to notice the first part.
    let gap = Duration::from_millis(200);
    let server = serve(move |s, _| {
        echo(s, |s, data| {
            let (first, second) = data.split_at(data.len() / 2);
            s.write_all(first)?;
            std::thread::sleep(gap);
            s.write_all(second)
        })
    });
    let executor = pool_of(1, TIMEOUT);
    for _ in 0..3 {
        let r = run_ok(&executor, &echo_spec(server.addr, b"0123456789abcdef")).await;
        assert_eq!((r.bytes_sent, r.response_size), (16, 16));
        assert!(r.timing.total >= gap, "stopped after {:?}", r.timing.total);
        assert!(r.timing.content_transfer >= gap / 2);
    }
    assert_eq!(server.accepted.load(SeqCst), 1);
}

/// Large payloads take another way to the socket than small ones.
#[compio::test]
async fn payloads_of_any_size_arrive_unchanged_in_their_frame() {
    use netanvil_tcp::encode_header;

    for size in [1, 16_383, 16_384, 100_000, 1_000_000] {
        let payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8 | 0x80).collect();
        let len = (size as u32).to_be_bytes();
        let echo = |framing, request_size| TcpRequestSpec {
            framing,
            request_size,
            response_max_bytes: 1 << 20,
            ..echo_spec("127.0.0.1:1".parse().unwrap(), &payload)
        };
        let prefix = TcpFraming::LengthPrefixed { width: 4 };
        let lines = TcpFraming::Delimiter(b"\r\n".to_vec());
        let padded = [&payload[..], &[0; 70_000]].concat();
        let sink = TcpRequestSpec {
            mode: TcpTestMode::Sink,
            ..echo(TcpFraming::Raw, 60_000)
        };
        let header = encode_header(&sink, false);
        let chunk = padded[..60_000].to_vec();
        // The first message on the connection may have a header.
        for (spec, header, message) in [
            (echo(TcpFraming::Raw, 0), vec![], payload.clone()),
            (echo(prefix, 0), vec![], [&len[..], &payload].concat()),
            (echo(lines, 0), vec![], [&payload[..], b"\r\n"].concat()),
            (
                echo(TcpFraming::FixedSize(size + 70_000), 0),
                vec![],
                padded.clone(),
            ),
            (sink, header, chunk),
        ] {
            let expected = [&header[..], &message, &message].concat();
            let received = Arc::new(Mutex::new(Vec::new()));
            let shared = received.clone();
            let replies = spec.mode == TcpTestMode::Echo;
            let server = serve(move |mut s, _| {
                let mut buf = vec![0; 1 << 16];
                while let Ok(n @ 1..) = s.read(&mut buf) {
                    shared.lock().unwrap().extend_from_slice(&buf[..n]);
                    if replies && s.write_all(&buf[..n]).is_err() {
                        return;
                    }
                }
            });
            let spec = TcpRequestSpec {
                target: server.addr,
                ..spec
            };
            let executor = pool_of(1, TIMEOUT);
            for _ in 0..2 {
                run_ok(&executor, &spec).await;
            }
            let complete = || received.lock().unwrap().len() >= expected.len();
            eventually("the server got everything", complete).await;
            assert!(
                *received.lock().unwrap() == expected,
                "{size} bytes, {} {}",
                spec.mode,
                spec.framing
            );
        }
    }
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

    let executor = pool_of(1, TIMEOUT);
    for _ in 0..10 {
        run_ok(&executor, &generator.generate(&context()).unwrap()).await;
    }
    for server in &servers {
        assert_eq!(server.accepted.load(SeqCst), 1);
    }
}

#[compio::test]
async fn saturated_pool_keeps_its_connections_with_any_number_of_targets() {
    let (limit, concurrency) = (4, 64);
    for targets in [1, 2, 4] {
        let servers: Vec<_> = (0..targets).map(|_| echo_server()).collect();
        let executor = pool_of(limit, TIMEOUT);
        join_all((0..concurrency).map(|task| {
            let (executor, servers) = (&executor, &servers);
            async move {
                for i in 0..20 {
                    let target = servers[(task + i) % targets].addr;
                    run_ok(executor, &echo_spec(target, b"ping")).await;
                }
            }
        }))
        .await;
        for server in &servers {
            let accepted = server.accepted.load(SeqCst);
            assert!(
                accepted <= limit,
                "{accepted} connections, {targets} targets"
            );
        }
    }
}

#[compio::test]
async fn stalled_target_does_not_delay_others() {
    let silent = silent_server();
    let healthy = echo_server();
    let executor = pool_of(1, TIMEOUT);
    let (stalled, spec) = (
        echo_spec(silent.addr, b"ping"),
        echo_spec(healthy.addr, b"ping"),
    );
    let stalled = join_all((0..3).map(|_| run(&executor, &stalled)));
    let healthy = async {
        for _ in 0..20 {
            run_ok(&executor, &spec).await;
        }
    };
    let (healthy, stalled) = (pin!(healthy), pin!(stalled));
    assert!(matches!(select(healthy, stalled).await, Either::Left(_)));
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
    let executor = pool_of(3, Duration::from_millis(500));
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
    // Answers on all but the first connection.
    let server = serve(|mut s, index| {
        if index == 0 {
            while let Ok(1..) = s.read(&mut [0; 64]) {}
        } else {
            echo(s, |s, data| s.write_all(data));
        }
    });
    let executor = pool_of(1, TIMEOUT);
    let spec = echo_spec(server.addr, b"ping");
    let short = Duration::from_millis(20);
    assert!(compio::time::timeout(short, run(&executor, &spec))
        .await
        .is_err());
    run_ok(&executor, &spec).await;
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
    let silent = silent_server();
    let executor = pool_of(1, Duration::from_millis(50));
    let spec = echo_spec(silent.addr, b"ping");
    let results = join_all((0..2).map(|_| run(&executor, &spec))).await;

    assert!(matches!(results[0].error, Some(ExecutionError::Timeout)));
    // It may get the connection of the first one just before its own timeout.
    let exhausted = &results[1];
    let error = exhausted.error.as_ref().unwrap();
    assert!(
        matches!(
            error,
            ExecutionError::Client(ClientError::PoolExhausted { limit: 1 })
        ),
        "{error:?}"
    );
    assert_eq!(exhausted.outcome(0), Outcome::GaveUp);
    assert_eq!(exhausted.response_size, 0);
    assert!(exhausted.timing.total >= Duration::from_millis(50));
}

/// Answers every request `delay` later, and counts them. The delay can change.
fn slow_echo(delay: Arc<AtomicUsize>) -> Server {
    serve(move |s, _| {
        echo(s, |s, b| {
            std::thread::sleep(Duration::from_millis(delay.load(SeqCst) as u64));
            s.write_all(b)
        })
    })
}

/// Send a request every `interval`, for `duration`.
async fn load(
    executor: &TcpExecutor,
    spec: &TcpRequestSpec,
    interval: Duration,
    duration: Duration,
) -> Vec<ExecutionResult> {
    let n = duration.as_micros() / interval.as_micros();
    let start = Instant::now();
    join_all((0..n as u32).map(|i| async move {
        compio::time::sleep_until(start + i * interval).await;
        run(executor, spec).await
    }))
    .await
}

fn answered(results: &[ExecutionResult]) -> usize {
    results.iter().filter(|r| r.error.is_none()).count()
}

/// Requests that waited too long for a connection must not take it from those
/// that can still be answered.
#[compio::test]
async fn overload_does_not_reduce_what_the_connections_carry() {
    let server = slow_echo(Arc::new(AtomicUsize::new(50)));
    let executor = pool_of(4, Duration::from_millis(400));
    let spec = echo_spec(server.addr, b"ping");
    // Four times as many as 4 connections can carry, which is 160 in 2 s.
    let (interval, duration) = (Duration::from_micros(3125), Duration::from_secs(2));
    let results = load(&executor, &spec, interval, duration).await;
    let ok = answered(&results);
    assert!(ok >= 100, "{ok} of {}", results.len());
    // Without a timeout, no connection has to be replaced.
    let accepted = server.accepted.load(SeqCst);
    assert!(accepted <= 10, "{accepted} connections");
    let given_up = |r: &&ExecutionResult| {
        matches!(
            r.error,
            Some(ExecutionError::Client(ClientError::PoolExhausted {
                limit: 4
            }))
        )
    };
    assert_eq!(ok + results.iter().filter(given_up).count(), results.len());
}

/// All requests have waited, and those before were answered fast. Still, it has
/// to be noticed that the server needs more time now, and to be its fault if
/// that is more than the timeout.
#[compio::test]
async fn a_server_that_becomes_slow_is_noticed_under_overload() {
    let delay = Arc::new(AtomicUsize::new(20));
    let server = slow_echo(delay.clone());
    let executor = pool_of(4, Duration::from_millis(400));
    let spec = echo_spec(server.addr, b"ping");
    let secs = Duration::from_secs;
    // Up to 200 per second are possible, then 20, and then none.
    let load = load(&executor, &spec, Duration::from_millis(4), secs(8));
    let changes = async {
        for (after, next) in [(2, 200), (3, 1000)] {
            compio::time::sleep(secs(after)).await;
            delay.store(next, SeqCst);
        }
    };
    let (results, ()) = futures::join!(load, changes);
    // It may take some time to notice.
    let of = |from: usize, to: usize| &results[250 * from..250 * to];
    let ok = [answered(of(0, 2)), answered(of(4, 5)), answered(of(6, 8))];
    assert!(ok[0] >= 200 && ok[1] >= 10 && ok[2] == 0, "{ok:?}");
    let is_blamed = |r: &&ExecutionResult| r.error.as_ref().unwrap().is_timeout();
    let blamed = of(6, 8).iter().filter(is_blamed).count();
    // If all of them had the full time, 4 connections could carry 20.
    assert!(blamed >= 10, "{blamed}");
}

/// What the server saw of one request, and what the result says.
#[compio::test]
async fn everything_written_and_read_is_counted() {
    let server = echo_server();
    for (framing, size) in [
        (TcpFraming::Raw, 4),
        (TcpFraming::LengthPrefixed { width: 2 }, 6),
        (TcpFraming::Delimiter(b"\r\n".to_vec()), 6),
        (TcpFraming::FixedSize(100), 100),
    ] {
        let spec = TcpRequestSpec {
            framing,
            ..echo_spec(server.addr, b"ping")
        };
        let r = run_ok(&pool_of(1, TIMEOUT), &spec).await;
        assert_eq!((r.bytes_sent, r.response_size), (size, size), "{spec:?}");
    }
}

#[compio::test]
async fn surplus_counts_as_received() {
    let server = serve(|s, _| echo(s, |s, _| s.write_all(b"ok\nand more")));
    let spec = TcpRequestSpec {
        framing: TcpFraming::Delimiter(b"\n".to_vec()),
        ..echo_spec(server.addr, b"ping")
    };
    let r = run(&pool_of(1, TIMEOUT), &spec).await;
    assert_protocol_error(&r, &["8 bytes received after a complete reply of 3 bytes"]);
    assert_eq!(r.response_size, 11);
}

/// The server reads part of a request that is too large for the socket buffers.
#[compio::test]
async fn a_write_that_times_out_counts_what_was_written() {
    const READ: usize = 3_000_000;
    let server = serve(|mut s, _| {
        let _ = s.read_exact(&mut vec![0; READ]);
        std::thread::sleep(Duration::from_secs(3));
    });
    let executor = pool_of(1, Duration::from_secs(1));
    let size = 64 * 1024 * 1024;
    let r = run(&executor, &echo_spec(server.addr, &vec![7; size])).await;
    assert!(r.error.as_ref().unwrap().is_timeout(), "{:?}", r.error);
    assert!(
        (READ as u64..size as u64).contains(&r.bytes_sent),
        "{}",
        r.bytes_sent
    );
}

#[compio::test]
async fn reply_shorter_than_the_request_says_so() {
    // Not an echo server.
    let server = serve(|s, _| echo(s, |s, _| s.write_all(b"ok\n")));
    let executor = pool_of(1, Duration::from_secs(1));
    let r = run(&executor, &echo_spec(server.addr, b"12345678")).await;
    assert_timeout_with(&r, &["3 of 8 bytes", "--framing"]);
    assert_eq!((r.bytes_sent, r.response_size), (8, 3));
}

#[compio::test]
async fn reply_cut_short_by_a_close_says_so() {
    let server = serve(|mut s, _| {
        let _ = s.read(&mut [0; 64]);
        let _ = s.write_all(b"ok\n");
    });
    let r = run(&pool_of(1, TIMEOUT), &echo_spec(server.addr, b"12345678")).await;
    assert_protocol_error(&r, &["closed by peer after 3 bytes", "--framing"]);
    assert_eq!(r.response_size, 3);
}

#[compio::test]
async fn unterminated_reply_says_so() {
    let server = serve(|s, _| echo(s, |s, _| s.write_all(b"no newline")));
    let spec = TcpRequestSpec {
        framing: TcpFraming::Delimiter(b"\n".to_vec()),
        ..echo_spec(server.addr, b"12345678")
    };
    let r = run(&pool_of(1, Duration::from_secs(1)), &spec).await;
    assert_timeout_with(&r, &["10 bytes", "--delimiter"]);
}

#[compio::test]
async fn reply_longer_than_the_request_is_an_error() {
    let server = serve(|s, _| echo(s, |s, _| s.write_all(b"+PONG\r\n")));
    let executor = pool_of(1, TIMEOUT);
    for _ in 0..3 {
        let r = run(&executor, &echo_spec(server.addr, b"PING")).await;
        assert_protocol_error(&r, &["3 bytes received after", "4 bytes", "--framing"]);
    }
}

#[compio::test]
async fn reply_with_several_delimiters_says_so() {
    let server = serve(|s, _| echo(s, |s, _| s.write_all(b"one\ntwo\n")));
    let spec = TcpRequestSpec {
        framing: TcpFraming::Delimiter(b"\n".to_vec()),
        ..echo_spec(server.addr, b"12345678")
    };
    let r = run(&pool_of(1, TIMEOUT), &spec).await;
    assert_protocol_error(&r, &["4 bytes received after", "after the first delimiter"]);
}

#[compio::test]
async fn connections_to_removed_targets_are_closed() {
    let (removed, kept) = (echo_server(), echo_server());
    let executor = pool_of(0, TIMEOUT);
    for server in [&removed, &kept] {
        run_ok(&executor, &echo_spec(server.addr, b"ping")).await;
    }
    let targets = Targets::resolve(vec![kept.addr.to_string()], Protocol::Tcp).unwrap();
    executor.update_targets(&targets);
    eventually("closed", || removed.closed.load(SeqCst) == 1).await;
    run_ok(&executor, &echo_spec(kept.addr, b"ping")).await;
    assert_eq!(kept.accepted.load(SeqCst), 1);
}

#[compio::test]
async fn stalled_targets_leave_connections_for_the_others() {
    let (stalled, healthy) = (silent_server(), echo_server());
    let executor = TcpExecutor::with_config(TcpConfig {
        request_timeout: Duration::from_millis(500),
        max_total_connections: 8,
        ..Default::default()
    });
    let spec = echo_spec(stalled.addr, b"ping");
    let hoard = join_all((0..40).map(|_| run(&executor, &spec)));
    let others = async {
        compio::time::sleep(Duration::from_millis(100)).await;
        let spec = echo_spec(healthy.addr, b"ping");
        let mut answered = 0;
        for _ in 0..20 {
            answered += usize::from(run(&executor, &spec).await.error.is_none());
        }
        answered
    };
    let (_, answered) = futures::join!(hoard, others);
    assert_eq!(answered, 20);
    // Once it had a connection, it kept it.
    assert_eq!(healthy.accepted.load(SeqCst), 1);
    assert!(stalled.accepted.load(SeqCst) >= 8);
}

#[compio::test]
async fn source_connection_closed_by_the_server_is_replaced() {
    // Exactly one chunk per connection.
    let server = serve(|mut s, _| {
        let _ = s.read(&mut [0; 64]);
        let _ = s.write_all(&[0; 1000]);
    });
    let executor = pool_of(1, TIMEOUT);
    let spec = TcpRequestSpec {
        mode: TcpTestMode::Source,
        response_size: 1000,
        ..echo_spec(server.addr, b"")
    };
    for i in 1..=3 {
        run_ok(&executor, &spec).await;
        eventually("closed", || server.closed.load(SeqCst) == i).await;
    }
}

#[compio::test]
async fn surplus_that_arrives_late_is_not_the_next_reply() {
    // How many replies were received, and how many followed by a surplus.
    let (received, surplus) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (rec, sur) = (received.clone(), surplus.clone());
    let server = serve(move |s, index| {
        echo(s, |s, data| {
            s.write_all(data)?;
            while rec.load(SeqCst) <= index {
                std::thread::sleep(Duration::from_millis(1));
            }
            s.write_all(b"surplus")?;
            sur.fetch_add(1, SeqCst);
            Ok(())
        })
    });
    let executor = pool_of(1, TIMEOUT);
    for i in 1..=3 {
        run_ok(&executor, &echo_spec(server.addr, b"ping")).await;
        assert_eq!(server.accepted.load(SeqCst), i);
        received.store(i, SeqCst);
        eventually("surplus sent", || surplus.load(SeqCst) == i).await;
    }
}

#[compio::test]
async fn first_byte_of_an_echo_that_overlaps_the_write_is_timed() {
    let pause = Duration::from_millis(200);
    let server = serve(move |mut s, _| {
        // Reply to the first byte long before taking the rest.
        let mut buf = vec![0; 65536];
        s.read_exact(&mut buf[..1]).unwrap();
        std::thread::sleep(pause);
        s.write_all(&buf[..1]).unwrap();
        std::thread::sleep(pause);
        echo(s, |s, data| s.write_all(data))
    });
    let payload = vec![0; 16 * 1024 * 1024];
    let (executor, spec) = (pool_of(1, TIMEOUT), echo_spec(server.addr, &payload));
    let results = join_all((0..2).map(|_| run_ok(&executor, &spec))).await;
    let first = &results[0].timing;
    assert!(first.time_to_first_byte >= pause, "{first:?}");
    assert!(first.content_transfer >= pause / 2, "{first:?}");
    // The wait for the connection is not part of it.
    let second = &results[1].timing;
    assert!(
        second.time_to_first_byte + pause <= second.total,
        "{second:?}"
    );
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
    for (framing, size) in [
        (TcpFraming::Delimiter(b"\r\n".to_vec()), 6),
        (TcpFraming::LengthPrefixed { width: 2 }, 6),
        (TcpFraming::FixedSize(4), 4),
    ] {
        let spec = TcpRequestSpec {
            framing,
            ..echo_spec(server.addr, b"ping")
        };
        for _ in 0..3 {
            assert_eq!(run_ok(&executor, &spec).await.response_size, size);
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
    let server = test_server();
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
    let server = test_server();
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
    let specs: Vec<_> = (0..200)
        .map(|_| generator.generate(&context()).unwrap())
        .collect();
    for batch in specs.chunks(8) {
        let results = join_all(batch.iter().map(|spec| run_ok(&executor, spec))).await;
        for (r, spec) in results.iter().zip(batch) {
            // The sizes themselves take 6 bytes, and once per connection there
            // are 10 before them, which the server confirms with 4.
            let sent = r.bytes_sent - u64::from(spec.request_size);
            let received = r.response_size - u64::from(spec.response_size);
            assert!([(0, 0), (6, 0), (10, 0), (16, 4)].contains(&(sent, received)));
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

/// Speaks the test protocol without per-request sizes: answers every
/// `request_size` bytes with `response_size` bytes of filler.
#[compio::test]
async fn server_without_per_request_sizes_is_recognised() {
    let server = serve(|mut s, _| {
        let mut header = [0; 10];
        s.read_exact(&mut header).unwrap();
        let mut request = vec![0; u16::from_be_bytes([header[4], header[5]]).into()];
        let response = vec![0xAA; u32::from_be_bytes(header[6..].try_into().unwrap()) as usize];
        while s.read_exact(&mut request).is_ok() && s.write_all(&response).is_ok() {}
    });
    let executor = pool_of(4, TIMEOUT);
    let rr = |request_size, response_size| TcpRequestSpec {
        mode: TcpTestMode::RR,
        request_size,
        response_size,
        ..echo_spec(server.addr, b"")
    };
    run_ok(&executor, &rr(100, 10)).await;
    run_ok(&executor, &rr(100, 10)).await;
    for sizes in [(100, 20), (200, 0), (0, 5), (100, 10)] {
        let r = run(&executor, &rr(sizes.0, sizes.1)).await;
        assert_protocol_error(&r, &["update netanvil-test-server"]);
    }
}

#[compio::test]
async fn rr_requests_of_zero_bytes_are_answered() {
    let server = test_server();
    let executor = pool_of(1, TIMEOUT);
    let spec = TcpRequestSpec {
        mode: TcpTestMode::RR,
        request_size: 0,
        response_size: 7,
        ..echo_spec(server.tcp_addr().unwrap(), b"")
    };
    // The sizes, and what a new connection starts with.
    for expected in [(6 + 10, 7 + 4), (6, 7), (6, 7)] {
        let r = run_ok(&executor, &spec).await;
        assert_eq!((r.bytes_sent, r.response_size), expected);
    }
    eventually("server counted every transaction", || {
        server.metrics_snapshot().requests_completed == 3
    })
    .await;
    assert_eq!(server.metrics_snapshot().connections_accepted, 1);
}

#[compio::test]
async fn crr_opens_a_connection_per_request() {
    // Would answer further requests, so only the client can end this.
    let server = serve(|mut s, _| {
        s.read_exact(&mut [0; 10]).unwrap();
        while s.read_exact(&mut [0; 5]).is_ok() {
            s.write_all(b"xyz").unwrap();
        }
    });
    let executor = pool_of(1, TIMEOUT);
    let spec = TcpRequestSpec {
        mode: TcpTestMode::CRR,
        request_size: 5,
        response_size: 3,
        ..echo_spec(server.addr, b"")
    };
    for i in 1..=3 {
        run_ok(&executor, &spec).await;
        assert_eq!(server.accepted.load(SeqCst), i);
    }
}

/// Latency and error rate are in the connection header, so requests that
/// differ in them cannot share a connection.
#[compio::test]
async fn injected_faults_apply_to_the_requests_that_ask_for_them() {
    let server = test_server();
    let executor = pool_of(0, TIMEOUT);
    let spec = |latency_us, error_rate| TcpRequestSpec {
        mode: TcpTestMode::RR,
        request_size: 5,
        response_size: 3,
        latency_us,
        error_rate,
        ..echo_spec(server.tcp_addr().unwrap(), b"")
    };
    let delay = Duration::from_millis(30);
    for _ in 0..2 {
        run_ok(&executor, &spec(None, None)).await;
        let slow = spec(Some(delay.as_micros() as u32), None);
        assert!(run_ok(&executor, &slow).await.timing.total >= delay);
        let failing = spec(None, Some(10_000));
        assert!(run(&executor, &failing).await.error.is_some());
    }
}

#[compio::test]
async fn idle_timeout_reaches_the_pool() {
    for (idle_timeout, connections) in [(Duration::ZERO, 3), (TIMEOUT, 1)] {
        let server = echo_server();
        let executor = TcpExecutor::with_config(TcpConfig {
            idle_timeout: Some(idle_timeout),
            ..Default::default()
        });
        for _ in 0..3 {
            run_ok(&executor, &echo_spec(server.addr, b"ping")).await;
        }
        assert_eq!(server.accepted.load(SeqCst), connections);
    }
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
    assert_eq!(r.outcome(0), Outcome::NotConnected, "{:?}", r.error);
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

/// Plugins get what the server meant to say: no framing, and nothing at all
/// unless all of it arrived.
#[compio::test]
async fn bodies_are_kept_whole_and_without_framing() {
    let keeping = |timeout| {
        TcpExecutor::with_config(TcpConfig {
            request_timeout: timeout,
            keep_response_bodies: true,
            ..Default::default()
        })
    };
    let executor = keeping(TIMEOUT);
    let large = vec![b'x'; 200_000];
    let prefixed = [&200_000u32.to_be_bytes()[..], &large].concat();
    let cases: [(TcpFraming, Vec<u8>, &[u8]); 6] = [
        (TcpFraming::Raw, b"12345678".to_vec(), b"12345678"),
        (
            TcpFraming::LengthPrefixed { width: 2 },
            b"\0\x05hello".to_vec(),
            b"hello",
        ),
        (TcpFraming::LengthPrefixed { width: 1 }, vec![0], b""),
        (TcpFraming::LengthPrefixed { width: 4 }, prefixed, &large),
        (
            TcpFraming::Delimiter(b"\r\n".to_vec()),
            b"a\rb\nc\r\n".to_vec(),
            b"a\rb\nc",
        ),
        (
            TcpFraming::FixedSize(10),
            b"hello\0\0\0\0\0".to_vec(),
            b"hello\0\0\0\0\0",
        ),
    ];
    for (framing, reply, body) in cases {
        let server = serve(move |s, _| {
            // In parts, one of which ends within the framing.
            echo(s, |s, _| {
                s.write_all(&reply[..1])?;
                std::thread::sleep(Duration::from_millis(5));
                let (most, last) = reply[1..].split_at(reply.len().saturating_sub(2));
                s.write_all(most)?;
                std::thread::sleep(Duration::from_millis(5));
                s.write_all(last)
            })
        });
        let spec = TcpRequestSpec {
            framing: framing.clone(),
            response_max_bytes: 1 << 20,
            ..echo_spec(server.addr, b"12345678")
        };
        for _ in 0..2 {
            let r = run_ok(&executor, &spec).await;
            assert!(r.response_body.as_deref() == Some(body), "{framing}");
        }
        let r = run_ok(&TcpExecutor::new(), &spec).await;
        assert!(r.response_body.is_none());
    }

    // Written and read at the same time.
    let server = echo_server();
    let r = run_ok(&executor, &echo_spec(server.addr, &large)).await;
    assert!(r.response_body.unwrap() == large);

    for reply in [&b"\0\x05hel"[..], b"\0\x05hello surplus"] {
        let server = serve(move |s, _| echo(s, |s, _| s.write_all(reply)));
        let spec = TcpRequestSpec {
            framing: TcpFraming::LengthPrefixed { width: 2 },
            ..echo_spec(server.addr, b"x")
        };
        let r = run(&keeping(Duration::from_millis(100)), &spec).await;
        assert!(r.error.is_some() && r.response_body.is_none(), "{r:?}");
    }
}

#[compio::test]
async fn only_modes_with_replies_have_bodies() {
    let server = netanvil_test_servers::tcp::start_tcp_echo();
    let executor = TcpExecutor::with_config(TcpConfig {
        keep_response_bodies: true,
        ..Default::default()
    });
    for (mode, size) in [
        (TcpTestMode::RR, Some(1000)),
        (TcpTestMode::CRR, Some(1000)),
        (TcpTestMode::Source, None),
        (TcpTestMode::Sink, None),
        (TcpTestMode::Bidir, None),
    ] {
        let spec = TcpRequestSpec {
            mode,
            request_size: 100,
            response_size: 1000,
            ..echo_spec(server.addr, b"ping")
        };
        let r = run_ok(&executor, &spec).await;
        assert_eq!(r.response_body.map(|b| b.len()), size, "{mode}");
        assert_eq!(r.status, None);
    }
}

/// The worker is held up until all time is over. Then the connection is there, but
/// nobody would wait for the reply. A request that starts at that moment waits for the
/// connection, as there can only be one.
#[compio::test]
async fn a_connection_that_opens_too_late_is_left_to_the_next_request() {
    use ConnectionPolicy::{AlwaysNew, KeepAlive, NoReuse};

    let timeout = Duration::from_millis(300);
    for (mode, expect_response, policy, is_reused) in [
        (TcpTestMode::Echo, true, KeepAlive, true),
        (TcpTestMode::Echo, false, KeepAlive, true),
        (TcpTestMode::RR, true, KeepAlive, true),
        (TcpTestMode::Sink, true, KeepAlive, true),
        // Each request is to open a connection.
        (TcpTestMode::CRR, true, KeepAlive, false),
        (TcpTestMode::Echo, true, AlwaysNew, false),
        (TcpTestMode::Echo, true, NoReuse, false),
    ] {
        let received = Arc::new(Mutex::new([vec![], vec![]]));
        let log = received.clone();
        let server = serve(move |s, index| {
            echo(s, |s, data| {
                log.lock().unwrap()[index].extend_from_slice(data);
                s.write_all(data)
            })
        });
        let mut spec = TcpRequestSpec {
            mode,
            expect_response,
            request_size: 4,
            ..echo_spec(server.addr, b"ping")
        };
        let mut message = b"ping".to_vec();
        if mode != TcpTestMode::Echo {
            // Its size does not depend on the size of the reply, which has it all.
            spec.response_size = netanvil_tcp::encode_header(&spec, false).len() as u32 + 4;
            message.splice(..0, netanvil_tcp::encode_header(&spec, false));
        }
        let what = format!("{mode:?}, {policy:?}");
        let executor = TcpExecutor::with_pool(timeout, 1, policy);
        // It runs first whenever anything happens, and lets the kernel connect.
        let next = async {
            netanvil_net::take_turn().await;
            std::thread::sleep(timeout + Duration::from_millis(100));
            run_ok(&executor, &spec).await
        };
        let (next, late) = futures::join!(next, run(&executor, &spec));
        let error = &late.error;
        assert!(
            matches!(error, Some(ExecutionError::Timeout)),
            "{what}: {error:?}"
        );
        assert_eq!(late.bytes_sent, 0, "{what}");
        assert_eq!(next.bytes_sent, message.len() as u64, "{what}");
        let expected = match is_reused {
            true => [message, vec![]],
            false => [vec![], message],
        };
        eventually(&what, || *received.lock().unwrap() == expected).await;
        let accepted = server.accepted.load(SeqCst);
        assert_eq!(accepted, 2 - usize::from(is_reused), "{what}");
    }
}
