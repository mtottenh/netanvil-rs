//! The limit on connections holds while many requests time out together. This limits
//! the open files of the process, so it is the only test in this file.

use std::net::{SocketAddr, TcpListener};
use std::time::{Duration, Instant};

use futures::future::join_all;
use netanvil_tcp::{SimpleTcpGenerator, TcpConfig, TcpExecutor, TcpFraming};
use netanvil_types::{
    ClientError, ExecutionError, RequestContext, RequestExecutor, RequestGenerator,
};
use socket2::{Domain, Socket, Type};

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

/// A server that lets connection attempts wait: its queue is full. Works until
/// the returned sockets are dropped.
fn unreachable_server() -> (SocketAddr, Vec<Socket>) {
    let socket = || Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    let listener = socket();
    let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
    listener.bind(&any.into()).unwrap();
    listener.listen(1).unwrap();
    let addr = listener.local_addr().unwrap();
    let mut sockets = vec![listener];
    let is_full = |queued: &[Socket]| {
        let connected = |s: &Socket| s.peer_addr().is_ok();
        queued.iter().skip(1).any(|s| !connected(s))
    };
    while !is_full(&sockets) {
        let client = socket();
        client.set_nonblocking(true).unwrap();
        let _in_progress = client.connect(&addr);
        std::thread::sleep(Duration::from_millis(5));
        sockets.push(client);
    }
    (addr.as_socket().unwrap(), sockets)
}

#[compio::test]
async fn connection_limit_holds_while_requests_time_out() {
    // Accepted by the kernel, but never answered.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let (unreachable, _sockets) = unreachable_server();
    for target in [silent.local_addr().unwrap(), unreachable] {
        time_out_in_waves(target).await;
        // Until all of its sockets are closed.
        compio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn time_out_in_waves(target: SocketAddr) {
    let executor = TcpExecutor::with_config(TcpConfig {
        request_timeout: Duration::from_millis(200),
        max_connections: LIMIT,
        ..Default::default()
    });
    let mut generator =
        SimpleTcpGenerator::new(vec![target], b"ping".to_vec(), TcpFraming::Raw, true);
    let spec = generator.generate(&context()).unwrap();
    // Each wave waits for the connections of the one before.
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
