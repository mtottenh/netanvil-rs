//! The limit on connections holds while many requests time out together. This limits
//! the open files of the process, so it is the only test in this file.

use std::net::TcpListener;
use std::time::{Duration, Instant};

use futures::future::join_all;
use netanvil_tcp::{SimpleTcpGenerator, TcpConfig, TcpExecutor, TcpFraming};
use netanvil_types::{
    ClientError, ExecutionError, RequestContext, RequestExecutor, RequestGenerator,
};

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
async fn connection_limit_holds_while_requests_time_out() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let executor = TcpExecutor::with_config(TcpConfig {
        request_timeout: Duration::from_millis(200),
        max_connections: LIMIT,
        ..Default::default()
    });
    // Accepted by the kernel, but never answered.
    let target = server.local_addr().unwrap();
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
