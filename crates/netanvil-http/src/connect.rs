//! Opening connections: name resolution, TCP, TLS.

use std::cell::{Cell, OnceCell};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::AsRawFd;
use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use compio::net::TcpStream;
use netanvil_net::{within, BufferCache, ConnectOptions};
use netanvil_types::config::{DnsMode, HttpVersion};
use netanvil_types::ExecutionError;
use rustls::pki_types::ServerName;

use crate::config::HttpConfig;
use crate::observed::{ObserveConfig, Observer};
use crate::progress::Progress;
use crate::resolve::Resolver;
use crate::stream::{HttpStream, SocketIo, SocketReader, MAX_PENDING_WRITE};
use crate::tasks::{Sockets, Tasks};
use crate::throttle::{self, MaybeThrottled, ThrottledStream};
use crate::{error, tls};

/// Where a connection leads.
#[derive(Debug)]
pub(crate) struct Endpoint {
    pub(crate) https: bool,
    /// Name or address, without the brackets of an IPv6 literal.
    pub(crate) host: String,
    pub(crate) port: u16,
}

/// TLS settings, or why they cannot be used.
pub(crate) type TlsSetup = Result<Arc<rustls::ClientConfig>, String>;

pub(crate) struct Connector {
    config: Arc<HttpConfig>,
    tls: OnceCell<TlsSetup>,
    observe: Option<ObserveConfig>,
    resolver: Resolver,
    sockets: Rc<Sockets>,
    write_buffers: Rc<BufferCache>,
}

impl Connector {
    pub(crate) fn new(
        config: Arc<HttpConfig>,
        tls: Option<TlsSetup>,
        observe: Option<ObserveConfig>,
        tasks: Rc<Tasks>,
    ) -> Self {
        Self {
            config,
            tls: tls.map_or_else(OnceCell::new, OnceCell::from),
            observe,
            sockets: tasks.sockets(),
            write_buffers: Rc::new(BufferCache::new(MAX_PENDING_WRITE)),
            resolver: Resolver::new(tasks),
        }
    }

    /// Connect within the connect timeout. Returns the stream and whether it
    /// carries HTTP/2.
    pub(crate) async fn connect(
        &self,
        endpoint: &Endpoint,
        progress: &Progress,
    ) -> Result<(HttpStream, bool), ExecutionError> {
        let phase = Cell::new("name resolution");
        let limit = self.config.connect_timeout;
        let open = pin!(self.open(endpoint, progress, &phase));
        match within(limit, open).await {
            Some(result) => result,
            // Unlike a refusal, this says that the target is slow.
            None => Err(ExecutionError::TimedOut(format!(
                "{} not finished after {limit:?}",
                phase.get()
            ))),
        }
    }

    async fn open(
        &self,
        endpoint: &Endpoint,
        progress: &Progress,
        phase: &Cell<&'static str>,
    ) -> Result<(HttpStream, bool), ExecutionError> {
        let addrs = self.resolve(endpoint, progress).await?;
        phase.set("TCP connect");
        let tcp = timed(&progress.tcp, self.connect_any(&addrs)).await?;
        let mut io = self.wrap(tcp);

        let version = self.config.http_version;
        let wants_h2 = matches!(version, HttpVersion::Http2 | HttpVersion::Http2c);
        if !endpoint.https {
            if wants_h2 && self.config.tcp_fast_open {
                io.await_request();
            }
            return Ok((HttpStream::plain(io), wants_h2));
        }

        phase.set("TLS handshake");
        let connector = futures_rustls::TlsConnector::from(self.tls()?);
        let name = self.config.tls.sni_override.as_deref();
        let name = name.unwrap_or(&endpoint.host).to_owned();
        let name = ServerName::try_from(name.clone())
            .map_err(|e| ExecutionError::Tls(format!("server name '{name}': {e}")))?;
        let opening = io.fast_opening();
        let handshake = connector.connect(name, io);
        let stream = timed(&progress.tls, handshake).await.map_err(|e| {
            let never_open = opening.and_then(|o| o.failure());
            never_open.unwrap_or_else(|| error::handshake(&e))
        })?;
        let is_h2 = stream.get_ref().1.alpn_protocol() == Some(b"h2");
        if wants_h2 && !is_h2 {
            return Err(ExecutionError::Tls(
                "the server did not agree to HTTP/2 (ALPN protocol h2)".into(),
            ));
        }
        Ok((HttpStream::tls(stream), is_h2))
    }

    async fn resolve(
        &self,
        endpoint: &Endpoint,
        progress: &Progress,
    ) -> Result<Vec<SocketAddr>, ExecutionError> {
        let host = endpoint.host.as_str();
        let mut addrs = match host.parse::<IpAddr>() {
            Ok(ip) => vec![SocketAddr::new(ip, endpoint.port)],
            Err(_) => {
                let lookup = timed(&progress.dns, self.resolver.resolve(host));
                let mut addrs = lookup.await.map_err(|e| {
                    ExecutionError::Connect(format!("cannot resolve host '{host}': {e}"))
                })?;
                addrs.iter_mut().for_each(|a| a.set_port(endpoint.port));
                addrs
            }
        };
        if let Some(mode) = &self.config.dns_mode {
            apply_dns_mode(&mut addrs, mode);
        }
        if addrs.is_empty() {
            let kind = match self.config.dns_mode {
                Some(DnsMode::V4) => "IPv4 ",
                Some(DnsMode::V6) => "IPv6 ",
                _ => "",
            };
            return Err(ExecutionError::Connect(format!(
                "host '{host}' has no {kind}address"
            )));
        }
        Ok(addrs)
    }

    /// Connect to the first address that accepts. With Fast Open, one of which
    /// there is a cookie is taken without asking: it has accepted before.
    async fn connect_any(&self, addrs: &[SocketAddr]) -> Result<TcpStream, ExecutionError> {
        let options = ConnectOptions {
            max_segment: self.config.bandwidth_bps.map(|_| throttle::MAX_SEGMENT),
            fast_open: self.config.tcp_fast_open,
            ..Default::default()
        };
        let mut last = None;
        for addr in addrs {
            let connect = async {
                let tcp = options.tcp_socket(*addr)?;
                netanvil_net::connect(&tcp, *addr).await?;
                Ok(tcp)
            };
            match connect.await {
                Ok(tcp) => return Ok(tcp),
                Err(e) => last = Some(e),
            }
        }
        Err(error::connect(last.expect("at least one address")))
    }

    /// Apply throttling and sampling to a new socket.
    fn wrap(&self, tcp: TcpStream) -> SocketIo {
        let writer = tcp.clone();
        let stream = match self.config.bandwidth_bps {
            Some(bps) => {
                let fd = tcp.as_raw_fd();
                let (rcvbuf, clamp) = throttle::compute_socket_opts(bps);
                if let Err(e) = throttle::set_rcvbuf(fd, rcvbuf) {
                    tracing::warn!(rcvbuf, "failed to set SO_RCVBUF: {e}");
                }
                if let Err(e) = throttle::set_window_clamp(fd, clamp) {
                    tracing::warn!(clamp, "failed to set TCP_WINDOW_CLAMP: {e}");
                }
                MaybeThrottled::Throttled(ThrottledStream::new(tcp, bps))
            }
            None => MaybeThrottled::Direct(tcp),
        };
        let observer = self.observe.clone().map(Observer::new);
        let mut reader = SocketReader::new(stream, observer);
        if self.config.tcp_fast_open {
            reader = reader.with_fast_open();
        }
        SocketIo::new(
            reader,
            writer,
            self.sockets.clone(),
            self.write_buffers.clone(),
        )
    }

    fn tls(&self) -> Result<Arc<rustls::ClientConfig>, ExecutionError> {
        self.tls
            .get_or_init(|| load_tls(&self.config))
            .clone()
            .map_err(ExecutionError::Tls)
    }
}

pub(crate) fn load_tls(config: &HttpConfig) -> TlsSetup {
    tls::build_tls_config(&config.tls, config.http_version)
        .map(Arc::new)
        .map_err(|e| e.to_string())
}

/// Add the time `future` takes to `total`, also if it is cancelled.
async fn timed<T>(total: &Cell<Duration>, future: impl Future<Output = T>) -> T {
    struct Timer<'a>(&'a Cell<Duration>, Instant);
    impl Drop for Timer<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + netanvil_clock::since(self.1));
        }
    }
    let _timer = Timer(total, netanvil_clock::now());
    future.await
}

fn apply_dns_mode(addrs: &mut Vec<SocketAddr>, mode: &DnsMode) {
    match mode {
        DnsMode::V4 => addrs.retain(SocketAddr::is_ipv4),
        DnsMode::V6 => addrs.retain(SocketAddr::is_ipv6),
        // Stable, so the resolver's order holds within each family.
        DnsMode::PreferV4 => addrs.sort_by_key(SocketAddr::is_ipv6),
        DnsMode::PreferV6 => addrs.sort_by_key(SocketAddr::is_ipv4),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use socket2::{Domain, SockRef, Socket, Type};

    #[test]
    fn dns_mode_filters_or_orders_addresses() {
        let choose = |mode| {
            let mut addrs: Vec<SocketAddr> = ["[::1]:1", "1.1.1.1:1", "[::2]:1", "2.2.2.2:1"]
                .iter()
                .map(|a| a.parse().unwrap())
                .collect();
            apply_dns_mode(&mut addrs, &mode);
            let ips: Vec<String> = addrs.iter().map(|a| a.ip().to_string()).collect();
            ips.join(" ")
        };
        assert_eq!(choose(DnsMode::V4), "1.1.1.1 2.2.2.2");
        assert_eq!(choose(DnsMode::V6), "::1 ::2");
        assert_eq!(choose(DnsMode::PreferV4), "1.1.1.1 2.2.2.2 ::1 ::2");
        assert_eq!(choose(DnsMode::PreferV6), "::1 ::2 1.1.1.1 2.2.2.2");
    }

    /// The connection is there when this thread looks at the clock again.
    #[compio::test]
    async fn a_connection_in_time_counts_even_if_it_is_noticed_late() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let config = HttpConfig {
            connect_timeout: Duration::from_millis(5),
            ..Default::default()
        };
        let connector = Connector::new(config.into(), None, None, Rc::default());
        let endpoint = Endpoint {
            https: false,
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        };
        // Each time, the choice could be right by accident.
        for _ in 0..30 {
            let held_up = compio::runtime::spawn(async {
                std::thread::sleep(Duration::from_millis(10));
            });
            let progress = Progress::new(Duration::from_secs(5));
            connector.connect(&endpoint, &progress).await.unwrap();
            held_up.await.unwrap();
        }
    }

    #[compio::test]
    async fn the_next_address_is_tried_if_one_refuses() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let good = listener.local_addr().unwrap();
        // Nothing listens there, but nobody else gets the port either.
        let unused = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        unused.bind(&local.into()).unwrap();
        let bad = unused.local_addr().unwrap().as_socket().unwrap();

        let connector = Connector::new(Arc::default(), None, None, Rc::default());
        let stream = connector.connect_any(&[bad, good]).await.unwrap();
        assert_eq!(stream.peer_addr().unwrap(), good);
        assert!(connector.connect_any(&[bad]).await.is_err());

        assert!(SockRef::from(&stream).tcp_nodelay().unwrap());
    }
}
