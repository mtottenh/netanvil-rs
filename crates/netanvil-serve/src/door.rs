//! A way in for those who have no certificate yet.
//!
//! Whoever wants to log in says so with the first message of a connection, by the name
//! of a protocol. That decides about the whole connection: it has a TLS configuration of
//! its own, which asks for no certificate, and it leads to one function and nothing else.
//! No request can get from there to the routes of the service, as they are not a part of
//! it. All others need a certificate, whether there is a login or not.

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::{to_bytes, Body, Bytes, HttpBody};
use axum::http::{header, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use rustls::ProtocolVersion;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::server::TlsStream;

use crate::limits::{Limits, Place};
use crate::server::Ended;
use crate::{Refused, Service};

/// What a client calls the protocol in which it logs in (ALPN). No browser knows it, so no
/// web page can make one log in.
pub const LOGIN_PROTOCOL: &[u8] = b"netanvil-login/1";

/// Where its messages go.
pub const LOGIN_PATH: &str = "/login";

/// Takes the messages of those who want to log in at a service.
pub trait Door: Send + Sync {
    /// For such a connection. It has the certificate of the service, and asks for none.
    fn config(&self) -> Arc<rustls::ServerConfig>;

    /// Answer the only message of a connection. If the client hangs up, nobody waits for
    /// that any more.
    fn answer(
        &self,
        visit: Visit,
    ) -> Pin<Box<dyn Future<Output = Result<Answer, Refused>> + Send + '_>>;
}

/// What whoever wants to log in is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// In JSON.
    pub text: String,
    /// Who that is, once the login is over: the same as [`ServerTls::user`] knows from the
    /// certificate.
    ///
    /// [`ServerTls::user`]: crate::ServerTls::user
    pub user: Option<String>,
}

/// Somebody who wants to log in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Visit {
    pub client: SocketAddr,
    /// See [`connection`].
    pub connection: [u8; 32],
    pub message: Bytes,
}

/// What only the two ends of a connection know, and what is another value for each. A proof
/// that is made for it is of no use to anybody else, and nowhere else.
///
/// Both ends work it out for themselves from the keys of the connection. There is none
/// before TLS 1.3: there, two connections could have the same.
pub fn connection<T>(tls: &rustls::ConnectionCommon<T>) -> Result<[u8; 32], rustls::Error> {
    if tls.protocol_version() != Some(ProtocolVersion::TLSv1_3) {
        return Err(rustls::Error::General("a login needs TLS 1.3".into()));
    }
    tls.export_keying_material([0; 32], b"EXPORTER-netanvil-login", None)
}

/// Serve a connection on which somebody logs in. If that works, the service remembers from
/// where it was, so that the first request with the new certificate goes first as well.
pub(crate) async fn converse(
    stream: TlsStream<impl AsyncRead + AsyncWrite + Unpin>,
    client: SocketAddr,
    door: &dyn Door,
    place: &Place,
    limits: &Limits,
) -> Ended {
    let connection = connection(stream.get_ref().1)?;
    let answer = |request: hyper::Request<Incoming>| async move {
        let answer = match message(request).await {
            Ok(message) => {
                let visit = Visit {
                    client,
                    connection,
                    message,
                };
                door.answer(visit).await
            }
            Err(refused) => Err(refused),
        };
        let answer = answer.map(|Answer { text, user }| {
            if let Some(user) = user {
                place.remember(&user, limits);
            }
            ([(header::CONTENT_TYPE, "application/json")], text)
        });
        Ok::<Response, Infallible>(answer.into_response())
    };
    http1::Builder::new()
        .timer(TokioTimer::new())
        // Somebody may have to look for a passphrase first.
        .header_read_timeout(limits.login)
        .max_buf_size(Service::MAX_HEAD_BYTES)
        // The next message comes on another connection.
        .keep_alive(false)
        .serve_connection(TokioIo::new(stream), service_fn(answer))
        .await?;
    Ok(())
}

/// The message in a request. What is larger than any that makes sense is not read.
async fn message<B>(request: Request<B>) -> Result<Bytes, Refused>
where
    B: HttpBody<Data = Bytes> + Send + 'static,
    B::Error: Into<axum::BoxError>,
{
    if (request.method(), request.uri().path()) != (&Method::POST, LOGIN_PATH) {
        let error = format!("there is nothing here but POST {LOGIN_PATH}");
        return Err(Refused::not_found(error));
    }
    let most = Service::MAX_LOGIN_BYTES;
    let too_large = || {
        let error = format!("a message for a login has {most} bytes at most");
        Refused::new(StatusCode::PAYLOAD_TOO_LARGE, error)
    };
    let body = Body::new(request.into_body());
    if body.size_hint().lower() > most as u64 {
        return Err(too_large());
    }
    // It may not have said how large it is. An incomplete one needs no answer.
    to_bytes(body, most).await.map_err(|_| too_large())
}
