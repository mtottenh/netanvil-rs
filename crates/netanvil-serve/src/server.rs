//! Accepting connections.

use std::io;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::DefaultBodyLimit;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::Router;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite};
use tower::ServiceExt;

use crate::guard::{identify, require, sandbox, Guard, Peer};
use crate::limits::{Connections, Limits};
use crate::{identity, listen_for_metrics, Access, Role, Token};

/// The routes of a service by the role that they need.
#[derive(Default)]
pub struct Routes {
    /// For everybody.
    pub public: Router,
    /// Documentation, also for everybody. Its scripts come from elsewhere, so
    /// they cannot use the service.
    pub pages: Router,
    pub metrics: Router,
    /// For everything else, including the fallback.
    pub control: Router,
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
    /// it cannot start.
    pub async fn serve(self, routes: Routes) -> io::Result<()> {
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
            let Some(slot) = connections.admit(client.ip(), &guard.limits) else {
                tracing::debug!(%client, "too many connections");
                continue;
            };
            let (router, guard) = (router.clone(), guard.clone());
            tokio::spawn(async move {
                let _slot = slot;
                if let Err(e) = converse(stream, router, &guard).await {
                    tracing::debug!(%client, "connection ended: {e}");
                }
            });
        }
    }
}

type Ended = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// Serve one connection.
async fn converse(stream: tokio::net::TcpStream, router: Router, guard: &Guard) -> Ended {
    let mut peer = Peer::default();
    let proven = peer.proven.clone();
    let requests = async {
        match &guard.access.tls {
            Some(config) => {
                let acceptor = tokio_rustls::TlsAcceptor::from(config.clone());
                let stream = acceptor.accept(stream).await?;
                peer.sans = Arc::new(identity::sans(stream.get_ref().1));
                answer(stream, router, peer, &guard.limits).await
            }
            None => answer(stream, router, peer, &guard.limits).await,
        }
    };
    let patience = async {
        tokio::time::sleep(guard.limits.unproven).await;
        if proven.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        ended = requests => ended,
        _ = patience => Err("not authenticated in time".into()),
    }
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
        .serve_connection(TokioIo::new(stream), service)
        .await?;
    Ok(())
}
