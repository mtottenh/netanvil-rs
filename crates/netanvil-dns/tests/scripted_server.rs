//! Executor behaviour against servers with controlled responses.

use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::stream::{FuturesUnordered, StreamExt};
use futures::FutureExt;
use netanvil_dns::{DnsConfig, DnsExecutor, DnsQueryType, DnsRequestSpec};
use netanvil_types::{
    ClientError, ExecutionError, ExecutionResult, Outcome, PacketCounterSource, RequestContext,
    RequestExecutor,
};

/// Clients send from 127.0.0.1. So a server at this address never gets a late reply
/// to a client that is gone, although it may have got the port of that client.
const ANY_PORT: &str = "127.0.0.2:0";

/// Answer each query with what `respond` makes of it.
fn serve_on(bind: &str, respond: impl Fn(Vec<u8>) -> Vec<u8> + Send + 'static) -> SocketAddr {
    serve_socket(UdpSocket::bind(bind).unwrap(), respond)
}

fn serve_socket(
    socket: UdpSocket,
    respond: impl Fn(Vec<u8>) -> Vec<u8> + Send + 'static,
) -> SocketAddr {
    let addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 4096];
        loop {
            let (n, peer) = socket.recv_from(&mut buf).unwrap();
            socket.send_to(&respond(buf[..n].to_vec()), peer).unwrap();
        }
    });
    addr
}

fn serve(respond: impl Fn(Vec<u8>) -> Vec<u8> + Send + 'static) -> SocketAddr {
    serve_on(ANY_PORT, respond)
}

/// Turn a query into an empty response with this RCODE.
fn answer(mut message: Vec<u8>, rcode: u8) -> Vec<u8> {
    message[2] |= 0x80;
    message[3] = 0x80 | rcode;
    message
}

fn truncated(query: Vec<u8>) -> Vec<u8> {
    let mut response = answer(query, 0);
    response[2] |= 0x02;
    response
}

fn spec(server: SocketAddr) -> DnsRequestSpec {
    DnsRequestSpec {
        server,
        query_name: "example.com".into(),
        query_type: DnsQueryType::A,
        recursion: true,
        dnssec: false,
        txid: 0,
    }
}

async fn run(config: DnsConfig, spec: &DnsRequestSpec) -> ExecutionResult {
    run_with(&DnsExecutor::with_config(config), spec).await
}

async fn run_with(executor: &DnsExecutor, spec: &DnsRequestSpec) -> ExecutionResult {
    let now = Instant::now();
    let context = RequestContext {
        request_id: 0,
        intended_time: now,
        sent_time: now,
        actual_time: now,
        dispatch_time: now,
        core_id: 0,
        is_sampled: false,
        session_id: None,
    };
    executor.execute(spec, &context).await
}

#[compio::test]
async fn response_codes() {
    for (rcode, is_error) in [(0, false), (3, false), (1, true), (2, true), (5, true)] {
        let server = serve(move |query| answer(query, rcode));
        let r = run(DnsConfig::default(), &spec(server)).await;
        assert_eq!(r.status, Some(rcode.into()));
        assert_eq!(r.error.is_some(), is_error, "{rcode}: {:?}", r.error);
        assert!(r.response_size > 0);
    }
    let server = serve(|query| answer(query, 3));
    let strict = DnsConfig {
        nxdomain_is_error: true,
        ..Default::default()
    };
    let r = run(strict, &spec(server)).await;
    assert!(r.error.unwrap().to_string().contains("NXDOMAIN"));
    assert_eq!(r.status, Some(3));
}

fn wrong_id(query: Vec<u8>) -> Vec<u8> {
    let mut response = answer(query, 0);
    response[0] ^= 0xFF;
    response
}

#[compio::test]
async fn response_to_another_query_is_not_accepted() {
    let config = DnsConfig {
        request_timeout: Duration::from_millis(500),
        ..Default::default()
    };
    let echo = serve(|query| query);
    let garbage = serve(|_| b"hello".to_vec());
    let cases = [
        (serve(wrong_id), "transaction ID"),
        (echo, "not marked as response"),
        (garbage, "shorter than"),
    ];
    let requests = cases.map(|(server, why)| {
        let config = config.clone();
        async move {
            let r = run(config, &spec(server)).await;
            assert!(
                matches!(&r.error, Some(ExecutionError::TimedOut(m)) if m.contains(why)),
                "{:?}",
                r.error
            );
            assert_eq!((r.status, r.response_size), (None, 0));
        }
    });
    futures::future::join_all(requests).await;
}

#[compio::test]
async fn stray_datagrams_do_not_fail_the_query() {
    let socket = UdpSocket::bind(ANY_PORT).unwrap();
    let addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 4096];
        let (n, peer) = socket.recv_from(&mut buf).unwrap();
        let query = buf[..n].to_vec();
        for datagram in [
            wrong_id(query.clone()),
            b"garbage".to_vec(),
            vec![],
            answer(query, 3),
        ] {
            socket.send_to(&datagram, peer).unwrap();
        }
    });
    let r = run(DnsConfig::default(), &spec(addr)).await;
    assert!(r.error.is_none(), "{:?}", r.error);
    assert_eq!(r.status, Some(3));
}

/// A UDP socket, and what `bind_tcp` makes of the TCP port with the same number.
fn same_port<T>(bind_tcp: impl Fn(SocketAddr) -> io::Result<T>) -> (UdpSocket, T) {
    // Any connection on this machine may use that port. Then try another one.
    for _ in 0..1000 {
        let udp = UdpSocket::bind(ANY_PORT).unwrap();
        match bind_tcp(udp.local_addr().unwrap()) {
            Ok(tcp) => return (udp, tcp),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {}
            Err(e) => panic!("{e}"),
        }
    }
    panic!("found no port that is free over UDP and TCP");
}

/// Answer over UDP with a truncated response, and over TCP with what `respond`
/// makes of the query, in several parts.
fn serve_tcp(respond: impl Fn(Vec<u8>) -> Vec<u8> + Send + 'static) -> SocketAddr {
    let (udp, listener) = same_port(TcpListener::bind);
    serve_socket(udp, truncated);
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut len = [0; 2];
            stream.read_exact(&mut len).unwrap();
            let mut query = vec![0; u16::from_be_bytes(len).into()];
            stream.read_exact(&mut query).unwrap();
            let response = respond(query);
            let len = (response.len() as u16).to_be_bytes();
            for part in [&len[..1], &len[1..], &response[..10], &response[10..]] {
                stream.write_all(part).unwrap();
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    });
    addr
}

#[compio::test]
async fn truncated_response_is_repeated_over_tcp() {
    let addr = serve_tcp(|query| {
        let mut response = answer(query, 0);
        response.resize(20_000, 0);
        response
    });
    let r = run(DnsConfig::default(), &spec(addr)).await;
    assert!(r.error.is_none(), "{:?}", r.error);
    assert_eq!(r.status, Some(0));
    assert!(r.response_size > 20_000);
    assert!(r.timing.tcp_connect > Duration::ZERO);

    let udp_only = DnsConfig {
        tcp_fallback: false,
        ..Default::default()
    };
    let r = run(udp_only, &spec(addr)).await;
    assert!(r.error.unwrap().to_string().contains("truncated"));
}

#[compio::test]
async fn response_over_tcp_must_answer_the_query() {
    let r = run(DnsConfig::default(), &spec(serve_tcp(wrong_id))).await;
    assert!(
        matches!(&r.error, Some(ExecutionError::Protocol(m)) if m.contains("transaction ID")),
        "{:?}",
        r.error
    );
    assert_eq!(r.status, None);
}

#[compio::test]
async fn failed_tcp_retry_is_an_error() {
    // Nobody listens on the TCP port. It has to be taken, though, or the client
    // may get it for its own end and connect to itself.
    let (udp, _tcp) = same_port(|addr| {
        let (domain, kind) = (socket2::Domain::IPV4, socket2::Type::STREAM);
        let socket = socket2::Socket::new(domain, kind, None)?;
        socket.bind(&addr.into())?;
        Ok(socket)
    });
    let server = serve_socket(udp, truncated);
    let r = run(DnsConfig::default(), &spec(server)).await;
    // The query itself reached the server.
    assert_eq!(r.outcome(0), Outcome::Broken);
    let error = r.error.unwrap();
    assert!(error.to_string().contains("over TCP"), "{error}");
}

#[compio::test]
async fn closed_port_is_reported_at_once() {
    // Connected elsewhere, the socket keeps the port reserved but does not
    // accept datagrams from us.
    let reserved = UdpSocket::bind(ANY_PORT).unwrap();
    reserved.connect("127.0.0.1:9").unwrap();
    let addr = reserved.local_addr().unwrap();
    let r = run(DnsConfig::default(), &spec(addr)).await;
    assert!(matches!(r.error, Some(ExecutionError::Protocol(_))));
    assert!(r.timing.total < Duration::from_secs(4));
}

#[compio::test]
async fn invalid_name_is_not_sent() {
    let server = serve(|query| answer(query, 0));
    let mut spec = spec(server);
    spec.query_name = format!("{}.com", "x".repeat(300));
    let r = run(DnsConfig::default(), &spec).await;
    assert!(matches!(
        r.error,
        Some(ExecutionError::Client(ClientError::InvalidRequest(_)))
    ));
    assert_eq!(r.bytes_sent, 0);
}

#[compio::test]
async fn ipv6_server() {
    if UdpSocket::bind("[::1]:0").is_err() {
        eprintln!("no IPv6 loopback; nothing to test");
        return;
    }
    let server = serve_on("[::1]:0", |query| answer(query, 0));
    let r = run(DnsConfig::default(), &spec(server)).await;
    assert!(r.error.is_none(), "{:?}", r.error);
}

/// Makes room for others in two ways: when there are too few sockets, and when
/// too many queries are in flight.
#[compio::test]
async fn unanswered_query_makes_room_for_others() {
    for (max_sockets, max_in_flight) in [(2, None), (0, Some(2))] {
        let socket = UdpSocket::bind(ANY_PORT).unwrap();
        let server = socket.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0; 512];
            for index in 0.. {
                let (n, peer) = socket.recv_from(&mut buf).unwrap();
                if index >= 2 {
                    socket.send_to(&answer(buf[..n].to_vec(), 0), peer).unwrap();
                }
            }
        });
        let executor = DnsExecutor::with_config(DnsConfig {
            request_timeout: Duration::from_secs(2),
            loss_timeout: Duration::from_millis(100),
            max_sockets,
            ..Default::default()
        });
        executor.set_in_flight_limit(max_in_flight);
        let spec = spec(server);
        let first = run_with(&executor, &spec);
        let later = async {
            compio::time::sleep(Duration::from_millis(200)).await;
            run_with(&executor, &spec).await
        };
        let last = async {
            compio::time::sleep(Duration::from_millis(400)).await;
            run_with(&executor, &spec).await
        };
        let (first, later, last) = futures::join!(first, later, last);
        assert!(last.error.is_none(), "{last:?}");
        assert!(
            matches!(
                first.error,
                Some(ExecutionError::Client(ClientError::GaveUp { .. }))
            ),
            "{first:?}"
        );
        // No more than necessary.
        assert!(
            matches!(later.error, Some(ExecutionError::Timeout)),
            "{later:?}"
        );
        let packets = executor
            .packet_counter_source()
            .unwrap()
            .take_packet_deltas();
        assert_eq!((packets.sent, packets.received), (3, 1));
        assert_eq!((packets.lost, packets.given_up), (1, 1));
    }
}

/// Answers all but the first `mute` queries, each `delay` after it arrived.
fn slow_server(delay: Duration, mute: usize) -> (SocketAddr, Arc<AtomicUsize>) {
    let socket = UdpSocket::bind(ANY_PORT).unwrap();
    let addr = socket.local_addr().unwrap();
    let received = Arc::new(AtomicUsize::new(0));
    let count = received.clone();
    let (tx, rx) = std::sync::mpsc::channel::<(Instant, Vec<u8>, SocketAddr)>();
    let replies = socket.try_clone().unwrap();
    std::thread::spawn(move || {
        for (due, response, peer) in rx {
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            replies.send_to(&response, peer).unwrap();
        }
    });
    std::thread::spawn(move || {
        let mut buf = [0; 512];
        loop {
            let (n, peer) = socket.recv_from(&mut buf).unwrap();
            if count.fetch_add(1, SeqCst) >= mute {
                let response = answer(buf[..n].to_vec(), 0);
                tx.send((Instant::now() + delay, response, peer)).unwrap();
            }
        }
    });
    (addr, received)
}

/// Answers a query as many milliseconds later as `delay` returns for its index,
/// or never. Those after the first `accepted` ones are refused.
fn delayed_server(
    accepted: usize,
    delay: impl Fn(usize) -> Option<u64> + Send + 'static,
) -> SocketAddr {
    let socket = UdpSocket::bind(ANY_PORT).unwrap();
    let addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 512];
        for index in 0.. {
            let (n, peer) = socket.recv_from(&mut buf).unwrap();
            if index + 1 == accepted {
                // Accept nothing but datagrams from there.
                socket.connect("127.0.0.1:9").unwrap();
            }
            let Some(delay) = delay(index) else { continue };
            let response = answer(buf[..n].to_vec(), 0);
            let socket = socket.try_clone().unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(delay));
                socket.send_to(&response, peer).unwrap();
            });
        }
    });
    addr
}

fn gave_up(r: &ExecutionResult) -> bool {
    matches!(
        r.error,
        Some(ExecutionError::Client(ClientError::GaveUp { .. }))
    )
}

fn pool_exhausted(r: &ExecutionResult) -> bool {
    matches!(
        r.error,
        Some(ExecutionError::Client(ClientError::PoolExhausted { .. }))
    )
}

#[compio::test]
async fn sending_resumes_after_an_outage_that_filled_the_in_flight_limit() {
    const LIMIT: usize = 8;
    let (server, received) = slow_server(Duration::ZERO, LIMIT);
    let executor = DnsExecutor::with_config(DnsConfig {
        request_timeout: Duration::from_secs(60),
        loss_timeout: Duration::from_millis(100),
        ..Default::default()
    });
    executor.set_in_flight_limit(Some(LIMIT));
    let spec = spec(server);
    let mut stuck: FuturesUnordered<_> = (0..LIMIT).map(|_| run_with(&executor, &spec)).collect();
    while received.load(SeqCst) < LIMIT {
        assert!(futures::poll!(stuck.next()).is_pending());
        compio::time::sleep(Duration::from_millis(1)).await;
    }
    // While they wait for responses.
    let wait = compio::time::sleep(Duration::from_millis(150));
    futures::select_biased! {
        r = stuck.next().fuse() => panic!("{r:?}"),
        () = pin!(wait.fuse()) => {}
    }
    executor.in_flight_limit_reached();
    assert!(gave_up(&stuck.next().await.unwrap()));
    // The server is back. The second one was sent after that, and overtakes others.
    for _ in 0..2 {
        let r = run_with(&executor, &spec).await;
        assert!(r.error.is_none(), "{r:?}");
    }
    executor.in_flight_limit_reached();
    assert!(gave_up(&stuck.next().await.unwrap()));
}

/// The worker is held up, and then told to make room before it gets to the response.
#[compio::test]
async fn a_response_in_the_socket_counts_before_its_request_gives_up() {
    let (server, received) = slow_server(Duration::from_millis(50), 0);
    let executor = DnsExecutor::with_config(DnsConfig {
        request_timeout: Duration::from_secs(60),
        loss_timeout: Duration::from_millis(100),
        ..Default::default()
    });
    executor.set_in_flight_limit(Some(1));
    let spec = spec(server);
    let mut request = pin!(run_with(&executor, &spec));
    while received.load(SeqCst) == 0 {
        assert!(futures::poll!(request.as_mut()).is_pending());
        compio::time::sleep(Duration::from_millis(1)).await;
    }
    // Now it knows that it was sent.
    assert!(futures::poll!(request.as_mut()).is_pending());
    std::thread::sleep(Duration::from_millis(200));
    executor.in_flight_limit_reached();
    let result = request.await;
    assert!(result.error.is_none(), "{result:?}");
}

#[compio::test]
async fn waiting_for_a_socket_is_not_packet_loss() {
    let (server, _) = slow_server(Duration::from_millis(600), 0);
    let executor = DnsExecutor::with_config(DnsConfig {
        request_timeout: Duration::from_secs(1),
        max_sockets: 4,
        ..Default::default()
    });
    let spec = spec(server);
    // It is known then how long replies take. Without that, all would be sent.
    for _ in 0..2 {
        assert!(run_with(&executor, &spec).await.error.is_none());
    }
    let tasks = futures::future::join_all((0..75).map(|i| {
        let (executor, spec) = (&executor, &spec);
        async move {
            compio::time::sleep(Duration::from_millis(40) * i).await;
            run_with(executor, spec).await
        }
    }));
    let results = tasks.await;
    let answered = results.iter().filter(|r| r.error.is_none()).count();
    assert!(answered >= 12, "only {answered}");
    let exhausted = |r: &&ExecutionResult| {
        matches!(
            r.error,
            Some(ExecutionError::Client(ClientError::PoolExhausted {
                limit: 4
            }))
        )
    };
    assert_eq!(results.iter().filter(exhausted).count(), 75 - answered);
    let packets = executor.packet_counter_source().unwrap();
    assert_eq!(packets.take_packet_deltas().lost, 0);
}

/// The response makes clear that an earlier query is lost, whose socket the
/// next one can have.
#[compio::test]
async fn response_shows_that_an_earlier_one_is_lost() {
    let (server, _) = slow_server(Duration::from_secs(1), 1);
    let executor = DnsExecutor::with_config(DnsConfig {
        request_timeout: Duration::from_secs(60),
        loss_timeout: Duration::from_secs(1),
        max_sockets: 2,
        ..Default::default()
    });
    let spec = spec(server);
    let after = |ms| {
        let request = run_with(&executor, &spec);
        async move {
            compio::time::sleep(Duration::from_millis(ms)).await;
            let start = Instant::now();
            (request.await, start.elapsed())
        }
    };
    // Two wait when the second response arrives, so its own socket is not
    // enough for them.
    let all = futures::future::join5(after(0), after(1050), after(1100), after(1100), after(0));
    let ((lost, _), (second, _), (a, a_took), (b, b_took), (early, _)) = all.await;
    assert!(gave_up(&lost), "{lost:?}");
    for r in [second, a, b, early] {
        assert!(r.error.is_none(), "{r:?}");
    }
    // They wait for 950 ms, and then for the response. Otherwise the last one
    // would wait for another second.
    let latest = a_took.max(b_took);
    assert!(latest < Duration::from_millis(2500), "{latest:?}");
}

/// The last query gets a socket after 600 ms, when there was one response. The
/// remaining 1400 ms are enough by all that is known then, but others need more.
#[compio::test]
async fn a_query_that_had_less_time_than_others_needed_is_not_lost() {
    let delays = [Some(1700), Some(1700), Some(600), None];
    let server = delayed_server(usize::MAX, move |index| delays[index]);
    let executor = DnsExecutor::with_config(DnsConfig {
        request_timeout: Duration::from_secs(2),
        loss_timeout: Duration::from_secs(10),
        max_sockets: 3,
        ..Default::default()
    });
    let spec = spec(server);
    let results = futures::future::join_all((0..4).map(|_| run_with(&executor, &spec))).await;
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

/// However long it had waited, there would be no response.
#[compio::test]
async fn a_query_that_is_refused_is_lost_even_if_it_had_to_wait_before() {
    let server = delayed_server(3, |_| Some(100));
    let executor = DnsExecutor::with_config(DnsConfig {
        request_timeout: Duration::from_secs(5),
        loss_timeout: Duration::from_secs(10),
        max_sockets: 1,
        ..Default::default()
    });
    let spec = spec(server);
    let results = futures::future::join_all((0..4).map(|_| run_with(&executor, &spec))).await;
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

/// Queries that queued up during an outage are not sent all at once after it.
#[compio::test]
async fn a_backlog_is_not_sent_at_once_after_an_outage() {
    const SOCKETS: usize = 20;
    // Shows that the server usually does not lose that many.
    const BEFORE: usize = 100;
    let received = Arc::new(AtomicUsize::new(0));
    let count = received.clone();
    let server = delayed_server(usize::MAX, move |index| {
        count.fetch_add(1, SeqCst);
        let is_lost = (BEFORE..BEFORE + SOCKETS).contains(&index);
        (!is_lost).then_some(0)
    });
    let executor = DnsExecutor::with_config(DnsConfig {
        request_timeout: Duration::from_secs(60),
        // Requests that test whether the server is back are sent at least a
        // sixteenth of this apart.
        loss_timeout: Duration::from_secs(1),
        max_sockets: SOCKETS,
        ..Default::default()
    });
    let spec = spec(server);
    for _ in 0..BEFORE {
        let r = run_with(&executor, &spec).await;
        assert!(r.error.is_none(), "{r:?}");
    }
    let mut lost: FuturesUnordered<_> = (0..SOCKETS).map(|_| run_with(&executor, &spec)).collect();
    while received.load(SeqCst) < BEFORE + SOCKETS {
        let step = pin!(compio::time::sleep(Duration::from_millis(1)));
        futures::future::select(lost.next(), step).await;
    }

    let backlog = futures::future::join_all((0..100).map(|_| run_with(&executor, &spec)));
    let results = {
        let lost = lost.by_ref().for_each(|_| async {});
        match futures::future::select(pin!(backlog), pin!(lost)).await {
            futures::future::Either::Left((results, _)) => results,
            // They give up together, so either can end first.
            futures::future::Either::Right(((), backlog)) => backlog.await,
        }
    };
    let answered = results.iter().filter(|r| r.error.is_none()).count();
    let not_sent = results.iter().filter(|r| pool_exhausted(r)).count();
    assert_eq!(answered + not_sent, 100);
    // Some are sent one by one to find out whether the server is back, usually one
    // or two. If this machine is slow to answer them, it can be a few more.
    assert!((1..SOCKETS).contains(&answered), "{answered} sent");
    let r = run_with(&executor, &spec).await;
    assert!(r.error.is_none(), "{r:?}");
}

/// Queries come faster than the sockets allow, and all have to queue. Then the
/// server takes much longer for one in five, or never answers it. As they have
/// little time left when they are sent, both look the same.
#[compio::test]
async fn slow_replies_to_some_requests_are_told_from_lost_ones() {
    for (delay, is_lost) in [(Some(300), false), (None, true)] {
        // How many are slow or get no reply.
        let special = Arc::new(AtomicUsize::new(0));
        let (count, start) = (special.clone(), Instant::now());
        let server = delayed_server(usize::MAX, move |index| {
            if index % 5 != 0 || start.elapsed() < Duration::from_secs(2) {
                return Some(20);
            }
            count.fetch_add(1, SeqCst);
            delay
        });
        let executor = DnsExecutor::with_config(DnsConfig {
            request_timeout: Duration::from_millis(800),
            loss_timeout: Duration::from_secs(10),
            max_sockets: 16,
            ..Default::default()
        });
        let spec = spec(server);
        let requests = futures::future::join_all((0..15_000).map(|i| {
            let (executor, spec) = (&executor, &spec);
            async move {
                compio::time::sleep(Duration::from_micros(667) * i).await;
                run_with(executor, spec).await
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

/// Over TCP, without the length in front of it.
#[compio::test]
async fn bodies_are_the_responses_that_count() {
    let keep = || DnsConfig {
        keep_response_bodies: true,
        ..Default::default()
    };
    let is_answer = |r: &ExecutionResult, rcode: u8| {
        let body = r.response_body.as_ref().unwrap();
        body.len() == 29 && body[2..4] == [0x81, 0x80 | rcode] && body[12..].starts_with(b"\x07exa")
    };
    // A failure as well: the server said what is wrong.
    for rcode in [0, 2] {
        let r = run(keep(), &spec(serve(move |query| answer(query, rcode)))).await;
        assert!(is_answer(&r, rcode), "{r:?}");
        assert_eq!(r.error.is_some(), rcode == 2);
        let r = run(keep(), &spec(serve_tcp(move |query| answer(query, rcode)))).await;
        assert!(is_answer(&r, rcode), "{r:?}");
    }
    let r = run(DnsConfig::default(), &spec(serve(|query| answer(query, 0)))).await;
    assert!(r.error.is_none() && r.response_body.is_none());

    let r = run(keep(), &spec(serve_tcp(wrong_id))).await;
    assert!(r.error.is_some() && r.response_body.is_none(), "{r:?}");
    let without_tcp = DnsConfig {
        tcp_fallback: false,
        ..keep()
    };
    let r = run(without_tcp, &spec(serve(truncated))).await;
    assert!(r.error.is_some() && r.response_body.is_none(), "{r:?}");
}

/// All that are due during a stall of the server wait for a socket. Those that wait
/// longest have the highest latency, so they may not be missing.
#[compio::test]
async fn a_longer_stall_does_not_look_better() {
    const REQUESTS: u32 = 1200;
    for stall in [500, 1200, 1500].map(Duration::from_millis) {
        let stops = Instant::now() + Duration::from_secs(1);
        let server = delayed_server(usize::MAX, move |_| {
            let now = Instant::now();
            if (stops..stops + stall).contains(&now) {
                std::thread::sleep(stops + stall - now);
            }
            Some(5)
        });
        let executor = DnsExecutor::with_config(DnsConfig {
            request_timeout: Duration::from_secs(2),
            max_sockets: 10,
            ..Default::default()
        });
        let spec = spec(server);
        let results = futures::future::join_all((0..REQUESTS).map(|i| {
            let (executor, spec) = (&executor, &spec);
            async move {
                compio::time::sleep(Duration::from_secs(4) / REQUESTS * i).await;
                run_with(executor, spec).await
            }
        }))
        .await;
        let answered = results.iter().filter(|r| r.error.is_none());
        let mut latencies: Vec<_> = answered.map(|r| r.timing.total).collect();
        latencies.sort_unstable();
        // A few are given up to find out whether the server is back.
        let missing = results.len() - latencies.len();
        assert!(missing <= 20, "{stall:?}: {missing}");
        let p99 = latencies[latencies.len() * 99 / 100];
        assert!(p99 >= stall * 8 / 10, "{stall:?}: {p99:?}");
    }
}

/// The worker is held up until all time is over: while the truncated response arrives,
/// or while the connection opens.
#[compio::test]
async fn a_query_is_not_repeated_over_tcp_after_its_timeout() {
    let timeout = Duration::from_millis(300);
    for held_up_while_connecting in [false, true] {
        let (udp, listener) = same_port(TcpListener::bind);
        let server = serve_socket(udp, move |query| {
            std::thread::sleep(Duration::from_millis(50));
            truncated(query)
        });
        listener.set_nonblocking(true).unwrap();
        let connection = RefCell::new(None);
        let config = DnsConfig {
            request_timeout: timeout,
            ..Default::default()
        };
        let hold_up = async {
            if held_up_while_connecting {
                while connection.borrow().is_none() {
                    netanvil_net::take_turn().await;
                    *connection.borrow_mut() = listener.accept().ok();
                }
            } else {
                netanvil_net::take_turn().await;
            }
            std::thread::sleep(timeout + Duration::from_millis(100));
        };
        let spec = spec(server);
        let ((), r) = futures::join!(hold_up, run(config, &spec));
        assert!(matches!(r.error, Some(ExecutionError::Timeout)), "{r:?}");
        compio::time::sleep(Duration::from_millis(50)).await;
        match connection.take() {
            Some((mut stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                let mut received = vec![];
                stream.read_to_end(&mut received).unwrap();
                assert_eq!(received, b"", "sent over TCP");
            }
            None => assert!(listener.accept().is_err(), "connected"),
        }
    }
}
