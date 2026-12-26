//! Clients of a service that are in its process, for tests.
//!
//! Their connections are made in memory. Everything else is as for a client on
//! the network: the TLS handshake with the certificates of both sides, the
//! limits for connections, HTTP, and the checks of each request. So a test can
//! use a service on a runtime whose clock is paused, where nothing may wait for
//! the kernel: the clock would move on while a request is on its way.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::uri::{PathAndQuery, Uri};
use axum::http::{header, HeaderValue, Request, Response};
use axum::Router;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use tokio::io::DuplexStream;
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;

use crate::guard::Guard;
use crate::limits::Connections;
use crate::server::{over_tls, while_allowed};

/// How much either end of a connection can send before the other one reads.
const BUFFER_BYTES: usize = 64 * 1024;

/// The way into a [`Service`](crate::Service) for clients in its process, from
/// [`Service::local`](crate::Service::local).
#[derive(Clone)]
pub struct Local {
    connections: mpsc::UnboundedSender<DuplexStream>,
}

/// The certificate that a service has shown on the connection of an answer, as
/// DER. An answer of [`Local::request`] has it among its extensions, so that a
/// client can see who has answered, as it can over the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownCertificate(pub Vec<u8>);

/// The ends of the connections of a [`Local`] that the service has.
pub(crate) struct Streams(mpsc::UnboundedReceiver<DuplexStream>);

pub(crate) fn local() -> (Local, Streams) {
    let (connections, streams) = mpsc::unbounded_channel();
    (Local { connections }, Streams(streams))
}

impl Streams {
    /// Serve these connections like those that come over the network, with
    /// which they share the places.
    pub async fn serve(mut self, router: Router, guard: Arc<Guard>, connections: Connections) {
        // Where a client on the same machine would come from.
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        while let Some(stream) = self.0.recv().await {
            let slot = connections.admit(address.ip(), &guard.limits);
            let (router, guard) = (router.clone(), guard.clone());
            tokio::spawn(async move {
                let logs_in = AtomicBool::new(false);
                let requests = over_tls(stream, address, router, &guard, &slot, &logs_in);
                if let Err(e) = while_allowed(requests, &guard, &slot, &logs_in).await {
                    tracing::debug!("connection in memory ended: {e}");
                }
            });
        }
    }
}

fn invalid(why: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, why)
}

impl Local {
    /// Send a request over a connection of its own, and wait for the whole
    /// answer. `tls` has the certificate of the client. The URI names the
    /// service as the client knows it: its host is what the certificate of the
    /// service has to be for, and what the request says it is for.
    ///
    /// Fails like a request over the network: if one side does not accept the
    /// certificate of the other, or the service closes the connection. The
    /// answer has the [`ShownCertificate`] of the service.
    pub async fn request(
        &self,
        tls: Arc<ClientConfig>,
        mut request: Request<Body>,
    ) -> io::Result<Response<Bytes>> {
        let uri = std::mem::take(request.uri_mut());
        let authority = uri.authority().ok_or_else(|| invalid("no host"))?;
        let name = ServerName::try_from(authority.host().to_owned()).map_err(invalid)?;
        if !request.headers().contains_key(header::HOST) {
            let host = HeaderValue::from_str(authority.as_str()).map_err(invalid)?;
            request.headers_mut().insert(header::HOST, host);
        }
        // What a client sends that has a connection to the service.
        let path = uri.path_and_query().cloned();
        *request.uri_mut() = Uri::from(path.unwrap_or(PathAndQuery::from_static("/")));

        let (ours, theirs) = tokio::io::duplex(BUFFER_BYTES);
        let refused = |_| io::Error::new(io::ErrorKind::ConnectionRefused, "nothing serves");
        self.connections.send(theirs).map_err(refused)?;
        let stream = TlsConnector::from(tls).connect(name, ours).await?;
        let shown = stream.get_ref().1.peer_certificates();
        let shown = shown.and_then(|chain| Some(ShownCertificate(chain.first()?.to_vec())));
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(io::Error::other)?;
        let exchange = async {
            let answer = sender.send_request(request);
            let (mut head, body) = answer.await.map_err(io::Error::other)?.into_parts();
            let body = axum::body::to_bytes(Body::new(body), usize::MAX);
            let body = body.await.map_err(io::Error::other)?;
            if let Some(shown) = shown {
                head.extensions.insert(shown);
            }
            Ok(Response::from_parts(head, body))
        };
        let (mut exchange, mut connection) = (std::pin::pin!(exchange), std::pin::pin!(connection));
        let ended = tokio::select! {
            biased;
            answer = &mut exchange => return answer,
            ended = &mut connection => ended,
        };
        // What had arrived when the connection ended is all that there is. A
        // service that closes it after its answer has not failed to answer.
        match (exchange.await, ended) {
            (Ok(answer), _) => Ok(answer),
            (Err(_), Err(why)) => Err(io::Error::other(why)),
            (Err(why), Ok(())) => Err(why),
        }
    }
}
