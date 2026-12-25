//! A test run must leave nothing behind in the process. This file has a single
//! test, because it looks at the file descriptors of the whole process.
#![cfg(target_os = "linux")]

mod common;

use std::cell::RefCell;
use std::future::Future;
use std::io::Read;
use std::net::{SocketAddr, TcpListener};
use std::pin::pin;
use std::task::Poll;
use std::time::{Duration, Instant};

use common::run_test;
use compio::io::AsyncRead;
use compio::net::TcpStream;
use netanvil_types::{
    ExecutionResult, HttpRequestSpec, NoopPacketSource, RateConfig, RequestContext,
    RequestExecutor, TestConfig, TimingBreakdown,
};

/// Opens a connection per request. Keeps it in a pool, or waits on it for a
/// response that never comes.
struct Connector {
    addr: SocketAddr,
    waits: fn(u64) -> bool,
    pool: RefCell<Vec<TcpStream>>,
    /// Ends the background reader when the executor is dropped.
    _reader: flume::Sender<()>,
}

impl Connector {
    fn new(addr: SocketAddr, waits: fn(u64) -> bool) -> Self {
        let (tx, rx) = flume::bounded::<()>(0);
        compio::runtime::spawn(async move {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let mut read = pin!(stream.read(vec![0; 64]));
            let mut closed = pin!(rx.recv_async());
            std::future::poll_fn(|cx| {
                if closed.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(());
                }
                read.as_mut().poll(cx).map(|_| ())
            })
            .await
        })
        .detach();
        Self {
            addr,
            waits,
            pool: RefCell::default(),
            _reader: tx,
        }
    }
}

impl RequestExecutor for Connector {
    type Spec = HttpRequestSpec;
    type PacketSource = NoopPacketSource;

    async fn execute(&self, _spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        if (self.waits)(context.request_id) {
            let _ = stream.read(vec![0; 64]).await;
        }
        self.pool.borrow_mut().push(stream);
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: TimingBreakdown::default(),
            status: None,
            bytes_sent: 0,
            bytes_received: 0,
            response_size: 0,
            error: None,
            response_headers: None,
            response_body: None,
        }
    }
}

/// Keeps connections open until the client closes them.
fn silent_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            std::thread::spawn(move || while stream.read(&mut [0; 64]).is_ok_and(|n| n > 0) {});
        }
    });
    addr
}

/// What the open file descriptors refer to, such as `socket:[1234]`.
fn open_fds() -> Vec<String> {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| std::fs::read_link(entry.unwrap().path()).ok())
        .map(|target| target.display().to_string())
        .collect()
}

#[test]
fn runs_leave_no_file_descriptors_open() {
    let addr = silent_server();
    let before = open_fds().len();
    let none: fn(u64) -> bool = |_| false;
    let all: fn(u64) -> bool = |_| true;
    let half: fn(u64) -> bool = |id| id % 2 == 1;
    for (name, waits) in [("idle", none), ("waiting", all), ("both", half)] {
        for _ in 0..3 {
            let config = TestConfig {
                duration: Duration::from_millis(200),
                control_interval: Duration::from_secs(1),
                rate: RateConfig::Static { rps: 100.0 },
                num_cores: 2,
                drain_timeout: Some(Duration::from_millis(200)),
                ..Default::default()
            };
            let result = run_test(config, move |_| Connector::new(addr, waits)).unwrap();
            assert_eq!(result.total_requests + result.abandoned_requests, 20);
        }
        // The server closes its ends when it sees the client's close.
        let deadline = Instant::now() + Duration::from_secs(5);
        while open_fds().len() > before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let after = open_fds();
        assert!(after.len() <= before, "{name} connections left {after:?}");
    }
}
