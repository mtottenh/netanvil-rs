//! The limit on sockets includes the TCP connections of repeated queries. This
//! limits the open files of the process, so it is the only test in this file.

use std::net::{TcpListener, UdpSocket};
use std::time::{Duration, Instant};

use futures::future::join_all;
use netanvil_dns::{DnsConfig, DnsExecutor, DnsRequestSpec};
use netanvil_types::{ClientError, ExecutionError, RequestContext, RequestExecutor};

const LIMIT: usize = 32;

/// How many are open now.
fn open_files() -> usize {
    // One of them is the directory itself.
    std::fs::read_dir("/proc/self/fd").unwrap().count() - 1
}

fn limit_open_files(limit: usize) {
    let mut limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls only access `limits`.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits), 0);
        limits.rlim_cur = limit as _;
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limits), 0);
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

#[compio::test]
async fn socket_limit_holds_while_queries_over_tcp_time_out() {
    // Accepted by the kernel, but never answered.
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = tcp.local_addr().unwrap();
    // Asks to repeat every query over TCP.
    let udp = UdpSocket::bind(server).unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 512];
        loop {
            let (n, peer) = udp.recv_from(&mut buf).unwrap();
            buf[2] |= 0x82;
            udp.send_to(&buf[..n], peer).unwrap();
        }
    });
    let executor = DnsExecutor::with_config(DnsConfig {
        request_timeout: Duration::from_millis(200),
        loss_timeout: Duration::from_secs(10),
        max_sockets: LIMIT,
        ..Default::default()
    });
    let spec = DnsRequestSpec {
        server,
        query_name: "example.com".into(),
        query_type: Default::default(),
        recursion: true,
        dnssec: false,
        txid: 0,
    };
    // Each wave waits for the sockets of the one before.
    let waves = join_all((0..5 * LIMIT).map(|i| {
        let (executor, spec) = (&executor, &spec);
        async move {
            compio::time::sleep(Duration::from_millis(100) * (i / LIMIT) as u32).await;
            executor.execute(spec, &context()).await
        }
    }));
    // Any more would fail, even if they existed for a moment only.
    limit_open_files(open_files() + LIMIT);
    for r in waves.await {
        assert!(
            matches!(
                r.error,
                Some(
                    ExecutionError::Timeout
                        | ExecutionError::Client(ClientError::PoolExhausted { .. })
                )
            ),
            "{r:?}"
        );
    }
}
