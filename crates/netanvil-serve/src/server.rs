//! Accepting connections.

use std::io;
use std::net::{SocketAddr, TcpListener};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::DefaultBodyLimit;
use axum::handler::Handler;
use axum::http::{Method, StatusCode};
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::Html;
use axum::routing::{get, on, MethodFilter};
use axum::Router;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite};
use tower::ServiceExt;

use crate::guard::{identify, require, sandbox, Guard, Peer};
use crate::limits::{Connections, Limits, Slot};
use crate::{identity, listen_for_metrics, Access, Role, Token};

/// What a service answers to, and which role a client needs for it.
///
/// Routes can only be added with their role, which makes [`list`](Self::list)
/// complete. `S` is the state of the handlers.
pub struct Routes<S = ()> {
    /// For everybody.
    public: Router<S>,
    /// Documentation, also for everybody. Its scripts come from elsewhere, so
    /// they cannot use the service.
    pages: Router<S>,
    metrics: Router<S>,
    /// For everything else, including the fallback.
    control: Router<S>,
    list: Vec<Route>,
}

/// One entry of [`Routes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub method: Method,
    pub path: &'static str,
    pub role: Role,
}

impl<S: Clone + Send + Sync + 'static> Default for Routes<S> {
    fn default() -> Self {
        Self {
            public: Router::new(),
            pages: Router::new(),
            metrics: Router::new(),
            control: Router::new(),
            list: Vec::new(),
        }
    }
}

impl<S: Clone + Send + Sync + 'static> Routes<S> {
    /// Let clients with `role` use `method` on `path`. `HEAD` comes with `GET`.
    ///
    /// Panics if there is such a route, or if axum does not know the method.
    pub fn add<T: 'static>(
        mut self,
        role: Role,
        method: Method,
        path: &'static str,
        handler: impl Handler<T, S>,
    ) -> Self {
        let filter = MethodFilter::try_from(method.clone()).expect("a usual method");
        let router = match role {
            Role::Nobody => &mut self.public,
            Role::Metrics => &mut self.metrics,
            Role::Control => &mut self.control,
        };
        *router = std::mem::take(router).route(path, on(filter, handler));
        self.list.push(Route { method, path, role });
        self
    }

    /// An HTML page for everybody.
    pub fn page(mut self, path: &'static str, html: String) -> Self {
        let show = move || std::future::ready(Html(html.clone()));
        self.pages = self.pages.route(path, get(show));
        self.list.push(Route {
            method: Method::GET,
            path,
            role: Role::Nobody,
        });
        self
    }

    /// The answer to everything else, for clients with the control role.
    pub fn fallback<T: 'static>(mut self, handler: impl Handler<T, S>) -> Self {
        self.control = self.control.fallback(handler);
        self
    }

    /// Everything that was added.
    pub fn list(&self) -> &[Route] {
        &self.list
    }

    /// Without what needs another role than that for metrics.
    fn only_metrics(self) -> Self {
        let mut list = self.list;
        list.retain(|route| route.role == Role::Metrics);
        Self {
            metrics: self.metrics,
            list,
            ..Default::default()
        }
    }

    pub fn with_state(self, state: S) -> Routes {
        Routes {
            public: self.public.with_state(state.clone()),
            pages: self.pages.with_state(state.clone()),
            metrics: self.metrics.with_state(state.clone()),
            control: self.control.with_state(state),
            list: self.list,
        }
    }
}

impl Routes {
    fn into_router(self, guard: Arc<Guard>) -> Router {
        let needs = |role| from_fn_with_state((guard.clone(), role), require);
        self.control
            // The guard has its own limit.
            .layer(DefaultBodyLimit::disable())
            .layer(needs(Role::Control))
            .merge(self.metrics.layer(needs(Role::Metrics)))
            .merge(self.pages.layer(from_fn(sandbox)))
            .merge(self.public)
            .layer(from_fn_with_state(guard.clone(), identify))
    }
}

/// A service that listens.
pub struct Service {
    listener: TcpListener,
    pub(crate) guard: Guard,
}

impl Service {
    /// See [`Access::listen`].
    pub fn bind(address: &str, access: Access) -> io::Result<Self> {
        Ok(Self {
            listener: access.listen(address)?,
            guard: Guard::new(access, Limits::default(), false),
        })
    }

    /// A service that has nothing but metrics, which clients can read without
    /// credentials if there is no token.
    pub fn bind_metrics(address: &str, token: Option<Token>) -> io::Result<Self> {
        let access = Access {
            metrics_token: token.clone(),
            token,
            ..Default::default()
        };
        Ok(Self {
            listener: listen_for_metrics(address)?,
            guard: Guard::new(access, Limits::default(), true),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Answer requests. Has to be called in a tokio runtime, and only returns if
    /// it cannot start. A service for metrics has only those among `routes`.
    pub async fn serve(self, routes: Routes) -> io::Result<()> {
        let routes = match self.guard.only_metrics {
            true => routes.only_metrics(),
            false => routes,
        };
        lengthen_queue(&self.listener)?;
        let listener = tokio::net::TcpListener::from_std(self.listener)?;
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
                if let Err(e) = converse(stream, router, &guard, &slot).await {
                    tracing::debug!(%client, "connection ended: {e}");
                }
            });
            // Those that had to make room are closed by their own tasks. Without
            // this, new ones could come faster than the descriptors get free.
            tokio::task::yield_now().await;
        }
    }
}

/// The standard library lets only 128 connections wait until they are accepted.
/// The system drops all others, and their clients only try again after a second.
fn lengthen_queue(listener: &TcpListener) -> io::Result<()> {
    // SAFETY: the descriptor is open. For a socket that listens already, this
    // changes nothing but the length of the queue.
    match unsafe { libc::listen(listener.as_raw_fd(), 4096) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

type Ended = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// Enough for the head of any request. Limits what a client without credentials
/// can make the service keep in memory.
const READ_BUFFER_BYTES: usize = 64 * 1024;

/// Serve one connection.
async fn converse(
    stream: tokio::net::TcpStream,
    router: Router,
    guard: &Guard,
    slot: &Slot,
) -> Ended {
    let mut peer = Peer {
        place: Some(slot.place.clone()),
        ..Default::default()
    };
    let requests = async {
        match &guard.access.tls {
            Some(_) if !begins_with_tls(&stream).await? => {
                // Closing the connection would leave the client guessing.
                let router = Router::new().fallback(|| async { needs_tls() });
                answer(stream, router, peer, &guard.limits).await
            }
            Some(config) => {
                let acceptor = tokio_rustls::TlsAcceptor::from(config.clone());
                let stream = acceptor.accept(stream).await?;
                peer.sans = Arc::new(identity::sans(stream.get_ref().1));
                let role = guard.access.role(&peer.sans, None);
                if role > Role::Nobody {
                    // If there is no room, the answer to the request says so.
                    slot.place.prove(role, &guard.limits);
                }
                answer(stream, router, peer, &guard.limits).await
            }
            None => answer(stream, router, peer, &guard.limits).await,
        }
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
async fn begins_with_tls(stream: &tokio::net::TcpStream) -> io::Result<bool> {
    let mut first = [0];
    let n = stream.peek(&mut first).await?;
    Ok(n == 0 || first[0] == 22)
}

fn needs_tls() -> impl axum::response::IntoResponse {
    let error = "this service only accepts TLS connections: use https and a client certificate \
                 (a leader needs --tls-ca, --tls-cert and --tls-key)";
    let close = [(axum::http::header::CONNECTION, "close")];
    let body = axum::Json(serde_json::json!({"ok": false, "error": error}));
    (StatusCode::BAD_REQUEST, close, body)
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
        .max_buf_size(READ_BUFFER_BYTES)
        .serve_connection(TokioIo::new(stream), service)
        .await?;
    Ok(())
}
