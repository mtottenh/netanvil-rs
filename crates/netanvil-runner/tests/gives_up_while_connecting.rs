//! A request that is given up while its connection is being opened leaves no
//! socket behind, at whichever step that happens. This file has a single test,
//! because it looks at the sockets of the whole process.
#![cfg(target_os = "linux")]

use std::future::Future;
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::task::Poll;
use std::time::{Duration, Instant};

use compio::runtime::Runtime;
use netanvil_dns::DnsExecutor;
use netanvil_http::HttpExecutor;
use netanvil_redis::RedisExecutor;
use netanvil_tcp::{ConnectOptions, TcpConfig, TcpExecutor};
use netanvil_types::{
    DnsQueryType, DnsRequestSpec, HttpRequestSpec, RedisRequestSpec, RequestContext,
    RequestExecutor, TcpFraming, TcpRequestSpec, TcpTestMode, UdpMatching, UdpRequestSpec,
};
use netanvil_udp::{UdpConfig, UdpExecutor};

/// More than any of the requests needs to have its connection open.
const STEPS: usize = 12;
const ROUNDS: usize = 20;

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

fn open_sockets() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
        .filter(|target| target.to_string_lossy().starts_with("socket:"))
        .count()
}

/// Let the request run for that many steps, and drop it when the kernel has
/// done what it asked for last, but before it could learn of that.
async fn give_up_after(steps: usize, request: impl Future) {
    let mut request = std::pin::pin!(request);
    for _ in 0..steps {
        let poll = std::future::poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)));
        if poll.await.is_ready() {
            return;
        }
        // The tasks it has started take a step as well.
        compio::runtime::spawn(async {}).await.unwrap();
        Runtime::with_current(|r| r.poll_with(Some(Duration::from_millis(1))));
    }
}

/// `new` makes an executor, so that no request finds a connection it can use.
async fn check<E: RequestExecutor>(what: &str, new: impl Fn() -> E, spec: E::Spec) {
    let before = open_sockets();
    for _ in 0..ROUNDS {
        for steps in 1..=STEPS {
            let executor = new();
            give_up_after(steps, executor.execute(&spec, &context())).await;
        }
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while open_sockets() > before {
        assert!(
            Instant::now() < deadline,
            "{what}: {} sockets left",
            open_sockets() - before
        );
        compio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Answers DNS queries with a request to ask again over TCP.
fn truncating_dns_server() -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 2048];
        while let Ok((n, peer)) = socket.recv_from(&mut buf) {
            // The flags for a response and for a truncated one.
            buf[2] |= 0x82;
            let _ = socket.send_to(&buf[..n], peer);
        }
    });
    addr
}

#[compio::test]
async fn requests_given_up_while_connecting_leave_no_sockets() {
    // The kernel accepts connections, but nobody answers.
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp = tcp.local_addr().map(|addr| (tcp, addr)).unwrap();
    let target = tcp.1;
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp_target = udp.local_addr().unwrap();
    let dns = truncating_dns_server();

    let http = HttpRequestSpec {
        method: http::Method::GET,
        url: format!("http://{target}/"),
        headers: Vec::new(),
        body: None,
        shared_headers: None,
    };
    check("HTTP", HttpExecutor::new, http).await;

    for (expect_response, source_addr) in [
        (true, None),
        (false, None),
        (true, Some("127.0.0.2".parse().unwrap())),
    ] {
        let config = TcpConfig {
            connect: ConnectOptions {
                source_addr,
                ..Default::default()
            },
            ..Default::default()
        };
        let spec = TcpRequestSpec {
            target,
            payload: b"ping".to_vec(),
            framing: TcpFraming::Raw,
            expect_response,
            response_max_bytes: 1024,
            mode: TcpTestMode::Echo,
            request_size: 0,
            response_size: 0,
            latency_us: None,
            error_rate: None,
        };
        let new = || TcpExecutor::with_config(config.clone());
        check("TCP", new, spec).await;
    }

    let redis = RedisRequestSpec {
        target,
        command: "PING".into(),
        args: Vec::new(),
    };
    check(
        "Redis",
        || RedisExecutor::new(Duration::from_secs(30)),
        redis,
    )
    .await;

    for (matching, expect_response) in [
        (UdpMatching::Raw, true),
        (UdpMatching::Raw, false),
        (UdpMatching::Sequenced, true),
    ] {
        let config = UdpConfig {
            matching,
            ..Default::default()
        };
        let spec = UdpRequestSpec {
            target: udp_target,
            payload: b"ping".to_vec(),
            expect_response,
            response_max_bytes: 1024,
        };
        let new = || UdpExecutor::with_config(config.clone());
        check("UDP", new, spec).await;
    }

    let query = DnsRequestSpec {
        server: dns,
        query_name: "example.com".into(),
        query_type: DnsQueryType::A,
        recursion: true,
        dnssec: false,
        txid: 1,
    };
    check("DNS", DnsExecutor::new, query).await;
}
