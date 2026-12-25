//! Accepting connections.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::DefaultBodyLimit;
use axum::handler::Handler;
use axum::http::{Method, StatusCode};
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::Html;
use axum::routing::{get, on, MethodFilter, MethodRouter};
use axum::{Json, Router};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tower::{Layer, ServiceExt};

use crate::access::{listen, Rules};
use crate::answer::{ApiResponse, Refused};
use crate::guard::{absent, admit, require, sandbox, Guard, Peer};
use crate::limits::{Connections, Limits, Slot};
use crate::{Access, Audit, Permission, Port};

/// What a service answers to, and which permission a client needs for it. `S` is
/// the state of the handlers.
///
/// A route can only be added with a permission:
///
/// ```
/// use axum::http::Method;
/// use netanvil_serve::{Permission, Routes};
///
/// async fn see() -> &'static str {
///     "a test"
/// }
///
/// Routes::<()>::default().add(Permission::ReadTests, Method::GET, "/see", see);
/// ```
///
/// Without the permission, the same does not compile:
///
/// ```compile_fail,E0061
/// use axum::http::Method;
/// use netanvil_serve::{Permission, Routes};
///
/// async fn see() -> &'static str {
///     "a test"
/// }
///
/// Routes::<()>::default().add(Method::GET, "/see", see);
/// ```
pub struct Routes<S = ()>(Vec<(Route, MethodRouter<S>)>);

/// One entry of [`Routes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub method: Method,
    pub path: &'static str,
    pub permission: Permission,
}

impl<S> Default for Routes<S> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<S: Clone + Send + Sync + 'static> Routes<S> {
    /// Let clients with this permission use `method` on `path`. `HEAD` comes with
    /// `GET`.
    ///
    /// Panics if there is such a route, if axum does not know the method, and if a
    /// permission that is only for looking at something would change something.
    pub fn add<T: 'static>(
        self,
        permission: Permission,
        method: Method,
        path: &'static str,
        handler: impl Handler<T, S>,
    ) -> Self {
        assert!(
            method == Method::GET || !permission.only_reads(),
            "{permission:?} is not enough for {method} {path}"
        );
        let filter = MethodFilter::try_from(method.clone()).expect("a usual method");
        self.push(method, path, permission, on(filter, handler))
    }

    /// `GET /health`. It says that somebody answers, and no more.
    pub fn health(self) -> Self {
        let healthy = || std::future::ready(Json(ApiResponse::success()));
        self.add(Permission::ReadMetrics, Method::GET, "/health", healthy)
    }

    /// `GET /docs`, an HTML page about the service. Its scripts come from elsewhere,
    /// so they cannot use the service.
    pub fn docs(self, html: String) -> Self {
        let show = move || std::future::ready(Html(html.clone()));
        let page = get(show).layer(from_fn(sandbox));
        self.push(Method::GET, "/docs", Permission::ReadTests, page)
    }

    fn push(
        mut self,
        method: Method,
        path: &'static str,
        permission: Permission,
        handler: MethodRouter<S>,
    ) -> Self {
        let is_same = |(r, _): &(Route, _)| r.method == method && r.path == path;
        assert!(!self.0.iter().any(is_same), "{method} {path} exists");
        let route = Route {
            method,
            path,
            permission,
        };
        self.0.push((route, handler));
        self
    }

    /// Everything that was added.
    pub fn list(&self) -> Vec<Route> {
        self.0.iter().map(|(route, _)| route.clone()).collect()
    }

    /// Without everything that needs another permission.
    fn only(mut self, permission: Permission) -> Self {
        self.0.retain(|(route, _)| route.permission == permission);
        self
    }

    pub fn with_state(self, state: S) -> Routes {
        let with_state = |(route, handler): (_, MethodRouter<S>)| {
            let handler = handler.with_state(state.clone());
            (route, handler)
        };
        Routes(self.0.into_iter().map(with_state).collect())
    }
}

impl Routes {
    pub(crate) fn into_router(self, guard: Arc<Guard>) -> Router {
        let mut router = Router::new();
        for (route, handler) in self.0 {
            let needed = (guard.clone(), route.permission);
            let handler = handler.route_layer(from_fn_with_state(needed, require));
            router = router.route(route.path, handler);
        }
        let absent = |status, error: &'static str| {
            let guard = guard.clone();
            move |request| absent(guard.clone(), request, Refused::new(status, error))
        };
        let router = router
            .method_not_allowed_fallback(absent(
                StatusCode::METHOD_NOT_ALLOWED,
                "this path does not have this method",
            ))
            .fallback(absent(StatusCode::NOT_FOUND, "not found"))
            // The guard has its own limit.
            .layer(DefaultBodyLimit::disable());
        // Around the whole router, which has the last word about some headers. Its own
        // method `layer` would only be around each route.
        let admit = from_fn_with_state(guard, admit);
        Router::new().fallback_service(admit.layer(router))
    }
}

/// A service that listens. It talks to nobody without a certificate.
pub struct Service {
    listener: std::net::TcpListener,
    pub(crate) guard: Guard,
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

    /// Connections of all others, if the process may open enough files. They do not
    /// take places from those who have proven it.
    pub const MAX_UNPROVEN_CONNECTIONS: usize = 4096;

    /// How long a connection lasts without a certificate that counts here, and how
    /// long the head of a request may take in any case.
    pub const PROOF_TIMEOUT: Duration = Duration::from_secs(30);

    /// How long the body of a request may take.
    pub const BODY_TIMEOUT: Duration = Duration::from_secs(60);

    /// Enough for the head of a usual request. Limits what a client can make the
    /// service keep in memory.
    pub const MAX_HEAD_BYTES: usize = 16 * 1024;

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
            },
        })
    }

    /// Where to write down who changes something. By default, only in the log.
    pub fn set_audit(&mut self, audit: Audit) {
        self.guard.audit = audit;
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
        let listener = TcpListener::from_std(self.listener)?;
        let guard = Arc::new(self.guard);
        let router = routes.into_router(guard.clone());
        let connections = Connections::default();
        loop {
            let (stream, client) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    tracing::warn!("cannot accept a connection: {e}");
                    // It may be out of file descriptors.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let slot = connections.admit(client.ip(), &guard.limits);
            let (router, guard) = (router.clone(), guard.clone());
            tokio::spawn(async move {
                if let Err(e) = converse(stream, client, router, &guard, &slot).await {
                    tracing::debug!(%client, "connection ended: {e}");
                }
            });
            // Those that had to make room are closed by their own tasks. Without
            // this, new ones could come faster than the descriptors get free.
            tokio::task::yield_now().await;
        }
    }
}

type Ended = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// Serve one connection.
async fn converse(
    stream: TcpStream,
    address: SocketAddr,
    router: Router,
    guard: &Guard,
    slot: &Slot,
) -> Ended {
    let requests = async {
        if !begins_with_tls(&stream).await? {
            // Closing the connection would leave the client guessing.
            return ask_for_tls(stream).await;
        }
        let tls = TlsAcceptor::from(guard.tls.config());
        let stream = match tls.accept(stream).into_fallible().await {
            Ok(stream) => stream,
            Err((why, stream)) => {
                guard.audit.record_no_connection(address, &why);
                // The client has been told as well.
                let _ = hang_up(stream).await;
                return Err(why.into());
            }
        };
        let certificates = stream.get_ref().1.peer_certificates();
        let certificates = certificates.unwrap_or_default().to_vec();
        let peer = Peer {
            client: guard.rules.client(address, certificates).into(),
            place: slot.place.clone(),
            service: guard.tls.clone(),
        };
        // If there is none, the answer to the request says so.
        peer.has_room(&guard.limits);
        answer(stream, router, peer, &guard.limits).await
    };
    let patience = async {
        tokio::time::sleep(guard.limits.unproven).await;
        if slot.place.is_proven() {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        ended = requests => ended,
        _ = patience => Err("not authenticated in time".into()),
        _ = slot.lost() => Err("closed for a new one, as there are too many".into()),
    }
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
async fn ask_for_tls(mut stream: TcpStream) -> Ended {
    let error = "this service only accepts TLS connections from clients with a certificate: use \
                 https and a certificate from 'netanvil-cli certs'";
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
pub(crate) async fn hang_up(mut stream: TcpStream) -> io::Result<()> {
    const PATIENCE: Duration = Duration::from_secs(5);
    stream.shutdown().await?;
    let mut unread = vec![0; 1024];
    let rest = async { while stream.read(&mut unread).await.is_ok_and(|n| n > 0) {} };
    let _ = tokio::time::timeout(PATIENCE, rest).await;
    Ok(())
}

async fn answer(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    router: Router,
    peer: Peer,
    limits: &Limits,
) -> Ended {
    let service = service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
        let mut request = request.map(Body::new);
        request.extensions_mut().insert(peer.clone());
        router.clone().oneshot(request)
    });
    http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.unproven)
        .max_buf_size(Service::MAX_HEAD_BYTES)
        .serve_connection(TokioIo::new(stream), service)
        .await?;
    Ok(())
}
