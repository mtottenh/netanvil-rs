//! Servers and helpers shared by the tests of the HTTP client.
#![allow(dead_code)] // No test binary uses all of them.

use std::convert::Infallible;
use std::future::Future;
use std::io::{self, BufRead, BufReader, Read};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use http_body_util::{combinators::BoxBody, BodyExt};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use netanvil_http::HttpExecutor;
use netanvil_types::{
    ExecutionResult, HttpRequestSpec, RequestContext, RequestExecutor, TlsClientConfig,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub fn context() -> RequestContext {
    let now = Instant::now();
    RequestContext {
        request_id: 1,
        intended_time: now,
        sent_time: now,
        actual_time: now,
        dispatch_time: now,
        core_id: 0,
        is_sampled: false,
        session_id: None,
    }
}

pub fn get(url: impl Into<String>) -> HttpRequestSpec {
    HttpRequestSpec {
        method: http::Method::GET,
        url: url.into(),
        ..Default::default()
    }
}

pub fn with_header(mut spec: HttpRequestSpec, name: &str, value: &str) -> HttpRequestSpec {
    spec.headers.push((name.into(), value.into()));
    spec
}

pub async fn send(executor: &HttpExecutor, spec: HttpRequestSpec) -> ExecutionResult {
    executor.execute(&spec, &context()).await
}

/// Send and expect a 200.
#[track_caller]
pub fn assert_ok(result: &ExecutionResult) {
    assert!(result.error.is_none(), "{:?}", result.error);
    assert_eq!(result.status, Some(200));
}

/// Run on a new compio runtime, but not forever.
pub fn block_on<T>(future: impl Future<Output = T>) -> T {
    let runtime = compio::runtime::RuntimeBuilder::new().build().unwrap();
    runtime.block_on(async {
        compio::time::timeout(Duration::from_secs(30), future)
            .await
            .expect("the test hangs")
    })
}

pub async fn sleep_ms(ms: u64) {
    compio::time::sleep(Duration::from_millis(ms)).await
}

/// A server with full control over the bytes. `handle` gets each connection
/// and its number, on a thread of its own.
pub fn raw_server(handle: impl Fn(usize, TcpStream) + Send + Sync + 'static) -> RawServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let (count, handle) = (accepted.clone(), Arc::new(handle));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let number = count.fetch_add(1, Ordering::SeqCst);
            let handle = handle.clone();
            std::thread::spawn(move || handle(number, stream));
        }
    });
    RawServer { addr, accepted }
}

pub struct RawServer {
    pub addr: SocketAddr,
    accepted: Arc<AtomicUsize>,
}

impl RawServer {
    pub fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    pub fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

/// Read one request, body included. Returns its head, or `None` when the
/// client has closed the connection.
pub fn read_request(stream: &TcpStream) -> Option<String> {
    // Requests are not pipelined, so the buffer never holds part of the next.
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        if line == "\r\n" {
            break;
        }
        head.push_str(&line);
    }
    reader.read_exact(&mut vec![0; length]).ok()?;
    Some(head)
}

pub type Body = BoxBody<Bytes, Infallible>;

pub fn full(body: impl Into<Bytes>) -> Body {
    http_body_util::Full::new(body.into()).boxed()
}

/// (server name, ALPN protocol, session was resumed)
pub type Handshake = (Option<String>, Option<String>, bool);

/// What a [`hyper_server`] has seen of its connections.
#[derive(Default)]
pub struct Seen {
    /// Accepted by TCP.
    pub accepted: AtomicUsize,
    /// Accepted and not closed yet.
    pub open: AtomicUsize,
    pub handshakes: Mutex<Vec<Handshake>>,
    /// Bytes of HTTP that arrived and that were sent, without what TLS adds.
    pub read: AtomicU64,
    pub written: AtomicU64,
}

/// Counts what a server reads and writes.
struct Counting<S> {
    stream: S,
    seen: Arc<Seen>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Counting<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.stream).poll_read(cx, buf);
        let read = buf.filled().len() - before;
        self.seen.read.fetch_add(read as u64, Ordering::SeqCst);
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Counting<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = result {
            self.seen.written.fetch_add(n as u64, Ordering::SeqCst);
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

pub struct HyperServer {
    pub addr: SocketAddr,
    pub seen: Arc<Seen>,
}

impl HyperServer {
    pub fn accepted(&self) -> usize {
        self.seen.accepted.load(Ordering::SeqCst)
    }

    pub fn open(&self) -> usize {
        self.seen.open.load(Ordering::SeqCst)
    }

    pub fn url(&self, scheme: &str) -> String {
        format!("{scheme}://localhost:{}/", self.addr.port())
    }
}

/// An HTTP/1.1 and HTTP/2 server, over TLS if `tls` is given.
pub fn hyper_server<F>(
    tls: Option<rustls::ServerConfig>,
    respond: impl Fn(Request<Incoming>) -> F + Clone + Send + 'static,
) -> HyperServer
where
    F: Future<Output = Response<Body>> + Send + 'static,
{
    hyper_server_at("127.0.0.1:0", tls, respond)
}

pub fn hyper_server_at<F>(
    addr: &str,
    tls: Option<rustls::ServerConfig>,
    respond: impl Fn(Request<Incoming>) -> F + Clone + Send + 'static,
) -> HyperServer
where
    F: Future<Output = Response<Body>> + Send + 'static,
{
    let seen = Arc::new(Seen::default());
    let shared = seen.clone();
    let listener = TcpListener::bind(addr).unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let serve = async move {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let acceptor = tls.map(|tls| tokio_rustls::TlsAcceptor::from(Arc::new(tls)));
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let (seen, acceptor) = (shared.clone(), acceptor.clone());
            let respond = respond.clone();
            seen.accepted.fetch_add(1, Ordering::SeqCst);
            seen.open.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request| {
                    let response = respond(request);
                    async move { Ok::<_, Infallible>(response.await) }
                });
                let builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
                match acceptor {
                    None => {
                        let seen = seen.clone();
                        let io = TokioIo::new(Counting { stream: tcp, seen });
                        let _ = builder.serve_connection(io, service).await;
                    }
                    Some(acceptor) => {
                        if let Ok(stream) = acceptor.accept(tcp).await {
                            let session = stream.get_ref().1;
                            let alpn = session.alpn_protocol();
                            seen.handshakes.lock().unwrap().push((
                                session.server_name().map(str::to_owned),
                                alpn.map(|p| String::from_utf8_lossy(p).into_owned()),
                                session.handshake_kind() == Some(rustls::HandshakeKind::Resumed),
                            ));
                            let seen = seen.clone();
                            let io = TokioIo::new(Counting { stream, seen });
                            let _ = builder.serve_connection(io, service).await;
                        }
                    }
                }
                seen.open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    };
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(serve);
    });
    HyperServer { addr, seen }
}

/// A server that answers `hello` to everything.
pub fn hello_server(tls: Option<rustls::ServerConfig>) -> HyperServer {
    hyper_server(tls, |_| async { Response::new(full("hello")) })
}

/// A CA and a certificate for `localhost` and 127.0.0.1 issued by it.
pub struct Certs {
    pub ca: String,
    cert: rcgen::Certificate,
    key: rcgen::KeyPair,
}

impl Certs {
    pub fn new() -> Self {
        Self::for_names(&["localhost", "127.0.0.1"])
    }

    pub fn for_names(names: &[&str]) -> Self {
        let mut ca = rcgen::CertificateParams::new(vec![]).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca.distinguished_name
            .push(rcgen::DnType::CommonName, format!("CA for {names:?}"));
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let ca = ca.self_signed(&ca_key).unwrap();
        let names: Vec<_> = names.iter().map(|n| n.to_string()).collect();
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(names)
            .unwrap()
            .signed_by(&key, &ca, &ca_key)
            .unwrap();
        Self {
            ca: ca.pem(),
            cert,
            key,
        }
    }

    pub fn server(&self, alpn: &[&str]) -> rustls::ServerConfig {
        let provider = rustls::crypto::ring::default_provider();
        let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![self.cert.der().clone()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(self.key.serialize_der()).into(),
            )
            .unwrap();
        config.alpn_protocols = alpn.iter().map(|p| p.as_bytes().to_vec()).collect();
        config
    }

    /// Client settings that trust only this CA.
    pub fn client(&self) -> TlsClientConfig {
        TlsClientConfig {
            ca_cert: Some(self.ca.clone()),
            ..Default::default()
        }
    }
}
