//! A request that is cancelled right after it started must not leave a socket
//! behind. This file has a single test, because it looks at the file
//! descriptors of the whole process.
#![cfg(target_os = "linux")]

use std::future::Future;
use std::net::{TcpListener, UdpSocket};
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use netanvil_dns::{DnsExecutor, SimpleDnsGenerator};
use netanvil_redis::{RedisExecutor, RedisRequestSpec};
use netanvil_tcp::{SimpleTcpGenerator, TcpExecutor, TcpFraming};
use netanvil_types::{
    ProtocolSpec, RequestContext, RequestExecutor, RequestGenerator, UdpMatching,
};
use netanvil_udp::{UdpConfig, UdpExecutor, UdpRequestSpec};

fn open_files() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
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

async fn leaves_nothing_open<S: ProtocolSpec>(
    name: &str,
    executor: impl RequestExecutor<Spec = S>,
    spec: S,
) {
    let before = open_files();
    let context = context();
    for polls in [1, 2, 3] {
        for _ in 0..50 {
            let mut request = pin!(executor.execute(&spec, &context));
            for _ in 0..polls {
                let poll = request
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()));
                assert!(matches!(poll, Poll::Pending));
                if polls > 1 {
                    compio::time::sleep(Duration::from_micros(100)).await;
                }
            }
        }
    }
    drop(executor);
    let deadline = Instant::now() + Duration::from_secs(5);
    while open_files() > before {
        assert!(
            Instant::now() < deadline,
            "{name}: {} sockets are left",
            open_files() - before
        );
        compio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[compio::test]
async fn cancelled_requests_leave_no_sockets_behind() {
    // Nobody answers.
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp = tcp.local_addr().map(|addr| (tcp, addr)).unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp = udp.local_addr().map(|addr| (udp, addr)).unwrap();
    // So that the runtime has opened what it needs.
    compio::time::sleep(Duration::from_millis(1)).await;

    let mut generator =
        SimpleTcpGenerator::new(vec![tcp.1], b"ping".to_vec(), TcpFraming::Raw, true);
    let spec = generator.generate(&context()).unwrap();
    leaves_nothing_open("tcp", TcpExecutor::new(), spec).await;

    let spec = RedisRequestSpec {
        target: tcp.1,
        command: "PING".into(),
        args: vec![],
    };
    let executor = RedisExecutor::new(Duration::from_secs(5));
    leaves_nothing_open("redis", executor, spec).await;

    for matching in [UdpMatching::Raw, UdpMatching::Sequenced] {
        let executor = UdpExecutor::with_config(UdpConfig {
            matching,
            ..Default::default()
        });
        let spec = UdpRequestSpec {
            target: udp.1,
            payload: b"ping".to_vec(),
            expect_response: true,
            response_max_bytes: 100,
        };
        leaves_nothing_open("udp", executor, spec).await;
    }

    let mut generator = SimpleDnsGenerator::new(
        vec![udp.1],
        vec!["example.com".into()],
        Default::default(),
        true,
    );
    let spec = generator.generate(&context()).unwrap();
    leaves_nothing_open("dns", DnsExecutor::new(), spec).await;
}
