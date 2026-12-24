//! TCP test server using compio's io_uring-backed runtime.
//!
//! Spawns a background thread running a compio runtime that accepts TCP
//! connections. Each connection is inspected for a protocol header (8 bytes);
//! if a valid header is found, the connection is dispatched to the
//! corresponding mode handler (RR, SINK, SOURCE, BIDIR). Otherwise the
//! server falls back to plain echo mode for backward compatibility.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use compio::buf::{BufResult, IntoInner, IoBuf, IoBufMut, IoVectoredBufMut};
use compio::io::{AsyncRead, AsyncWrite};
use compio::net::SocketOpts;
use compio::runtime::JoinHandle;
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};
use slab::Slab;

use crate::bufpool::BufPool;
use crate::metrics::WorkerMetrics;
use crate::protocol;
use crate::{finish_unless, ServerConfig, SHUTDOWN_GRACE};

// ---------------------------------------------------------------------------
// ObservedStream: transparent TCP_INFO sampling on reads
// ---------------------------------------------------------------------------

/// TCP stream wrapper that probabilistically piggybacks `getsockopt(TCP_INFO)`
/// on reads via io_uring linked SQEs.
///
/// Mirrors the client-side `ObservedTcpStream` pattern: on sampled reads,
/// submits a linked `Recv → GetSockOpt(TCP_INFO)` pair instead of a plain
/// `Recv`. The getsockopt rides on the recv that was already happening —
/// zero extra operations. On non-sampled reads (the common case), delegates
/// directly with zero overhead.
///
/// Implements `AsyncRead` + `AsyncWrite` so handlers use it as a drop-in
/// replacement for `&TcpStream` without knowing whether sampling is active.
struct ObservedStream<'a> {
    inner: &'a compio::net::TcpStream,
    metrics: &'a WorkerMetrics,
    sample_rate: f64,
    rng: SmallRng,
}

impl<'a> ObservedStream<'a> {
    fn new(
        inner: &'a compio::net::TcpStream,
        metrics: &'a WorkerMetrics,
        sample_rate: f64,
    ) -> Self {
        use std::os::unix::io::AsRawFd;
        let seed = inner.as_raw_fd() as u64 ^ 0xDEAD_BEEF_CAFE_BABE;
        Self {
            inner,
            metrics,
            sample_rate,
            rng: SmallRng::seed_from_u64(seed),
        }
    }

    fn should_sample(&mut self) -> bool {
        self.sample_rate > 0.0 && self.rng.gen::<f64>() < self.sample_rate
    }
}

impl AsyncRead for ObservedStream<'_> {
    async fn read<B: IoBufMut>(&mut self, buf: B) -> BufResult<usize, B> {
        if !self.should_sample() {
            return self.inner.read(buf).await;
        }

        // Linked 2-SQE chain: Recv → GetSockOpt(TCP_INFO).
        // The recv is the operation that was going to happen anyway;
        // the getsockopt rides along in the same kernel round-trip.
        // SAFETY: IPPROTO_TCP + TCP_INFO is a valid getsockopt combination.
        let result = unsafe {
            self.inner
                .recv_observe::<B, libc::tcp_info>(buf, 0, libc::IPPROTO_TCP, libc::TCP_INFO)
                .await
        };
        match result {
            Ok((recv_result, tcp_info)) => {
                self.metrics.record_tcp_info(&tcp_info);
                recv_result
            }
            Err(_e) => {
                // recv_observe consumes the buffer on Err — we cannot return
                // a valid BufResult.  This path should be unreachable because
                // the accept loop checks kernel support before enabling
                // sampling.  If we somehow get here, crash with diagnostics.
                panic!(
                    "recv_observe failed unexpectedly: {_e}. \
                     This should not happen — kernel support is verified at startup. \
                     Kernel >= 6.7 with io_uring URING_CMD is required."
                );
            }
        }
    }

    async fn read_vectored<V: IoVectoredBufMut>(&mut self, buf: V) -> BufResult<usize, V> {
        self.inner.read_vectored(buf).await
    }
}

impl AsyncWrite for ObservedStream<'_> {
    async fn write<B: IoBuf>(&mut self, buf: B) -> BufResult<usize, B> {
        self.inner.write(buf).await
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush().await
    }

    async fn shutdown(&mut self) -> std::io::Result<()> {
        self.inner.shutdown().await
    }
}

/// Check whether the running kernel supports io_uring `IORING_OP_URING_CMD`
/// for `getsockopt` (added in Linux 6.7).  Returns `false` on older kernels
/// or if the version cannot be parsed.
fn kernel_supports_uring_getsockopt() -> bool {
    unsafe {
        let mut info: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut info) != 0 {
            return false;
        }
        let release = std::ffi::CStr::from_ptr(info.release.as_ptr());
        let release_str = release.to_str().unwrap_or("");
        // Parse "6.8.0-107-generic" → (6, 8)
        let mut parts = release_str.split('.');
        let major: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let minor: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        (major, minor) >= (6, 7)
    }
}

// ---------------------------------------------------------------------------
// Server handles and accept loop
// ---------------------------------------------------------------------------

/// Handle to a running TCP echo server.
///
/// Dropping the handle sends a shutdown signal and joins the server thread.
pub struct TcpEchoHandle {
    /// The address the server is listening on.
    pub addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for TcpEchoHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Start a TCP echo server on a random port (127.0.0.1:0).
///
/// Returns a handle that stops the server when dropped.
pub fn start_tcp_echo() -> TcpEchoHandle {
    start_tcp_echo_on("127.0.0.1:0")
}

/// Start a TCP echo server on the given address.
///
/// Use `"127.0.0.1:0"` for a random port or `"127.0.0.1:9000"` for a fixed one.
/// Returns a handle that stops the server when dropped.
pub fn start_tcp_echo_on(addr: &str) -> TcpEchoHandle {
    start_tcp_echo_with_config(ServerConfig {
        addr: addr.to_string(),
        ..Default::default()
    })
}

/// Start a TCP echo server with full configuration.
pub fn start_tcp_echo_with_config(config: ServerConfig) -> TcpEchoHandle {
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_clone = shutdown.clone();
    let (addr_tx, addr_rx) = std::sync::mpsc::channel::<SocketAddr>();

    let thread = std::thread::Builder::new()
        .name("tcp-echo-server".into())
        .spawn(move || {
            let rt = compio::runtime::RuntimeBuilder::new().build().unwrap();
            rt.block_on(async {
                let listener_opts = SocketOpts::new()
                    .reuse_address(true)
                    .recv_buffer_size(config.recv_buf_size)
                    .send_buffer_size(config.send_buf_size);

                let listener =
                    compio::net::TcpListener::bind_with_options(&config.addr, &listener_opts)
                        .await
                        .unwrap();
                let local_addr = listener.local_addr().unwrap();
                addr_tx.send(local_addr).unwrap();

                tracing::info!("TCP echo server listening on {}", local_addr);

                let pool = Rc::new(make_pool(&config, 65536, 256));
                let metrics = Arc::new(WorkerMetrics::new());
                tcp_accept_loop(listener, &shutdown_clone, &config, pool, metrics).await;
                // The connections are closed by now. This is for the listener:
                // the accept that was cancelled holds its socket until the
                // runtime has polled again.
                compio::time::sleep(SHUTDOWN_GRACE).await;
            });
        })
        .expect("failed to spawn TCP echo server thread");

    let addr = addr_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("TCP echo server failed to start within 5s");

    TcpEchoHandle {
        addr,
        shutdown,
        thread: Some(thread),
    }
}

/// Create a BufPool from config, using pattern fill or PRNG.
pub(crate) fn make_pool(config: &ServerConfig, buf_size: usize, high_water: usize) -> BufPool {
    if let Some(ref pattern) = config.fill_pattern {
        BufPool::with_pattern(buf_size, high_water, pattern)
    } else {
        BufPool::new(buf_size, high_water)
    }
}

/// Connections that may wait to be accepted. The kernel caps it at
/// `net.core.somaxconn`.
const ACCEPT_BACKLOG: libc::c_int = 4096;

/// Let more connections wait than the 128 that compio asks for.
///
/// At thousands of connections per second, that many arrive during a short
/// scheduling hiccup. The kernel drops the rest, and their clients only try
/// again after a second.
fn extend_backlog(listener: &compio::net::TcpListener) {
    use std::os::fd::AsRawFd;
    // SAFETY: the descriptor is open for as long as the listener is borrowed.
    // Listening again on a listening socket only changes its backlog.
    if unsafe { libc::listen(listener.as_raw_fd(), ACCEPT_BACKLOG) } != 0 {
        let e = std::io::Error::last_os_error();
        tracing::warn!("cannot extend the accept backlog: {e}");
    }
}

/// The tasks that serve the open connections, one entry each.
///
/// They are told to stop through their handles and not by a flag they look at:
/// that would take a timer per connection, all the time.
#[derive(Default)]
struct Connections(RefCell<Slab<Option<JoinHandle<()>>>>);

/// Held by the task of a connection for as long as it exists.
struct Connection {
    key: usize,
    connections: Rc<Connections>,
    metrics: Arc<WorkerMetrics>,
}

impl Connections {
    fn len(&self) -> usize {
        self.0.borrow().len()
    }

    fn spawn(
        self: &Rc<Self>,
        metrics: Arc<WorkerMetrics>,
        serve: impl Future<Output = ()> + 'static,
    ) {
        metrics.inc_connections_accepted();
        let mut tasks = self.0.borrow_mut();
        let entry = tasks.vacant_entry();
        let connection = Connection {
            key: entry.key(),
            connections: self.clone(),
            metrics,
        };
        entry.insert(Some(compio::runtime::spawn(async move {
            let _connection = connection;
            serve.await;
        })));
    }

    /// Cancel all tasks, and wait until the runtime has dropped them.
    async fn close(&self) {
        // Dropping a handle cancels its task.
        let handles: Vec<_> = {
            let mut tasks = self.0.borrow_mut();
            tasks.iter_mut().map(|(_, task)| task.take()).collect()
        };
        drop(handles);
        while self.len() > 0 {
            compio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.metrics.inc_connections_closed();
        // Absent if the task was cancelled.
        if let Some(task) = self.connections.0.borrow_mut().remove(self.key) {
            task.detach();
        }
    }
}

/// Core TCP accept loop. Takes a pre-bound listener and runs until shutdown,
/// then closes all connections.
///
/// Used by both `start_tcp_echo_with_config` (single-worker) and
/// `TestServer` (multi-worker with SO_REUSEPORT).
pub(crate) async fn tcp_accept_loop(
    listener: compio::net::TcpListener,
    shutdown: &AtomicBool,
    config: &ServerConfig,
    pool: Rc<BufPool>,
    metrics: Arc<WorkerMetrics>,
) {
    let stream_opts = SocketOpts::new()
        .nodelay(true)
        .recv_buffer_size(config.recv_buf_size)
        .send_buffer_size(config.send_buf_size);

    extend_backlog(&listener);

    let connections = Rc::new(Connections::default());
    let max_connections = config.max_connections;
    let limit_logged = Cell::new(false);

    // Verify kernel support before enabling TCP_INFO sampling.
    let sample_rate = if config.tcp_health_sample_rate > 0.0 {
        if kernel_supports_uring_getsockopt() {
            config.tcp_health_sample_rate
        } else {
            tracing::warn!(
                "TCP health sampling requested (rate={:.2}) but kernel does not support \
                 io_uring URING_CMD getsockopt (requires >= 6.7). Sampling disabled.",
                config.tcp_health_sample_rate,
            );
            0.0
        }
    } else {
        0.0
    };

    loop {
        if shutdown.load(Ordering::Relaxed) {
            tracing::info!("TCP accept loop shutting down");
            break;
        }

        let accept_result = finish_unless(listener.accept_with_options(&stream_opts), || {
            shutdown.load(Ordering::Relaxed)
        })
        .await;

        match accept_result {
            Some(Ok((stream, _peer))) => {
                if max_connections > 0 && connections.len() >= max_connections {
                    if !limit_logged.get() {
                        tracing::warn!(
                            "TCP connection limit reached ({}), dropping new connections",
                            max_connections
                        );
                        limit_logged.set(true);
                    }
                    drop(stream);
                    continue;
                }

                let pool = Rc::clone(&pool);
                let task_metrics = metrics.clone();
                connections.spawn(metrics.clone(), async move {
                    handle_tcp_connection(stream, &pool, &task_metrics, sample_rate).await;
                });
            }
            Some(Err(e)) => {
                tracing::warn!("TCP accept error: {}", e);
                metrics.inc_errors();
            }
            None => continue,
        }
    }
    drop(listener);
    connections.close().await;
}

// ---------------------------------------------------------------------------
// Connection handling
// ---------------------------------------------------------------------------

async fn handle_tcp_connection(
    stream: compio::net::TcpStream,
    pool: &BufPool,
    metrics: &WorkerMetrics,
    sample_rate: f64,
) {
    let mut observed = ObservedStream::new(&stream, metrics, sample_rate);
    handle_tcp_protocol(&mut observed, pool, metrics).await;
}

/// Read exactly `needed` bytes from the stream, starting from whatever is
/// already in `header_bytes`. Returns `None` on I/O error.
async fn read_header_bytes(
    stream: &mut ObservedStream<'_>,
    header_bytes: &mut Vec<u8>,
    needed: usize,
) -> bool {
    use compio::io::AsyncReadExt;
    while header_bytes.len() < needed {
        let remaining = needed - header_bytes.len();
        let tmp = vec![0u8; remaining];
        let result = stream.read_exact(tmp).await;
        match result.0 {
            Ok(_) => {
                header_bytes.extend_from_slice(&result.1);
            }
            Err(_) => return false,
        }
    }
    true
}

/// Protocol detection and dispatch (v2 only).
///
/// If the first byte is the v2 sentinel (>= 0xF0), reads the full header and
/// dispatches to the appropriate mode handler. Otherwise falls back to echo.
async fn handle_tcp_protocol(
    stream: &mut ObservedStream<'_>,
    pool: &BufPool,
    metrics: &WorkerMetrics,
) {
    use compio::io::AsyncWriteExt;

    // Read initial data into a pooled buffer.
    let buf = pool.take();
    let BufResult(result, buf) = stream.read(buf).await;
    let n = match result {
        Ok(0) => {
            pool.give(buf);
            return;
        }
        Ok(n) => n,
        Err(_) => {
            pool.give(buf);
            return;
        }
    };

    let first_byte = buf[0];

    if protocol::is_protocol_sentinel(first_byte) {
        // Protocol header detected. Need at least 2 bytes to read header_len.
        let mut header_bytes = buf[..n].to_vec();
        pool.give(buf);

        if header_bytes.len() < 2 {
            if !read_header_bytes(stream, &mut header_bytes, 2).await {
                return;
            }
        }

        let header_len = header_bytes[1] as usize;
        if header_len < protocol::HEADER_MIN {
            // Invalid header — fall through to echo.
            let BufResult(result, _) = stream.write_all(header_bytes).await;
            if result.is_err() {
                return;
            }
            handle_echo_loop(stream, pool, metrics).await;
            return;
        }

        // Read remaining header bytes if needed.
        if header_bytes.len() < header_len {
            if !read_header_bytes(stream, &mut header_bytes, header_len).await {
                return;
            }
        }

        if let Some(header) = protocol::parse_header(&header_bytes[..header_len]) {
            let leftover = header_bytes[header_len..].to_vec();
            dispatch_protocol(stream, header, leftover, pool, metrics).await;
            return;
        }

        // Failed to parse — echo back what we got.
        let BufResult(result, _) = stream.write_all(header_bytes).await;
        if result.is_err() {
            return;
        }
        handle_echo_loop(stream, pool, metrics).await;
    } else {
        // Not a protocol header — echo back what we received.
        let data = buf[..n].to_vec();
        pool.give(buf);
        metrics.add_bytes_received(n as u64);
        metrics.add_bytes_sent(n as u64);
        let BufResult(result, _) = stream.write_all(data).await;
        if result.is_err() {
            return;
        }
        handle_echo_loop(stream, pool, metrics).await;
    }
}

/// Dispatch to the appropriate protocol mode handler.
///
/// `leftover` contains bytes received beyond the protocol header. They belong
/// to the first request.
async fn dispatch_protocol(
    stream: &mut ObservedStream<'_>,
    header: protocol::ParsedHeader,
    leftover: Vec<u8>,
    pool: &BufPool,
    metrics: &WorkerMetrics,
) {
    match header.mode {
        protocol::MODE_RR => handle_rr(stream, &header, leftover, pool, metrics).await,
        protocol::MODE_SINK => {
            metrics.add_bytes_received(leftover.len() as u64);
            handle_sink(stream, pool, metrics).await;
        }
        protocol::MODE_SOURCE => {
            handle_source(
                stream,
                header.response_size,
                header.latency_us,
                pool,
                metrics,
            )
            .await;
        }
        protocol::MODE_BIDIR => handle_bidir(stream, header, leftover, pool, metrics).await,
        protocol::MODE_CRR => {
            let mut transactions = Transactions::new(&header, leftover, pool, metrics);
            transactions.next(stream).await;
            transactions.finish();
            // Handler returns -- connection closes.
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Mode handlers
// ---------------------------------------------------------------------------

/// RR mode: read request_size bytes, write response_size bytes, repeat.
async fn handle_rr(
    stream: &mut ObservedStream<'_>,
    header: &protocol::ParsedHeader,
    leftover: Vec<u8>,
    pool: &BufPool,
    metrics: &WorkerMetrics,
) {
    if !header.per_request_sizes && header.request_size == 0 && header.response_size == 0 {
        // Nothing would ever be read or written: this loop would spin without
        // yielding and hang every connection of the worker.
        return;
    }
    if header.per_request_sizes {
        use compio::io::AsyncWriteExt;
        let BufResult(result, _) = stream.write_all(protocol::REQUEST_SIZES_ACK).await;
        if result.is_err() {
            return;
        }
    }
    let mut transactions = Transactions::new(header, leftover, pool, metrics);
    while transactions.next(stream).await {}
    transactions.finish();
}

/// BIDIR mode: read and write simultaneously.
///
/// For v1: alternate read/write like RR. A full implementation would use
/// `try_clone()` for concurrent read/write.
async fn handle_bidir(
    stream: &mut ObservedStream<'_>,
    header: protocol::ParsedHeader,
    leftover: Vec<u8>,
    pool: &BufPool,
    metrics: &WorkerMetrics,
) {
    let header = protocol::ParsedHeader {
        latency_us: None,
        error_rate: None,
        per_request_sizes: false,
        ..header
    };
    handle_rr(stream, &header, leftover, pool, metrics).await;
}

/// The request/response transactions of one connection.
struct Transactions<'a> {
    /// Sizes for every transaction, or `None` if each request states its own.
    sizes: Option<(u16, u32)>,
    latency_us: Option<u32>,
    error_rate: Option<u32>,
    /// Received but not yet consumed.
    leftover: Vec<u8>,
    /// Reused for all responses; `write_all` hands it back unchanged.
    resp_buf: Vec<u8>,
    rng: SmallRng,
    pool: &'a BufPool,
    metrics: &'a WorkerMetrics,
}

impl<'a> Transactions<'a> {
    fn new(
        header: &protocol::ParsedHeader,
        leftover: Vec<u8>,
        pool: &'a BufPool,
        metrics: &'a WorkerMetrics,
    ) -> Self {
        let sizes = (header.request_size, header.response_size);
        Self {
            sizes: (!header.per_request_sizes).then_some(sizes),
            latency_us: header.latency_us,
            error_rate: header.error_rate,
            leftover,
            resp_buf: pool.take(),
            rng: SmallRng::from_entropy(),
            pool,
            metrics,
        }
    }

    fn finish(self) {
        self.pool.give(self.resp_buf);
    }

    /// Read exactly `n` bytes, or `None` if the connection ended.
    async fn read(&mut self, stream: &mut ObservedStream<'_>, n: usize) -> Option<Vec<u8>> {
        use compio::io::AsyncReadExt;

        let mut data: Vec<u8> = self.leftover.drain(..n.min(self.leftover.len())).collect();
        if data.len() < n {
            // N.B. read_exact fills the whole capacity, so the buffer must be
            // exactly as large as what is missing, not a pooled one.
            let result = stream.read_exact(vec![0u8; n - data.len()]).await;
            result.0.ok()?;
            data.extend_from_slice(&result.1);
        }
        Some(data)
    }

    /// Serve one transaction. Returns whether the connection can carry another.
    async fn next(&mut self, stream: &mut ObservedStream<'_>) -> bool {
        use compio::io::AsyncWriteExt;

        let (request_size, response_size) = match self.sizes {
            Some(sizes) => sizes,
            None => {
                let Some(prefix) = self.read(stream, protocol::REQUEST_SIZES_LEN).await else {
                    return false;
                };
                protocol::parse_request_sizes(prefix.try_into().expect("read exactly this many"))
            }
        };
        let resp_size = response_size as usize;

        if self.read(stream, request_size.into()).await.is_none() {
            return false;
        }
        self.metrics.add_bytes_received(request_size.into());

        // Error injection: truncate response and close connection.
        if let Some(rate) = self.error_rate {
            if self.rng.gen_range(0..10000u32) < rate {
                let half = resp_size / 2;
                if half > 0 {
                    let BufResult(_, _) = stream.write_all(vec![0xEE_u8; half]).await;
                }
                self.metrics.inc_errors();
                return false;
            }
        }

        // Latency injection: sleep before writing response.
        if let Some(us) = self.latency_us {
            compio::time::sleep(Duration::from_micros(us as u64)).await;
        }

        if resp_size > 0 {
            let mut resp_buf = std::mem::take(&mut self.resp_buf);
            if resp_buf.len() < resp_size {
                resp_buf.resize(resp_size, 0xAA);
            }
            let BufResult(result, returned) = stream.write_all(resp_buf.slice(..resp_size)).await;
            self.resp_buf = returned.into_inner();
            if result.is_err() {
                return false;
            }
            self.metrics.add_bytes_sent(resp_size as u64);
        }

        self.metrics.inc_requests_completed();
        true
    }
}

/// SINK mode: read and discard all incoming data.
async fn handle_sink(stream: &mut ObservedStream<'_>, pool: &BufPool, metrics: &WorkerMetrics) {
    let mut buf = pool.take();
    loop {
        let BufResult(result, b) = stream.read(buf).await;
        buf = b;
        match result {
            Ok(0) => break, // EOF
            Ok(n) => {
                metrics.add_bytes_received(n as u64);
            }
            Err(_) => break,
        }
    }
    pool.give(buf);
}

/// SOURCE mode: write response_size-byte chunks continuously.
async fn handle_source(
    stream: &mut ObservedStream<'_>,
    chunk_size: u32,
    latency_us: Option<u32>,
    pool: &BufPool,
    metrics: &WorkerMetrics,
) {
    use compio::io::AsyncWriteExt;

    let size = chunk_size as usize;

    // Take one buffer, reuse across iterations.
    let mut buf = pool.take();
    if buf.len() > size {
        buf.truncate(size);
    } else if buf.len() < size {
        buf.resize(size, 0xAA);
    }

    loop {
        if let Some(us) = latency_us {
            compio::time::sleep(Duration::from_micros(us as u64)).await;
        }
        let BufResult(result, returned) = stream.write_all(buf).await;
        buf = returned;
        if result.is_err() {
            break;
        }
        metrics.add_bytes_sent(size as u64);
    }
    pool.give(buf);
}

/// Echo loop: read data, write it back. Used after the initial bytes have
/// already been echoed for non-protocol connections.
async fn handle_echo_loop(
    stream: &mut ObservedStream<'_>,
    pool: &BufPool,
    metrics: &WorkerMetrics,
) {
    use compio::io::AsyncWriteExt;

    let mut buf = pool.take();
    loop {
        let BufResult(result, b) = stream.read(buf).await;
        buf = b;
        match result {
            Ok(0) => break,
            Ok(n) => {
                metrics.add_bytes_received(n as u64);
                // Take a write buffer from pool, copy read data into it.
                let mut write_buf = pool.take();
                write_buf.truncate(n);
                if write_buf.len() < n {
                    write_buf.resize(n, 0);
                }
                write_buf[..n].copy_from_slice(&buf[..n]);

                let BufResult(result, returned) = stream.write_all(write_buf).await;
                pool.give(returned);
                if result.is_err() {
                    break;
                }
                metrics.add_bytes_sent(n as u64);
            }
            Err(_) => break,
        }
    }
    pool.give(buf);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[compio::test]
    async fn burst_of_connections_waits_to_be_accepted() {
        let listener = compio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        extend_backlog(&listener);
        let addr = listener.local_addr().unwrap();
        // Nothing accepts them, so they succeed only while the queue has room.
        let clients: Vec<_> = (0..500)
            .map(|_| std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(900)))
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(clients.len(), 500);
    }

    #[compio::test]
    async fn closing_waits_for_every_connection() {
        /// Takes longer to drop than a socket does.
        struct Slow;
        impl Drop for Slow {
            fn drop(&mut self) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let connections = Rc::new(Connections::default());
        let metrics = Arc::new(WorkerMetrics::new());
        for _ in 0..100 {
            let slow = Slow;
            connections.spawn(metrics.clone(), async move {
                let _slow = slow;
                std::future::pending().await
            });
        }
        connections.spawn(metrics.clone(), async {});
        // Tasks run in order, so all others have run once this one has.
        compio::runtime::spawn(async {}).await.unwrap();
        assert_eq!(connections.len(), 100, "one has ended by itself");

        connections.close().await;
        assert_eq!(connections.len(), 0);
        let metrics = metrics.snapshot();
        assert_eq!(metrics.connections_accepted, 101);
        assert_eq!(metrics.connections_closed, 101);
    }
}
