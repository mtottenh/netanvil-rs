//! Accepting connections.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::Router;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use rustls::server::Acceptor;
use socket2::SockRef;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::server::TlsStream;
use tokio_rustls::{LazyConfigAcceptor, TlsAcceptor};
use tower::ServiceExt;

use crate::access::{listen, Rules};
use crate::answer::ApiResponse;
use crate::changes::Changes;
use crate::door::{self, Door, LOGIN_PROTOCOL};
use crate::guard::{Guard, Peer};
use crate::limits::{Connections, Limits, Slot};
use crate::{Access, Audit, Certificates, Permission, Port, Routes};

/// A service that listens. It talks to nobody without a certificate, unless that is what
/// somebody wants at a service that has a [`Door`].
pub struct Service {
    pub(crate) listener: std::net::TcpListener,
    pub(crate) guard: Guard,
    /// The way in for clients in this process, and the connections that they make.
    #[cfg(any(test, feature = "testing"))]
    local: Option<(crate::Local, crate::local::Streams)>,
}

/// The documentation gives all of these limits, and is tested with them.
impl Service {
    /// Connections of clients that have proven who they are.
    pub const MAX_CONNECTIONS: usize = 256;

    /// Those from one address. Does not apply to loopback, where a reverse proxy may
    /// be.
    pub const MAX_CONNECTIONS_PER_CLIENT: usize = 64;

    /// As many with the same certificate stay open when somebody else finds no place.
    pub const KEPT_CONNECTIONS_PER_CERTIFICATE: usize = 32;

    /// Addresses from which somebody has proven who that is. New connections from there do
    /// not wait for all others, see `whose_turn`.
    pub const KNOWN_CLIENTS: usize = 1024;

    /// Connections of all others, if the process may open enough files. They do not
    /// take places from those who have proven it.
    pub const MAX_UNPROVEN_CONNECTIONS: usize = 4096;

    /// Connections that can wait until they are accepted, if the system allows that many.
    pub const WAITING_CONNECTIONS: usize = 1024;

    /// So many of them are accepted before anybody else goes on. With one at a time, they
    /// would wait for as many steps of handshakes. And nobody can be preferred as long as
    /// their connection is in that queue: if new ones come faster than they are accepted, a
    /// client that is known gets in as rarely as all others.
    pub const ACCEPTED_AT_ONCE: usize = 64;

    /// How long a connection lasts without a certificate that counts here, and how
    /// long the head of a request may take in any case.
    pub const PROOF_TIMEOUT: Duration = Duration::from_secs(30);

    /// How long somebody may take to log in on one connection. In this time, he may have to
    /// type a passphrase or to look for the key.
    pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(120);

    /// A message of somebody who wants to log in. This is enough for a request with a large
    /// key and a proof.
    pub const MAX_LOGIN_BYTES: usize = 16 * 1024;

    /// How many changes one person can make within [`Self::CHANGES_PERIOD`]. Each has a line in
    /// the audit log. Signals, and whatever ends a test or the hold of its rate, have
    /// no such limit.
    pub const MAX_CHANGES: usize = 600;

    pub const CHANGES_PERIOD: Duration = Duration::from_secs(60);

    /// The same for logins, which have a line each as well.
    pub const MAX_LOGINS: usize = 600;

    /// If a large answer has not moved for so long, the next one of the same client gets its
    /// place. Clients of ours wait 5 seconds for an answer.
    pub const STUCK: Duration = Duration::from_secs(3);

    /// How long the body of a request may take.
    pub const BODY_TIMEOUT: Duration = Duration::from_secs(60);

    /// How many large bodies a route has or works on at a time, each from another client.
    pub const LARGE_BODIES: usize = 4;

    /// Enough for the head of a usual request. Limits what a client can make the
    /// service keep in memory.
    pub const MAX_HEAD_BYTES: usize = 16 * 1024;

    /// Files that are open for a moment whenever a service looks at its certificates: one
    /// after the other, besides a lock.
    pub const CERTIFICATE_FILES: u64 = 2;

    /// Listen on an address, given as `port` or `address:port`. A port alone means
    /// all interfaces.
    pub fn bind(port: Port, address: &str, access: Access) -> io::Result<Self> {
        Self::with_rules(Rules { port, only: None }, address, access)
    }

    /// The same for a service that has nothing but metrics.
    pub fn bind_metrics(port: Port, address: &str, access: Access) -> io::Result<Self> {
        let rules = Rules {
            port,
            only: Some(Permission::ReadMetrics),
        };
        Self::with_rules(rules, address, access)
    }

    fn with_rules(rules: Rules, address: &str, access: Access) -> io::Result<Self> {
        Ok(Self {
            listener: listen(address)?,
            guard: Guard {
                rules,
                tls: access.tls,
                allowed_hosts: access.allowed_hosts,
                limits: Limits::default(),
                audit: Audit::default(),
                door: None,
                changes: Changes::default(),
            },
            #[cfg(any(test, feature = "testing"))]
            local: None,
        })
    }

    /// The way in for clients in this process, whose connections are made in
    /// memory. They are served like all others once [`serve`](Self::serve) runs.
    #[cfg(any(test, feature = "testing"))]
    pub fn local(&mut self) -> crate::Local {
        self.local.get_or_insert_with(crate::local::local).0.clone()
    }

    /// Where to write down who changes something. By default, only in the log.
    pub fn set_audit(&mut self, audit: Audit) {
        self.guard.audit = audit;
    }

    /// Let people log in here. Whoever does that needs no certificate, and can do nothing
    /// else on the same connection.
    pub fn set_door(&mut self, door: Arc<dyn Door>) {
        self.guard.door = Some(door);
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Answer requests. Has to be called in a tokio runtime, and only returns if
    /// it cannot start. A service for metrics has only those among `routes`.
    pub async fn serve(self, routes: Routes) -> io::Result<()> {
        let routes = match self.guard.rules.only {
            Some(permission) => routes.only(permission),
            None => routes,
        };
        let mut clients = Clients::of(self.listener)?;
        let guard = Arc::new(self.guard);
        let router = routes.into_router(guard.clone());
        let connections = Connections::default();
        #[cfg(any(test, feature = "testing"))]
        if let Some((_, streams)) = self.local {
            tokio::spawn(streams.serve(router.clone(), guard.clone(), connections.clone()));
        }
        let mut accepted = 0;
        loop {
            let (stream, client) = clients.next().await;
            let slot = connections.admit(client.ip(), &guard.limits);
            // If this fails, a slow client only seems to be stuck earlier.
            let _ = SockRef::from(&stream).set_tcp_notsent_lowat(UNSENT);
            let (router, guard) = (router.clone(), guard.clone());
            tokio::spawn(async move {
                if let Err(e) = converse(stream, client, router, &guard, &slot).await {
                    tracing::debug!(%client, "connection ended: {e}");
                }
            });
            // Those that had to make room are closed by their own tasks. Without
            // this, new ones could come faster than the descriptors get free.
            accepted = (accepted + 1) % Self::ACCEPTED_AT_ONCE;
            if accepted == 0 {
                tokio::task::yield_now().await;
            }
        }
    }
}

/// How much of an answer waits in the system, and as much again as TLS. With megabytes, it
/// would not show for many seconds whether a slow client receives anything.
const UNSENT: u32 = 16 * 1024;

/// Those who connect to a port.
pub(crate) struct Clients {
    listener: TcpListener,
    /// When it was last said that nobody can be accepted.
    said: Option<Instant>,
}

impl Clients {
    /// How often that is said while it lasts, or comes and goes.
    const SAID_EVERY: Duration = Duration::from_secs(60);

    /// Has to be called in a tokio runtime.
    pub fn of(listener: std::net::TcpListener) -> io::Result<Self> {
        Ok(Self {
            listener: TcpListener::from_std(listener)?,
            said: None,
        })
    }

    pub async fn next(&mut self) -> (TcpStream, SocketAddr) {
        loop {
            let error = match self.listener.accept().await {
                Ok(accepted) => return accepted,
                Err(e) => e,
            };
            if self.said.is_none_or(|at| at.elapsed() >= Self::SAID_EVERY) {
                let addr = self.listener.local_addr().ok();
                tracing::warn!(?addr, "cannot accept connections, trying again: {error}");
                self.said = Some(Instant::now());
            }
            // It may be out of file descriptors.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

pub(crate) type Ended = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// Serve one connection.
async fn converse(
    stream: TcpStream,
    address: SocketAddr,
    router: Router,
    guard: &Guard,
    slot: &Slot,
) -> Ended {
    let requests = async {
        // Nobody needs a turn to wait for this.
        if begins_with_tls(&stream).await? {
            return over_tls(stream, address, router, guard, slot).await;
        }
        // Closing the connection would leave the client guessing.
        let answer = ask_for_tls(stream, guard.door.is_some());
        slot.in_turns(answer).await
    };
    while_allowed(requests, guard, slot).await
}

/// Serve a connection whose client begins with a TLS handshake.
pub(crate) async fn over_tls(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    address: SocketAddr,
    router: Router,
    guard: &Guard,
    slot: &Slot,
) -> Ended {
    let requests = async {
        let stream = match handshake(stream, guard).await {
            Ok((stream, None)) => stream,
            Ok((stream, Some(door))) => {
                slot.place.log_in();
                return door::converse(stream, address, door, &slot.place, &guard.limits).await;
            }
            Err((why, stream)) => {
                guard.audit.record_no_connection(address, &why);
                // The client has been told as well.
                let _ = hang_up(stream).await;
                return Err(why.into());
            }
        };
        let certificates = stream.get_ref().1.peer_certificates();
        let certificates: Certificates = certificates.unwrap_or_default().into();
        let user = certificates.first().and_then(|own| guard.tls.user(own));
        let client = guard.rules.client(address, certificates).of_user(user);
        let peer = Peer {
            client: client.into(),
            place: slot.place.clone(),
            service: guard.tls.clone(),
        };
        // If there is none, the answer to the request says so.
        peer.has_room(&guard.limits);
        answer(stream, router, peer, &guard.limits).await
    };
    slot.in_turns(requests).await
}

/// Serve a connection for as long as it may have its place: until somebody who
/// has not proven in time who that is has to go, or a new one needs the place.
/// Somebody who logs in has longer.
pub(crate) async fn while_allowed(
    requests: impl Future<Output = Ended>,
    guard: &Guard,
    slot: &Slot,
) -> Ended {
    let patience = async {
        let Limits {
            unproven, login, ..
        } = guard.limits;
        tokio::time::sleep(unproven).await;
        if slot.place.logs_in() {
            tokio::time::sleep(login.saturating_sub(unproven)).await;
        } else if slot.place.is_proven() {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        ended = requests => ended,
        _ = patience => Err("not authenticated in time".into()),
        _ = slot.lost() => Err("closed for a new one, as there are too many".into()),
    }
}

/// Agree on the keys of a connection. A client that wants to log in says so with its first
/// message, and gets no further than to the login. All others have to show a certificate.
async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    guard: &Guard,
) -> Result<(TlsStream<S>, Option<&dyn Door>), (io::Error, S)> {
    let Some(door) = guard.door.as_deref() else {
        let tls = TlsAcceptor::from(guard.tls.config());
        let stream = tls.accept(stream).into_fallible().await?;
        return Ok((stream, None));
    };
    let mut begin = LazyConfigAcceptor::new(Acceptor::default(), stream);
    let begin = match (&mut begin).await {
        Ok(begin) => begin,
        Err(why) => {
            let stream = begin.take_io();
            return Err((why, stream.expect("it is only taken if this works")));
        }
    };
    let protocols = begin.client_hello().alpn();
    let wants_login = protocols.is_some_and(|mut all| all.any(|p| p == LOGIN_PROTOCOL));
    let door = wants_login.then_some(door);
    let config = match door {
        Some(door) => door.config(),
        None => guard.tls.config(),
    };
    let stream = begin.into_stream(config).into_fallible().await?;
    Ok((stream, door))
}

/// The first byte of a TLS connection says that this is a handshake. No HTTP
/// method begins with it.
async fn begins_with_tls(stream: &TcpStream) -> io::Result<bool> {
    let mut first = [0];
    let n = stream.peek(&mut first).await?;
    Ok(n == 0 || first[0] == 22)
}

/// Tell a client why it gets nothing here, whatever it asks for. Nothing of the
/// request is kept.
async fn ask_for_tls(mut stream: TcpStream, has_door: bool) -> Ended {
    let command = match has_door {
        true => "netanvil-cli login",
        false => "netanvil-cli certs",
    };
    let error = format!(
        "this service only accepts TLS connections from clients with a certificate: use https and \
         a certificate from '{command}'"
    );
    let body = serde_json::to_string(&ApiResponse::error(error))?;
    let answer = format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(answer.as_bytes()).await?;
    Ok(hang_up(stream).await?)
}

/// Close a connection. If something was unread then, the client could lose what it
/// was told last.
pub(crate) async fn hang_up(mut stream: impl AsyncRead + AsyncWrite + Unpin) -> io::Result<()> {
    const PATIENCE: Duration = Duration::from_secs(5);
    stream.shutdown().await?;
    let mut unread = vec![0; 1024];
    let rest = async { while stream.read(&mut unread).await.is_ok_and(|n| n > 0) {} };
    let _ = tokio::time::timeout(PATIENCE, rest).await;
    Ok(())
}

async fn answer(
    mut stream: TlsStream<impl AsyncRead + AsyncWrite + Unpin>,
    router: Router,
    peer: Peer,
    limits: &Limits,
) -> Ended {
    let service = service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
        let mut request = request.map(Body::new);
        request.extensions_mut().insert(peer.clone());
        router.clone().oneshot(request)
    });
    stream.get_mut().1.set_buffer_limit(Some(UNSENT as usize));
    http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.unproven)
        .max_buf_size(Service::MAX_HEAD_BYTES)
        .serve_connection(TokioIo::new(stream), service)
        .await?;
    Ok(())
}
