//! Executor behaviour against servers with controlled responses.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::time::{Duration, Instant};

use netanvil_dns::{DnsConfig, DnsExecutor, DnsQueryType, DnsRequestSpec};
use netanvil_types::{
    ClientError, ExecutionError, ExecutionResult, Outcome, PacketCounterSource, RequestContext,
    RequestExecutor,
};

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
    serve_on("127.0.0.1:0", respond)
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
        request_timeout: Duration::from_millis(50),
        ..Default::default()
    };
    let echo = serve(|query| query);
    let garbage = serve(|_| b"hello".to_vec());
    for (server, why) in [
        (serve(wrong_id), "transaction ID"),
        (echo, "not marked as response"),
        (garbage, "shorter than"),
    ] {
        let r = run(config.clone(), &spec(server)).await;
        assert!(
            matches!(&r.error, Some(ExecutionError::TimedOut(m)) if m.contains(why)),
            "{:?}",
            r.error
        );
        assert_eq!((r.status, r.response_size), (None, 0));
    }
}

#[compio::test]
async fn stray_datagrams_do_not_fail_the_query() {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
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

/// Answer over UDP with a truncated response, and over TCP with what `respond`
/// makes of the query, in several parts.
fn serve_tcp(respond: impl Fn(Vec<u8>) -> Vec<u8> + Send + 'static) -> SocketAddr {
    // Both protocols on the same port; retry if another process has it.
    let (listener, udp) = loop {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        if let Ok(udp) = UdpSocket::bind(listener.local_addr().unwrap()) {
            break (listener, udp);
        }
    };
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
    let server = serve(truncated);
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
    let reserved = UdpSocket::bind("127.0.0.1:0").unwrap();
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
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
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
