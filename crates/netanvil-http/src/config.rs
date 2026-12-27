//! Options of the HTTP client.

use std::sync::Arc;
use std::time::Duration;

use http::HeaderName;
use netanvil_types::config::{DnsMode, HttpProtocolConfig, HttpVersion, TlsClientConfig};
use netanvil_types::{ConnectionPolicy, Protocol};

use crate::connect::{load_tls, TlsSetup};
use crate::executor::HttpExecutor;
use crate::observed::ObserveConfig;

/// How an [`HttpExecutor`] connects and what it reports.
#[derive(Debug, Clone)]
pub struct HttpConfig {
    /// Limit on a whole request, from getting a connection to the last byte of
    /// the response.
    pub request_timeout: Duration,
    /// Limit on opening a connection: name resolution, TCP and TLS together.
    pub connect_timeout: Duration,
    /// Connections that may exist at once per target. Further requests queue
    /// for one, and the wait is part of their latency. 0 = unlimited.
    ///
    /// HTTP/2 requests share a single connection per target.
    pub max_connections: usize,
    /// How many requests a connection carries. With `NoReuse`, connections stay
    /// open until the executor is dropped or the server closes them.
    ///
    /// A request that has a `Connection: close` header is always the last.
    pub connection_policy: ConnectionPolicy,
    /// Which addresses of a host name to use, and in which order.
    pub dns_mode: Option<DnsMode>,
    /// Send the first request, or with TLS the start of the handshake, along
    /// with the SYN to servers that support it.
    pub tcp_fast_open: bool,
    pub http_version: HttpVersion,
    /// Read rate per connection in bits per second. The receive window is
    /// reduced to match, so that the server notices.
    pub bandwidth_bps: Option<u64>,
    pub tls: TlsClientConfig,
    pub capture: Capture,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            request_timeout: Protocol::Http.facts().default_request_timeout,
            connect_timeout: HttpProtocolConfig::default().connect_timeout,
            max_connections: 0,
            connection_policy: ConnectionPolicy::KeepAlive,
            dns_mode: None,
            tcp_fast_open: false,
            http_version: HttpVersion::default(),
            bandwidth_bps: None,
            tls: TlsClientConfig::default(),
            capture: Capture::default(),
        }
    }
}

/// Parts of the response to keep in the `ExecutionResult`.
#[derive(Debug, Clone, Default)]
pub struct Capture {
    pub headers: CaptureHeaders,
    pub body: bool,
}

/// Response headers to keep.
#[derive(Debug, Clone, Default)]
pub enum CaptureHeaders {
    #[default]
    None,
    Named(Vec<HeaderName>),
    All,
}

/// Creates the executors of all cores.
///
/// The files that the TLS settings refer to are read once, here, rather than
/// on every core or, worse, for every connection.
#[derive(Clone)]
pub struct HttpExecutorFactory {
    config: Arc<HttpConfig>,
    tls: TlsSetup,
}

impl HttpExecutorFactory {
    /// Reads files, so it does not belong on an I/O worker.
    ///
    /// Unusable TLS settings are no obstacle to plain HTTP. They fail the
    /// requests to `https://` URLs; see [`require_tls`](Self::require_tls).
    pub fn new(config: HttpConfig) -> Self {
        let tls = load_tls(&config);
        Self {
            config: Arc::new(config),
            tls,
        }
    }

    /// Fails with the reason if no `https://` request can work.
    pub fn require_tls(&self) -> Result<(), String> {
        self.tls.as_ref().map(drop).map_err(String::clone)
    }

    /// An executor for the calling core. With `observe`, its sockets are
    /// sampled.
    pub fn executor(&self, observe: Option<ObserveConfig>) -> HttpExecutor {
        // Session tickets are kept in the settings behind a lock, so each core
        // gets its own copy.
        let tls = self.tls.as_ref().map_err(String::clone).map(|shared| {
            let mut tls = rustls::ClientConfig::clone(shared);
            if !self.config.tls.disable_session_resumption {
                tls.resumption = rustls::client::Resumption::default();
            }
            Arc::new(tls)
        });
        HttpExecutor::with_tls_setup(self.config.clone(), Some(tls), observe)
    }
}
