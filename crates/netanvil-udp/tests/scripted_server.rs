//! Executor behaviour against servers that misbehave in a controlled way.

use std::collections::HashSet;
use std::future::Future;
use std::net::{SocketAddr, UdpSocket};
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures::future::join_all;
use futures::stream::{FuturesUnordered, StreamExt};
use futures::FutureExt;
use netanvil_types::target::Targets;
use netanvil_types::{
    ClientError, ExecutionError, ExecutionResult, PacketCounterSource, Protocol, RequestContext,
    RequestExecutor, RequestGenerator,
};
use netanvil_udp::{SimpleUdpGenerator, UdpConfig, UdpExecutor, UdpMatching, UdpRequestSpec};
use socket2::SockRef;

const BOTH: [UdpMatching; 2] = [UdpMatching::Raw, UdpMatching::Sequenced];

#[derive(Default)]
struct Seen {
    datagrams: Vec<Vec<u8>>,
    clients: HashSet<SocketAddr>,
}

struct Server {
    addr: SocketAddr,
    seen: Arc<Mutex<Seen>>,
}

impl Server {
    fn datagrams(&self) -> usize {
        self.seen.lock().unwrap().datagrams.len()
    }

    fn clients(&self) -> usize {
        self.seen.lock().unwrap().clients.len()
    }
}

/// Clients send from 127.0.0.1. So a server at this address never gets a late reply
/// to a client that is gone, although it may have got the port of that client.
const ANY_PORT: &str = "127.0.0.2:0";

/// Call `handler` with each datagram and its index.
fn serve_on(
    bind: &str,
    mut handler: impl FnMut(&UdpSocket, SocketAddr, &[u8], usize) + Send + 'static,
) -> Server {
    let socket = UdpSocket::bind(bind).unwrap();
    // The kernel limits this.
    let buffer = SockRef::from(&socket).set_recv_buffer_size(4 << 20);
    buffer.unwrap();
    let addr = socket.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let log = seen.clone();
    std::thread::spawn(move || {
        let mut buf = vec![0; 65536];
        for index in 0.. {
            let (n, peer) = socket.recv_from(&mut buf).unwrap();
            {
                let mut log = log.lock().unwrap();
                log.datagrams.push(buf[..n].to_vec());
                log.clients.insert(peer);
            }
            handler(&socket, peer, &buf[..n], index);
        }
    });
    Server { addr, seen }
}

fn serve(handler: impl FnMut(&UdpSocket, SocketAddr, &[u8], usize) + Send + 'static) -> Server {
    serve_on(ANY_PORT, handler)
}

fn echo_server() -> Server {
    serve(|s, peer, data, _| {
        s.send_to(data, peer).unwrap();
    })
}

fn silent_server() -> Server {
    serve(|_, _, _, _| {})
}

/// A port that refuses datagrams for as long as this exists.
///
/// The socket is connected elsewhere, so it does not accept datagrams from us,
/// but keeps anyone else from getting the port.
struct DeadPort {
    addr: SocketAddr,
    _socket: UdpSocket,
}

fn dead_port() -> DeadPort {
    let socket = UdpSocket::bind(ANY_PORT).unwrap();
    socket.connect("127.0.0.1:9").unwrap();
    DeadPort {
        addr: socket.local_addr().unwrap(),
        _socket: socket,
    }
}

fn executor(matching: UdpMatching, timeout_ms: u64) -> UdpExecutor {
    UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_millis(timeout_ms),
        matching,
        ..Default::default()
    })
}

fn spec(target: SocketAddr, payload: &[u8]) -> UdpRequestSpec {
    UdpRequestSpec {
        target,
        payload: payload.to_vec().into(),
        expect_response: true,
        response_max_bytes: 65536,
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

async fn run(executor: &UdpExecutor, spec: &UdpRequestSpec) -> ExecutionResult {
    executor.execute(spec, &context()).await
}

async fn run_ok(executor: &UdpExecutor, spec: &UdpRequestSpec) -> ExecutionResult {
    let result = run(executor, spec).await;
    assert!(result.error.is_none(), "{:?}", result.error);
    result
}

/// `(sent, received, lost)` since the last call.
fn counts(executor: &UdpExecutor) -> (u64, u64, u64) {
    let source = executor.packet_counter_source().unwrap();
    let d = source.take_packet_deltas();
    (d.sent, d.received, d.lost)
}

#[compio::test]
async fn overlapping_requests_get_their_own_replies() {
    for matching in BOTH {
        // Answers batches of 50 in reverse order.
        let mut held = Vec::new();
        let server = serve(move |s, peer, data, _| {
            held.push((data.to_vec(), peer));
            if held.len() == 50 {
                for (data, peer) in held.drain(..).rev() {
                    s.send_to(&data, peer).unwrap();
                }
            }
        });
        let executor = executor(matching, 5000);
        for _ in 0..10 {
            // Different sizes tell the replies apart.
            let specs: Vec<_> = (0..50).map(|n| spec(server.addr, &vec![7; n])).collect();
            for r in join_all(specs.iter().map(|spec| run_ok(&executor, spec))).await {
                assert_eq!(r.response_size, r.bytes_sent, "{matching:?}");
            }
        }
        assert_eq!(counts(&executor), (500, 500, 0), "{matching:?}");
        let sockets = match matching {
            UdpMatching::Raw => 50,
            UdpMatching::Sequenced => 1,
        };
        assert_eq!(server.clients(), sockets, "{matching:?}");
    }
}

/// The worker gets no processor until all requests have timed out, and all replies
/// have arrived. More than it takes from the socket in one go.
#[compio::test]
async fn replies_in_the_socket_count_if_the_worker_was_held_up() {
    // Small datagrams that fit into the sockets on both sides, even with the buffers
    // that the kernel allows by default.
    const REQUESTS: usize = 400;
    let timeout = Duration::from_millis(500);
    for matching in BOTH {
        let server = echo_server();
        let executor = UdpExecutor::with_config(UdpConfig {
            request_timeout: timeout,
            matching,
            max_sockets: REQUESTS,
            ..Default::default()
        });
        let spec = spec(server.addr, b"ping");
        let hold_up = async {
            let start = Instant::now();
            while server.datagrams() < REQUESTS {
                let arrived = server.datagrams();
                assert!(start.elapsed() < 20 * timeout, "only {arrived} arrived");
                compio::time::sleep(Duration::from_millis(1)).await;
            }
            std::thread::sleep(timeout + Duration::from_millis(50));
        };
        let requests = join_all((0..REQUESTS).map(|_| run(&executor, &spec)));
        let (results, ()) = futures::join!(requests, hold_up);
        let failed = results.iter().filter(|r| r.error.is_some()).count();
        assert_eq!(failed, 0, "{matching:?}");
        let all = REQUESTS as u64;
        assert_eq!(counts(&executor), (all, all, 0), "{matching:?}");
    }
}

/// The worker is held up, and then told to make room before it gets to the reply.
#[compio::test]
async fn a_reply_in_the_socket_counts_before_its_request_gives_up() {
    for matching in BOTH {
        let (answer, may_answer) = std::sync::mpsc::channel::<()>();
        let server = serve(move |s, peer, data, _| {
            may_answer.recv().unwrap();
            if matching == UdpMatching::Sequenced {
                // More than the worker takes in the turns that a request still gets.
                // Nobody waits for these.
                for _ in 0..400 {
                    s.send_to(&u64::MAX.to_be_bytes(), peer).unwrap();
                }
            }
            s.send_to(data, peer).unwrap();
        });
        let executor = UdpExecutor::with_config(UdpConfig {
            request_timeout: Duration::from_secs(60),
            loss_timeout: Duration::from_millis(50),
            matching,
            ..Default::default()
        });
        executor.set_in_flight_limit(Some(1));
        let spec = spec(server.addr, b"ping");
        let mut request = pin!(run_ok(&executor, &spec));
        while server.datagrams() == 0 {
            assert!(futures::poll!(request.as_mut()).is_pending());
            compio::time::sleep(Duration::from_millis(1)).await;
        }
        // Now it knows that it was sent.
        assert!(futures::poll!(request.as_mut()).is_pending());
        answer.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        executor.in_flight_limit_reached();
        request.await;
    }
}

#[compio::test]
async fn payload_is_sent_as_is_unless_sequenced() {
    let server = echo_server();
    let raw = UdpExecutor::with_timeout(Duration::from_secs(5));
    let mut generator = SimpleUdpGenerator::new(vec![server.addr], b"query".to_vec(), true);
    let r = run_ok(&raw, &generator.generate(&context()).unwrap()).await;
    assert_eq!((r.bytes_sent, r.response_size), (5, 5));

    let sequenced = executor(UdpMatching::Sequenced, 5000);
    for _ in 0..2 {
        run_ok(&sequenced, &generator.generate(&context()).unwrap()).await;
    }
    let expected: [&[u8]; 3] = [
        b"query",
        b"\0\0\0\0\0\0\0\0query",
        b"\0\0\0\0\0\0\0\x01query",
    ];
    assert_eq!(server.seen.lock().unwrap().datagrams, expected);

    // Large payloads take another way to the socket.
    let payload: Vec<u8> = (0..40_000).map(|i| (i % 251) as u8).collect();
    run_ok(&raw, &spec(server.addr, &payload)).await;
    let r = run_ok(&sequenced, &spec(server.addr, &payload)).await;
    assert_eq!(r.bytes_sent, 40_008);
    let seen = &server.seen.lock().unwrap().datagrams[3..];
    assert!(seen[0] == payload);
    assert!(seen[1] == [&2u64.to_be_bytes()[..], &payload].concat());
}

#[compio::test]
async fn silent_server_is_total_loss() {
    for matching in BOTH {
        let server = silent_server();
        let executor = UdpExecutor::with_config(UdpConfig {
            request_timeout: Duration::from_secs(1),
            matching,
            max_sockets: 200,
            ..Default::default()
        });
        let spec = spec(server.addr, b"ping");
        for r in join_all((0..200).map(|_| run(&executor, &spec))).await {
            assert!(matches!(r.error, Some(ExecutionError::Timeout)));
        }
        assert_eq!(counts(&executor), (200, 0, 200), "{matching:?}");
    }
}

#[compio::test]
async fn closed_port_is_total_loss_without_waiting_for_the_timeout() {
    for matching in BOTH {
        let executor = executor(matching, 5000);
        let port = dead_port();
        let spec = spec(port.addr, b"ping");
        let start = Instant::now();
        for _ in 0..100 {
            let r = run(&executor, &spec).await;
            assert!(matches!(r.error, Some(ExecutionError::Protocol(_))));
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(counts(&executor), (100, 0, 100), "{matching:?}");
    }
}

#[compio::test]
async fn closed_port_is_reported_without_expecting_replies() {
    for matching in BOTH {
        let executor = executor(matching, 5000);
        let port = dead_port();
        let mut spec = spec(port.addr, b"ping");
        spec.expect_response = false;
        let mut errors = 0;
        for _ in 0..100 {
            errors += u32::from(run(&executor, &spec).await.error.is_some());
            // Let the socket's reader see the refusal.
            compio::time::sleep(Duration::from_millis(1)).await;
        }
        // Only the first request cannot know yet.
        assert!(errors >= 99, "{matching:?}: {errors} errors");
        assert_eq!(counts(&executor), (100, 0, 0), "{matching:?}");
    }
}

#[compio::test]
async fn requests_in_flight_at_the_end_are_lost_when_flushed() {
    for matching in BOTH {
        let server = silent_server();
        let executor = executor(matching, 60_000);
        let source = executor.packet_counter_source().unwrap();
        let spec = spec(server.addr, b"ping");
        let requests = join_all((0..20).map(|_| run(&executor, &spec)));
        let still_running = compio::time::timeout(Duration::from_secs(1), async {
            futures::join!(requests, async {
                while server.datagrams() < 20 {
                    compio::time::sleep(Duration::from_millis(1)).await;
                }
                compio::time::sleep(Duration::from_millis(5)).await;
                source.flush_outstanding();
                assert_eq!(counts(&executor), (20, 0, 20), "{matching:?}");
            })
        });
        assert!(still_running.await.is_err());
        // Cancelling them afterwards does not count them again.
        assert_eq!(counts(&executor), (0, 0, 0), "{matching:?}");
    }
}

#[compio::test]
async fn late_reply_is_not_mistaken_for_the_next_one() {
    for matching in BOTH {
        // Answers the first datagram only together with the second.
        let mut first = None;
        let server = serve(move |s, peer, data, index| {
            if index == 0 {
                first = Some((data.to_vec(), peer));
                return;
            }
            if let Some((data, peer)) = first.take() {
                let _ = s.send_to(&data, peer);
            }
            s.send_to(data, peer).unwrap();
        });
        let executor = executor(matching, 500);
        let r = run(&executor, &spec(server.addr, b"slow request")).await;
        assert!(matches!(r.error, Some(ExecutionError::Timeout)));
        let r = run_ok(&executor, &spec(server.addr, b"fast")).await;
        assert_eq!(r.response_size, r.bytes_sent, "{matching:?}");
        assert_eq!(counts(&executor), (2, 1, 1), "{matching:?}");
    }
}

#[compio::test]
async fn sequence_numbers_never_sent_are_ignored() {
    let server = serve(|s, peer, data, _| {
        s.send_to(&(1u64 << 40).to_be_bytes(), peer).unwrap();
        s.send_to(b"short", peer).unwrap();
        s.send_to(data, peer).unwrap();
        s.send_to(data, peer).unwrap(); // duplicate
    });
    let executor = executor(UdpMatching::Sequenced, 5000);
    let spec = spec(server.addr, b"ping");
    for _ in 0..50 {
        run_ok(&executor, &spec).await;
    }
    assert_eq!(counts(&executor), (50, 50, 0));
}

#[compio::test]
async fn sockets_are_kept_when_alternating_between_targets() {
    for matching in BOTH {
        let servers = [echo_server(), echo_server()];
        let targets = servers.iter().map(|s| s.addr).collect();
        let mut generator = SimpleUdpGenerator::new(targets, b"ping".to_vec(), true);
        let executor = executor(matching, 5000);
        for _ in 0..20 {
            run_ok(&executor, &generator.generate(&context()).unwrap()).await;
        }
        for server in &servers {
            let seen = (server.datagrams(), server.clients());
            assert_eq!(seen, (10, 1), "{matching:?}");
        }
    }
}

#[compio::test]
async fn sequenced_socket_recovers_when_the_server_comes_back() {
    let port = dead_port();
    let addr = port.addr;
    let executor = executor(UdpMatching::Sequenced, 5000);
    let spec = spec(addr, b"ping");
    assert!(run(&executor, &spec).await.error.is_some());
    drop(port);
    let _server = serve_on(&addr.to_string(), |s, peer, data, _| {
        s.send_to(data, peer).unwrap();
    });
    run_ok(&executor, &spec).await;
}

#[compio::test]
async fn oversized_datagram_is_a_client_error() {
    for matching in BOTH {
        let executor = executor(matching, 5000);
        let r = run(&executor, &spec(dead_port().addr, &[0; 65_508])).await;
        assert!(
            matches!(
                r.error,
                Some(ExecutionError::Client(ClientError::InvalidRequest(_)))
            ),
            "{:?}",
            r.error
        );
        assert_eq!(counts(&executor), (0, 0, 0), "{matching:?}");
    }
}

#[compio::test]
async fn waiting_for_a_socket_is_bounded_by_the_timeout() {
    let server = silent_server();
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_millis(500),
        max_sockets: 1,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    let results = join_all((0..2).map(|_| run(&executor, &spec))).await;
    assert!(matches!(results[0].error, Some(ExecutionError::Timeout)));
    assert!(matches!(
        results[1].error,
        Some(ExecutionError::Client(ClientError::PoolExhausted {
            limit: 1
        }))
    ));
    // The second one may get the socket of the first in its last moments. Then it has no time
    // for a reply, so its datagram does not count as lost.
    let packets = executor.packet_counter_source().unwrap();
    let packets = packets.take_packet_deltas();
    let counted = (packets.received, packets.lost, packets.given_up);
    assert_eq!(counted, (0, 1, packets.sent - 1));
}

/// Answers all but every `n`th datagram.
fn lossy_server(n: usize) -> Server {
    serve(move |s, peer, data, index| {
        if index % n != n - 1 {
            s.send_to(data, peer).unwrap();
        }
    })
}

#[compio::test]
async fn lost_replies_do_not_take_sockets_from_other_requests() {
    let server = lossy_server(10);
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(4),
        loss_timeout: Duration::from_millis(100),
        max_sockets: 8,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    // More tasks than sockets, and more losses than sockets.
    let tasks = join_all((0..16).map(|_| async {
        let mut results = Vec::new();
        while server.datagrams() < 300 {
            results.push(run(&executor, &spec).await);
        }
        results
    }));
    let (mut answered, mut given_up, mut lost) = (0, 0, 0);
    let start = Instant::now();
    for r in tasks.await.into_iter().flatten() {
        match r.error {
            None => answered += 1,
            // Nobody waited long enough to call it lost.
            Some(ExecutionError::Client(ClientError::GaveUp { after })) => {
                assert!(after >= Duration::from_millis(100));
                given_up += 1;
            }
            // The last ones, whose sockets nobody needs any more.
            Some(ExecutionError::Timeout) => lost += 1,
            other => panic!("{other:?}"),
        }
    }
    assert!(answered >= 260 && given_up >= 18, "{answered} {given_up}");
    let sent = answered + given_up + lost;
    assert_eq!(counts(&executor), (sent, answered, lost));
    assert!(start.elapsed() < Duration::from_secs(12));
}

/// Answers every datagram `delay` after it arrived.
fn slow_server(delay: Duration) -> Server {
    let (tx, rx) = std::sync::mpsc::channel::<(Instant, UdpSocket, SocketAddr)>();
    std::thread::spawn(move || {
        for (due, socket, peer) in rx {
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            socket.send_to(b"pong", peer).unwrap();
        }
    });
    serve(move |s, peer, _, _| {
        let due = Instant::now() + delay;
        tx.send((due, s.try_clone().unwrap(), peer)).unwrap();
    })
}

/// Answers a datagram as many milliseconds later as `delay` returns for its
/// index, or never.
fn delayed_server(delay: impl Fn(usize) -> Option<u64> + Send + 'static) -> Server {
    serve(move |s, peer, data, index| {
        if let Some(delay) = delay(index) {
            reply_after(delay, s, peer, data);
        }
    })
}

fn reply_after(delay: u64, socket: &UdpSocket, peer: SocketAddr, data: &[u8]) {
    let (socket, data) = (socket.try_clone().unwrap(), data.to_vec());
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(delay));
        socket.send_to(&data, peer).unwrap();
    });
}

#[compio::test]
async fn slow_replies_are_neither_given_up_nor_lost_when_sockets_run_out() {
    let server = slow_server(Duration::from_millis(300));
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(10),
        loss_timeout: Duration::from_millis(200),
        max_sockets: 12,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    // 60 requests per second, but the sockets are only enough for 40.
    let tasks = join_all((0..120).map(|i| {
        let (executor, spec) = (&executor, &spec);
        async move {
            compio::time::sleep(Duration::from_secs_f64(f64::from(i) / 60.0)).await;
            run(executor, spec).await
        }
    }));
    let (mut answered, mut given_up) = (0, 0);
    for r in tasks.await {
        match r.error {
            None => answered += 1,
            Some(ExecutionError::Client(ClientError::GaveUp { .. })) => given_up += 1,
            Some(ExecutionError::Client(ClientError::PoolExhausted { limit: 12 })) => {}
            other => panic!("{other:?}"),
        }
    }
    // One is given up before the first reply has shown that the server is
    // alive; a few more if this machine is too busy to answer in time.
    assert!(answered >= 70 && given_up <= 5, "{answered} {given_up}");
    assert_eq!(counts(&executor).2, 0);
}

#[compio::test]
async fn sockets_become_available_soon_after_a_server_comes_back() {
    let back = Arc::new(AtomicUsize::new(0));
    let is_back = back.clone();
    let server = serve(move |s, peer, data, _| {
        if is_back.load(SeqCst) > 0 {
            s.send_to(data, peer).unwrap();
        }
    });
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(60),
        loss_timeout: Duration::from_millis(100),
        max_sockets: 4,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    let mut stuck: FuturesUnordered<_> = (0..4).map(|_| run(&executor, &spec)).collect();
    let others = async {
        compio::time::sleep(Duration::from_millis(300)).await;
        back.store(1, SeqCst);
        let start = Instant::now();
        while run(&executor, &spec).await.error.is_some() {}
        start.elapsed()
    };
    let mut others = pin!(others);
    let recovery = loop {
        futures::select_biased! {
            elapsed = others.as_mut().fuse() => break elapsed,
            r = stuck.select_next_some() => assert!(matches!(
                r.error,
                Some(ExecutionError::Client(ClientError::GaveUp { .. }))
            )),
        }
    };
    assert!(recovery < Duration::from_secs(10), "{recovery:?}");
}

/// Counts how often a future is polled.
struct Polls<F>(F, usize);

impl<F: Future + Unpin> Future for Polls<F> {
    type Output = usize;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<usize> {
        self.1 += 1;
        Pin::new(&mut self.0).poll(cx).map(|_| self.1)
    }
}

#[compio::test]
async fn queued_requests_are_not_woken_for_each_other() {
    let server = silent_server();
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(1),
        loss_timeout: Duration::from_millis(200),
        max_sockets: 40,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    let tasks: FuturesUnordered<_> = (0..240)
        .map(|i| {
            let (executor, spec) = (&executor, &spec);
            async move {
                // Those with a socket become overdue one after the other.
                compio::time::sleep(Duration::from_millis(i.min(40))).await;
                Polls(Box::pin(run(executor, spec)), 0).await
            }
        })
        .collect();
    let polls: Vec<usize> = tasks.collect().await;
    let most = polls.iter().max().unwrap();
    assert!(*most <= 8, "polled {most} times");
}

#[compio::test]
async fn sockets_of_removed_targets_are_closed() {
    for matching in BOTH {
        let (removed, kept) = (echo_server(), echo_server());
        let executor = executor(matching, 5000);
        for server in [&removed, &kept] {
            run_ok(&executor, &spec(server.addr, b"ping")).await;
        }
        let targets = Targets::resolve(vec![kept.addr.to_string()], Protocol::Udp).unwrap();
        executor.update_targets(&targets);
        // One that comes back starts over, with another local port.
        for server in [&removed, &kept] {
            run_ok(&executor, &spec(server.addr, b"ping")).await;
        }
        assert_eq!((removed.clients(), kept.clients()), (2, 1), "{matching:?}");
    }
    // The same for requests that expect no reply.
    let (removed, kept) = (silent_server(), silent_server());
    let executor = executor(UdpMatching::Raw, 5000);
    let send_to_both = async || {
        for server in [&removed, &kept] {
            let mut spec = spec(server.addr, b"ping");
            spec.expect_response = false;
            run_ok(&executor, &spec).await;
        }
    };
    send_to_both().await;
    let targets = Targets::resolve(vec![kept.addr.to_string()], Protocol::Udp).unwrap();
    executor.update_targets(&targets);
    send_to_both().await;
    while removed.datagrams() + kept.datagrams() < 4 {
        compio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!((removed.clients(), kept.clients()), (2, 1));
}

fn gave_up(r: &ExecutionResult) -> bool {
    matches!(
        r.error,
        Some(ExecutionError::Client(ClientError::GaveUp { .. }))
    )
}

#[compio::test]
async fn sockets_of_a_removed_silent_target_go_to_the_others() {
    let (removed, kept) = (silent_server(), echo_server());
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(60),
        loss_timeout: Duration::from_millis(200),
        max_sockets: 4,
        ..Default::default()
    });
    let to_removed = spec(removed.addr, b"ping");
    let to_kept = spec(kept.addr, b"ping");
    let stuck = join_all((0..4).map(|_| run(&executor, &to_removed)));
    let others = async {
        compio::time::sleep(Duration::from_millis(300)).await;
        let targets = Targets::resolve(vec![kept.addr.to_string()], Protocol::Udp).unwrap();
        executor.update_targets(&targets);
        join_all((0..4).map(|_| run(&executor, &to_kept))).await
    };
    let start = Instant::now();
    let (stuck, others) = futures::future::join(stuck, others).await;
    // All at once, not one after the other as for a target that is only silent.
    assert!(stuck.iter().all(gave_up), "{stuck:?}");
    assert!(others.iter().all(|r| r.error.is_none()), "{others:?}");
    assert!(start.elapsed() < Duration::from_secs(20));
}

/// A request that waits already must not have to look for itself.
#[compio::test]
async fn waiting_requests_get_the_sockets_of_a_removed_target_at_once() {
    let (removed, kept) = (silent_server(), echo_server());
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(60),
        loss_timeout: Duration::from_secs(1),
        max_sockets: 2,
        ..Default::default()
    });
    let (to_removed, to_kept) = (spec(removed.addr, b"ping"), spec(kept.addr, b"ping"));
    let stuck = join_all((0..2).map(|_| run(&executor, &to_removed)));
    let waiting = async {
        compio::time::sleep(Duration::from_millis(800)).await;
        let r = run(&executor, &to_kept).await;
        (r, Instant::now())
    };
    let update = async {
        compio::time::sleep(Duration::from_millis(1100)).await;
        let targets = Targets::resolve(vec![kept.addr.to_string()], Protocol::Udp).unwrap();
        executor.update_targets(&targets);
        Instant::now()
    };
    let both = futures::future::join(waiting, update);
    let ((r, answered_at), updated_at) = match futures::future::select(pin!(both), stuck).await {
        futures::future::Either::Left((both, _)) => both,
        futures::future::Either::Right((stuck, _)) => panic!("{stuck:?}"),
    };
    assert!(r.error.is_none(), "{r:?}");
    // Otherwise it would look again after a second, 700 ms later.
    let took = answered_at.duration_since(updated_at);
    assert!(took < Duration::from_millis(500), "{took:?}");
}

/// The second of two requests that wait can only get the socket of a request
/// whose reply is lost, and that is clear only when another reply arrives.
#[compio::test]
async fn reply_shows_that_an_earlier_one_is_lost() {
    let server = serve(|s, peer, data, index| match index {
        0 | 3 => {}
        2 => {
            std::thread::sleep(Duration::from_millis(250));
            s.send_to(data, peer).unwrap();
        }
        _ => {
            s.send_to(data, peer).unwrap();
        }
    });
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(60),
        loss_timeout: Duration::from_secs(1),
        max_sockets: 2,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    let after = |ms| {
        let request = run(&executor, &spec);
        async move {
            compio::time::sleep(Duration::from_millis(ms)).await;
            let start = Instant::now();
            (request.await, start.elapsed())
        }
    };
    let mut lost = pin!(after(0).fuse());
    let mut in_time = pin!(futures::future::join(after(500), after(1050)).fuse());
    let mut waiting: FuturesUnordered<_> = [after(1100), after(1100)].into_iter().collect();
    loop {
        futures::select_biased! {
            (r, _) = lost => assert!(gave_up(&r), "{r:?}"),
            ((a, _), (b, _)) = in_time => assert!(a.error.is_none() && b.error.is_none()),
            (r, elapsed) = waiting.select_next_some() => {
                assert!(r.error.is_none(), "{r:?}");
                // Otherwise it would look again after a second.
                assert!(elapsed < Duration::from_millis(800), "{elapsed:?}");
                break;
            }
        }
    }
}

#[compio::test]
async fn unanswered_requests_give_up_before_the_in_flight_limit_is_reached() {
    for matching in BOTH {
        let server = serve(|s, peer, data, index| {
            if index >= 6 {
                s.send_to(data, peer).unwrap();
            }
        });
        let executor = UdpExecutor::with_config(UdpConfig {
            request_timeout: Duration::from_secs(60),
            loss_timeout: Duration::from_millis(100),
            matching,
            ..Default::default()
        });
        executor.set_in_flight_limit(Some(8)); // six are fine
        let spec = spec(server.addr, b"ping");
        let mut stuck: FuturesUnordered<_> = (0..6).map(|_| run(&executor, &spec)).collect();
        assert!(futures::poll!(stuck.next()).is_pending());
        let others = async {
            compio::time::sleep(Duration::from_millis(200)).await;
            for _ in 0..3 {
                run_ok(&executor, &spec).await;
            }
        };
        let mut others = pin!(others.fuse());
        let mut given_up = 0;
        loop {
            futures::select_biased! {
                r = stuck.select_next_some() => {
                    assert!(gave_up(&r), "{matching:?}: {r:?}");
                    given_up += 1;
                }
                () = others => break,
            }
        }
        // One made room for all three, as they came one after the other.
        assert_eq!(given_up, 1, "{matching:?}");
        let packets = executor
            .packet_counter_source()
            .unwrap()
            .take_packet_deltas();
        assert_eq!((packets.sent, packets.received), (9, 3), "{matching:?}");
        assert_eq!((packets.lost, packets.given_up), (0, 1), "{matching:?}");
        let loss = packets.loss().unwrap();
        // Of the four that are over.
        assert_eq!((loss.min, loss.max), (0.0, 0.25));
    }
}

#[compio::test]
async fn sockets_are_not_reclaimed_while_there_are_others() {
    let server = silent_server();
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_millis(200),
        loss_timeout: Duration::from_millis(1),
        max_sockets: 10,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    for r in join_all((0..10).map(|_| run(&executor, &spec))).await {
        assert!(matches!(r.error, Some(ExecutionError::Timeout)));
        assert!(r.timing.total >= Duration::from_millis(200));
    }
}

#[compio::test]
async fn running_out_of_sockets_is_reported_long_before_the_timeout() {
    let server = silent_server();
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(60),
        loss_timeout: Duration::from_millis(50),
        max_sockets: 2,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    let tasks: FuturesUnordered<_> = (0..10).map(|_| run(&executor, &spec)).collect();
    // One takes over a socket from an earlier one, to see whether the server is
    // still silent. It and the other earlier one wait for the request timeout.
    let start = Instant::now();
    let results: Vec<_> = tasks.take(8).collect().await;
    assert!(start.elapsed() < Duration::from_secs(20));
    let exhausted = results
        .iter()
        .filter(|r| {
            matches!(
                r.error,
                Some(ExecutionError::Client(ClientError::PoolExhausted {
                    limit: 2
                }))
            )
        })
        .count();
    assert!(exhausted >= 6, "{results:?}");
}

#[compio::test]
async fn duplicate_is_not_the_reply_to_the_next_request() {
    for matching in BOTH {
        let duplicates = Arc::new(AtomicUsize::new(0));
        let sent = duplicates.clone();
        let server = serve(move |s, peer, data, _| {
            s.send_to(data, peer).unwrap();
            s.send_to(data, peer).unwrap();
            sent.fetch_add(1, SeqCst);
        });
        let executor = executor(matching, 5000);
        run_ok(&executor, &spec(server.addr, b"a longer request")).await;
        while duplicates.load(SeqCst) == 0 {
            compio::time::sleep(Duration::from_millis(1)).await;
        }
        let r = run_ok(&executor, &spec(server.addr, b"short")).await;
        assert_eq!(r.response_size, r.bytes_sent, "{matching:?}");
    }
}

#[compio::test]
async fn ipv6_target() {
    if UdpSocket::bind("[::1]:0").is_err() {
        eprintln!("no IPv6 loopback; nothing to test");
        return;
    }
    let server = serve_on("[::1]:0", |s, peer, data, _| {
        s.send_to(data, peer).unwrap();
    });
    for matching in BOTH {
        run_ok(&executor(matching, 5000), &spec(server.addr, b"ping")).await;
    }
}

/// Everything in flight is lost and nothing more can be sent, so there is no
/// evidence. That the worker keeps dropping requests has to be enough.
#[compio::test]
async fn sending_resumes_after_an_outage_that_filled_the_in_flight_limit() {
    const LIMIT: usize = 8;
    for matching in BOTH {
        let server = serve(|s, peer, data, index| {
            if index >= LIMIT {
                s.send_to(data, peer).unwrap();
            }
        });
        let executor = UdpExecutor::with_config(UdpConfig {
            request_timeout: Duration::from_secs(60),
            loss_timeout: Duration::from_millis(100),
            matching,
            ..Default::default()
        });
        executor.set_in_flight_limit(Some(LIMIT));
        let spec = spec(server.addr, b"ping");
        let mut stuck: FuturesUnordered<_> = (0..LIMIT).map(|_| run(&executor, &spec)).collect();
        assert!(futures::poll!(stuck.next()).is_pending());
        // Too early to give up on any.
        executor.in_flight_limit_reached();
        assert!(futures::poll!(stuck.next()).is_pending());
        while server.datagrams() < LIMIT {
            assert!(futures::poll!(stuck.next()).is_pending());
            compio::time::sleep(Duration::from_millis(1)).await;
        }
        // While they wait for replies.
        let wait = compio::time::sleep(Duration::from_millis(150));
        futures::select_biased! {
            r = stuck.next().fuse() => panic!("{r:?}"),
            () = pin!(wait.fuse()) => {}
        }

        // One makes room to find out.
        for _ in 0..3 {
            executor.in_flight_limit_reached();
        }
        assert!(gave_up(&stuck.next().await.unwrap()), "{matching:?}");
        assert!(futures::poll!(stuck.next()).is_pending(), "{matching:?}");
        run_ok(&executor, &spec).await;
        // The server is back. The answer to a request that was sent after that shows
        // that the others will not be answered.
        run_ok(&executor, &spec).await;
        for _ in 0..3 {
            executor.in_flight_limit_reached();
            assert!(gave_up(&stuck.next().await.unwrap()), "{matching:?}");
        }
    }
}

/// The sockets are only enough for a quarter of the requests. The server is not
/// to blame for that.
#[compio::test]
async fn waiting_for_a_socket_is_not_packet_loss() {
    let server = slow_server(Duration::from_millis(300));
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_millis(600),
        max_sockets: 4,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    // It is known then how long replies take. Without that, all would be sent.
    for _ in 0..2 {
        run_ok(&executor, &spec).await;
    }
    counts(&executor);
    let tasks = join_all((0..150).map(|i| {
        let (executor, spec) = (&executor, &spec);
        async move {
            compio::time::sleep(Duration::from_millis(20) * i).await;
            run(executor, spec).await
        }
    }));
    let mut answered = 0;
    for r in tasks.await {
        match r.error {
            None => answered += 1,
            Some(ExecutionError::Client(ClientError::PoolExhausted { limit: 4 })) => {}
            other => panic!("{other:?}"),
        }
    }
    // 40 are possible. The time of the sockets is not wasted on requests that
    // are sent too late.
    assert!(answered >= 25, "only {answered}");
    let (sent, _, lost) = counts(&executor);
    assert_eq!(lost, 0);
    assert!(answered * 4 >= sent * 3, "{answered} of {sent}");
}

/// Waiting for a socket first does not make a dead server look better.
#[compio::test]
async fn all_is_lost_at_a_dead_server_also_with_few_sockets() {
    let server = silent_server();
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_millis(400),
        loss_timeout: Duration::from_millis(100),
        max_sockets: 4,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    let tasks = join_all((0..60).map(|i| {
        let (executor, spec) = (&executor, &spec);
        async move {
            compio::time::sleep(Duration::from_millis(20) * i).await;
            run(executor, spec).await
        }
    }));
    let results = tasks.await;
    let packets = executor.packet_counter_source().unwrap();
    let packets = packets.take_packet_deltas();
    // Except for those that made room to see whether the server is back.
    let given_up = results.iter().filter(|r| gave_up(r)).count() as u64;
    assert_eq!(packets.given_up, given_up);
    assert_eq!(packets.lost, packets.sent - given_up);
    assert!(packets.lost >= 8, "{packets:?}");
}

/// A duplicate can arrive while the next request waits, and hide that its reply
/// is lost. Raw datagrams do not tell, but there are too many replies.
#[compio::test]
async fn surplus_replies_are_a_sign_of_hidden_loss() {
    for (matching, payload, least_surplus) in [
        (UdpMatching::Raw, b"ping".as_slice(), 30),
        (UdpMatching::Raw, b"", 30),
        (UdpMatching::Sequenced, b"ping", 0),
    ] {
        let (tx, rx) = std::sync::mpsc::channel::<(Instant, UdpSocket, Vec<u8>, SocketAddr)>();
        std::thread::spawn(move || {
            for (due, socket, data, peer) in rx {
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                socket.send_to(&data, peer).unwrap();
            }
        });
        let server = serve(move |s, peer, data, index| {
            if index % 10 != 9 {
                s.send_to(data, peer).unwrap();
                let due = Instant::now() + Duration::from_millis(5);
                let again = (due, s.try_clone().unwrap(), data.to_vec(), peer);
                tx.send(again).unwrap();
            }
        });
        let executor = executor(matching, 100);
        let spec = spec(server.addr, payload);
        for i in 0..100 {
            run(&executor, &spec).await;
            // Before the duplicate arrives, or after it.
            let pause = if i % 2 == 0 { 1 } else { 10 };
            compio::time::sleep(Duration::from_millis(pause)).await;
        }
        let packets = executor.packet_counter_source().unwrap();
        let packets = packets.take_packet_deltas();
        let loss = packets.loss().unwrap();
        assert!(loss.min <= 0.1 && loss.max >= 0.1, "{packets:?}");
        assert!(packets.surplus >= least_surplus, "{packets:?}");
        if matching == UdpMatching::Sequenced {
            assert_eq!((packets.lost, packets.surplus), (10, 0));
        }
    }
}

fn pool_exhausted(r: &ExecutionResult) -> bool {
    matches!(
        r.error,
        Some(ExecutionError::Client(ClientError::PoolExhausted { .. }))
    )
}

/// The second request gets the socket after 600 ms, when the first one times
/// out. By then, it is known that the remaining 400 ms are plenty.
#[compio::test]
async fn a_request_that_had_as_much_time_as_others_needed_is_lost() {
    let server = delayed_server(|index| (index < 20).then_some(0));
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(1),
        loss_timeout: Duration::from_secs(10),
        max_sockets: 1,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    for _ in 0..20 {
        run_ok(&executor, &spec).await;
    }
    let results = join_all([0, 400].map(|start| {
        let (executor, spec) = (&executor, &spec);
        async move {
            compio::time::sleep(Duration::from_millis(start)).await;
            run(executor, spec).await
        }
    }));
    for result in results.await {
        assert!(matches!(result.error, Some(ExecutionError::Timeout)));
    }
    let packets = executor.packet_counter_source().unwrap();
    let packets = packets.take_packet_deltas();
    assert_eq!((packets.sent, packets.received), (22, 20));
    assert_eq!((packets.lost, packets.given_up), (2, 0));
}

/// The last request gets a socket after 600 ms, when there was one reply. The
/// remaining 1400 ms are enough by all that is known then, but others need more.
#[compio::test]
async fn a_request_that_had_less_time_than_others_needed_is_not_lost() {
    let delays = [Some(1700), Some(1700), Some(600), None];
    let server = delayed_server(move |index| delays[index]);
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(2),
        loss_timeout: Duration::from_secs(10),
        max_sockets: 3,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    let results = join_all((0..4).map(|_| run(&executor, &spec))).await;
    assert!(
        results[..3].iter().all(|r| r.error.is_none()),
        "{results:?}"
    );
    assert!(pool_exhausted(&results[3]), "{results:?}");
    let packets = executor.packet_counter_source().unwrap();
    let packets = packets.take_packet_deltas();
    assert_eq!((packets.sent, packets.received), (4, 3));
    assert_eq!((packets.lost, packets.given_up), (0, 1));
}

/// A request gets a socket after 2 s, when those before it time out, and then no
/// reply for 600 ms. Later ones are answered: at once, which says nothing about a
/// server that takes 200 ms, or when the missing reply is overdue.
#[compio::test]
async fn a_request_is_lost_if_later_ones_are_answered_when_it_is_overdue() {
    let test = |start, lost| async move {
        // Which of the waiting ones is sent first is left to chance.
        let server = serve(|s, peer, data, _| match data {
            b"slow" => reply_after(200, s, peer, data),
            b"fast" => reply_after(0, s, peer, data),
            _ => {}
        });
        let executor = UdpExecutor::with_config(UdpConfig {
            request_timeout: Duration::from_secs(2),
            loss_timeout: Duration::from_secs(10),
            max_sockets: 3,
            ..Default::default()
        });
        let [slow, silent, fast] =
            [b"slow", b"lost", b"fast"].map(|payload| spec(server.addr, payload));
        for result in join_all((0..3).map(|_| run(&executor, &slow))).await {
            assert!(result.error.is_none(), "{result:?}");
        }
        let requests = [0, 0, 0, 600].map(|start| (start, &silent));
        let later = [(start, &fast); 2];
        let results = join_all(requests.into_iter().chain(later).map(|(start, spec)| {
            let executor = &executor;
            async move {
                compio::time::sleep(Duration::from_millis(start)).await;
                run(executor, spec).await
            }
        }));
        let results = results.await;
        for (i, result) in results.iter().enumerate() {
            assert_eq!(result.error.is_none(), i > 3, "{results:?}");
        }
        let packets = executor.packet_counter_source().unwrap();
        let packets = packets.take_packet_deltas();
        assert_eq!((packets.sent, packets.received), (9, 5));
        assert_eq!((packets.lost, packets.given_up), (lost, 4 - lost));
    };
    futures::future::join(test(700, 3), test(2400, 4)).await;
}

/// The only socket becomes free after 2 s. The second request has 600 ms left
/// then, which was plenty until the server became slower. The last one overtakes
/// the third, which has even less time, and finds out.
#[compio::test]
async fn a_server_that_becomes_slower_is_noticed_although_sockets_are_short() {
    let server = delayed_server(|index| Some(if index < 5 { 0 } else { 1000 }));
    let silent = silent_server();
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(2),
        loss_timeout: Duration::from_secs(10),
        max_sockets: 1,
        ..Default::default()
    });
    let (spec, other) = (spec(server.addr, b"ping"), spec(silent.addr, b"ping"));
    for _ in 0..5 {
        run_ok(&executor, &spec).await;
    }
    let requests = [(0, &other), (600, &spec), (700, &spec), (2300, &spec)];
    let results = join_all(requests.map(|(start, spec)| {
        let executor = &executor;
        async move {
            compio::time::sleep(Duration::from_millis(start)).await;
            run(executor, spec).await
        }
    }));
    let results = results.await;
    assert!(matches!(results[0].error, Some(ExecutionError::Timeout)));
    assert!(pool_exhausted(&results[1]), "{results:?}");
    assert!(pool_exhausted(&results[2]), "{results:?}");
    assert!(results[3].error.is_none(), "{results:?}");
    assert_eq!(server.datagrams(), 7);
    let packets = executor.packet_counter_source().unwrap();
    let packets = packets.take_packet_deltas();
    assert_eq!((packets.sent, packets.received), (8, 6));
    // The one that the silent server got.
    assert_eq!((packets.lost, packets.given_up), (1, 1));
}

/// However long it had waited, there would be no reply.
#[compio::test]
async fn a_request_that_is_refused_is_lost_even_if_it_had_to_wait_before() {
    let server = serve(|s, peer, data, index| {
        if index == 2 {
            // From now on, the port accepts nothing from the client.
            s.connect("127.0.0.1:9").unwrap();
        }
        reply_after(100, s, peer, data);
    });
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(5),
        loss_timeout: Duration::from_secs(10),
        max_sockets: 1,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    let results = join_all((0..4).map(|_| run(&executor, &spec))).await;
    assert!(
        results[..3].iter().all(|r| r.error.is_none()),
        "{results:?}"
    );
    let refused = matches!(results[3].error, Some(ExecutionError::Protocol(_)));
    assert!(refused, "{results:?}");
    let packets = executor.packet_counter_source().unwrap();
    let packets = packets.take_packet_deltas();
    assert_eq!((packets.sent, packets.received), (4, 3));
    assert_eq!((packets.lost, packets.given_up), (1, 0));
}

/// The request that waited for it cannot use it any more, but later ones can.
#[compio::test]
async fn a_socket_that_comes_too_late_is_kept() {
    let server = delayed_server(|index| Some(if index < 3 { 600 } else { 0 }));
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(1),
        max_sockets: 1,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    // A single slow reply could be an exception.
    for _ in 0..2 {
        run_ok(&executor, &spec).await;
    }
    let results = join_all((0..2).map(|_| run(&executor, &spec))).await;
    assert!(results[0].error.is_none(), "{results:?}");
    assert!(pool_exhausted(&results[1]), "{results:?}");
    run_ok(&executor, &spec).await;
    // The one in the middle was not sent.
    assert_eq!((server.datagrams(), server.clients()), (4, 1));
}

/// While lost requests hold all sockets, others queue up. If the server came
/// back and got them all at once, it might lose most of them again.
#[compio::test]
async fn a_backlog_is_not_sent_at_once_after_an_outage() {
    const SOCKETS: usize = 20;
    // Shows that the server usually does not lose that many.
    const BEFORE: usize = 100;
    let server = serve(|s, peer, data, index| {
        if !(BEFORE..BEFORE + SOCKETS).contains(&index) {
            s.send_to(data, peer).unwrap();
        }
    });
    let executor = UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(60),
        // Requests that test whether the server is back are sent at least a
        // sixteenth of this apart.
        loss_timeout: Duration::from_secs(1),
        max_sockets: SOCKETS,
        ..Default::default()
    });
    let spec = spec(server.addr, b"ping");
    for _ in 0..BEFORE {
        run_ok(&executor, &spec).await;
    }
    let mut lost: FuturesUnordered<_> = (0..SOCKETS).map(|_| run(&executor, &spec)).collect();
    while server.datagrams() < BEFORE + SOCKETS {
        let step = pin!(compio::time::sleep(Duration::from_millis(1)));
        futures::future::select(lost.next(), step).await;
    }

    let backlog = join_all((0..100).map(|_| run(&executor, &spec)));
    let results = {
        let lost = lost.by_ref().for_each(|_| async {});
        match futures::future::select(pin!(backlog), pin!(lost)).await {
            futures::future::Either::Left((results, _)) => results,
            // They give up together, so either can end first.
            futures::future::Either::Right(((), backlog)) => backlog.await,
        }
    };
    let answered = results.iter().filter(|r| r.error.is_none()).count();
    let not_sent = results.iter().filter(|r| {
        let error = r.error.as_ref();
        error
            .is_some_and(|e| matches!(e, ExecutionError::Client(ClientError::PoolExhausted { .. })))
    });
    assert_eq!(answered + not_sent.count(), 100);
    // Some are sent one by one to find out whether the server is back, usually one
    // or two. If this machine is slow to answer them, it can be a few more.
    assert!((1..SOCKETS).contains(&answered), "{answered} sent");
    // Later ones are sent as usual.
    for _ in 0..50 {
        run_ok(&executor, &spec).await;
    }
}

/// Answers at most `per_second` datagrams, and the same for 50 ms at once.
/// Counts those that it answers. At the start it is `silent` for a while.
fn capped_server(per_second: f64, silent: Duration, answered: Arc<AtomicUsize>) -> Server {
    let burst = per_second / 20.0;
    let start = Instant::now();
    let (mut tokens, mut last) = (burst, start);
    serve(move |s, peer, data, _| {
        let now = Instant::now();
        if now - start < silent {
            return;
        }
        tokens = burst.min(tokens + (now - last).as_secs_f64() * per_second);
        last = now;
        if tokens >= 1.0 {
            tokens -= 1.0;
            answered.fetch_add(1, SeqCst);
            s.send_to(data, peer).unwrap();
        }
    })
}

/// This process gets no CPU for a while. The requests that were due meanwhile
/// are too many at once, but the rate is one that the server can handle.
#[compio::test]
async fn a_server_near_its_limit_recovers_from_a_stall_of_the_client() {
    recovers(1200.0, 600, Duration::ZERO, Duration::from_millis(900)).await;
}

/// The same if the requests wait because the server is silent, and has never
/// answered before.
#[compio::test]
async fn a_server_near_its_limit_recovers_from_an_outage_at_the_start() {
    // With few sockets, few requests are lost.
    let silent = Duration::from_millis(2500);
    let many = recovers(300.0, 32, silent, Duration::ZERO);
    let few = recovers(65.0, 8, silent, Duration::ZERO);
    futures::future::join(many, few).await;
}

/// Whether a server near its limit answers most of `rate` requests per second three seconds after it
/// was `silent`, or this process had a `pause`.
///
/// The machine may hold this up again. After more than 50 ms, the requests are
/// again too many at once, and the server loses some. That is no fault of the
/// client, so wait until this ran without a pause for three seconds.
async fn recovers(rate: f64, max_sockets: usize, silent: Duration, pause: Duration) {
    const SECOND: Duration = Duration::from_secs(1);
    let answered = Arc::new(AtomicUsize::new(0));
    let server = capped_server(rate * 1.08, silent, answered.clone());
    let executor = Rc::new(UdpExecutor::with_config(UdpConfig {
        request_timeout: Duration::from_secs(60),
        max_sockets,
        ..Default::default()
    }));
    let spec = Rc::new(spec(server.addr, b"ping"));
    let start = Instant::now();
    let due = |n: usize| start + Duration::from_secs_f64(n as f64 / rate);
    let mut sent = 0;
    let mut has_stalled = false;
    let (mut last_run, mut undisturbed_since) = (start, start + silent);
    let mut in_last_second = None;
    loop {
        if !has_stalled && start.elapsed() > SECOND {
            std::thread::sleep(pause);
            has_stalled = true;
        }
        while due(sent) <= Instant::now() {
            let (executor, spec) = (executor.clone(), spec.clone());
            compio::runtime::spawn(async move { run(&executor, &spec).await }).detach();
            sent += 1;
        }
        compio::time::sleep(Duration::from_millis(1)).await;
        let now = Instant::now();
        if now - last_run > Duration::from_millis(40) {
            (undisturbed_since, in_last_second) = (now.max(start + silent), None);
        }
        last_run = now;
        let undisturbed = now.saturating_duration_since(undisturbed_since);
        if undisturbed >= 2 * SECOND && has_stalled {
            in_last_second.get_or_insert_with(|| answered.load(SeqCst));
        }
        if let Some(before) = in_last_second.filter(|_| undisturbed >= 3 * SECOND) {
            let answered = answered.load(SeqCst) - before;
            assert!(answered as f64 >= rate * 0.7, "{answered} per second");
            return;
        }
        assert!(start.elapsed() < 60 * SECOND, "this machine is too busy");
    }
}

/// Requests come faster than the sockets allow, and all have to queue. Then the
/// server takes much longer for one in five, or never answers it. As they have
/// little time left when they are sent, both look the same.
#[compio::test]
async fn slow_replies_to_some_requests_are_told_from_lost_ones() {
    for (delay, is_lost) in [(Some(300), false), (None, true)] {
        // How many are slow or get no reply.
        let special = Arc::new(AtomicUsize::new(0));
        let (count, start) = (special.clone(), Instant::now());
        let server = delayed_server(move |index| {
            if index % 5 != 0 || start.elapsed() < Duration::from_secs(2) {
                return Some(20);
            }
            count.fetch_add(1, SeqCst);
            delay
        });
        let executor = UdpExecutor::with_config(UdpConfig {
            request_timeout: Duration::from_millis(800),
            loss_timeout: Duration::from_secs(10),
            max_sockets: 16,
            ..Default::default()
        });
        let spec = spec(server.addr, b"ping");
        let requests = join_all((0..15_000).map(|i| {
            let (executor, spec) = (&executor, &spec);
            async move {
                compio::time::sleep(Duration::from_micros(667) * i).await;
                run(executor, spec).await
            }
        }));
        let packets = executor.packet_counter_source().unwrap();
        // Requests that show how long it takes are selected at random. In more
        // than 100,000 simulated runs, one of them was slow within 2.4 s. The
        // simulation in netanvil-net also tests that rule itself.
        let judge = async {
            compio::time::sleep(Duration::from_secs(6)).await;
            packets.take_packet_deltas();
            special.store(0, SeqCst);
        };
        futures::future::join(requests, judge).await;
        let packets = packets.take_packet_deltas();
        let special = special.load(SeqCst) as u64;
        assert!(special > 20, "{special}, {packets:?}");
        if is_lost {
            assert!(packets.lost > special / 4, "{special}, {packets:?}");
        } else {
            assert!(packets.lost < special / 10, "{special}, {packets:?}");
        }
    }
}

#[compio::test]
async fn bodies_are_the_payloads_of_replies() {
    let server = echo_server();
    for matching in BOTH {
        for keep_response_bodies in [true, false] {
            let executor = UdpExecutor::with_config(UdpConfig {
                matching,
                keep_response_bodies,
                ..Default::default()
            });
            for payload in [&b"ping"[..], b"", b"\xff\0", &[b'x'; 40_000]] {
                let r = run_ok(&executor, &spec(server.addr, payload)).await;
                let expected = keep_response_bodies.then_some(payload);
                assert!(r.response_body.as_deref() == expected, "{matching:?}");
                assert_eq!(r.status, None);
            }
        }
    }
}
