//! What happens to a request before its handler sees it.

use std::convert::Infallible;
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{FromRequestParts, Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::request::Parts;
use axum::http::uri::Authority;
use axum::http::{Extensions, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::access::{Caller, Rules};
use crate::answer::Refused;
use crate::limits::{Limits, Place};
use crate::Permission;

/// Largest accepted body. A test can contain a plugin.
pub const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

/// How much is received of a larger body, only to say that it is too large.
const MAX_DISCARDED_BYTES: usize = 2 * MAX_BODY_BYTES;

/// How long a client may pause while that is received.
const LONGEST_PAUSE: Duration = Duration::from_secs(1);

/// Memory that is taken for a body before any of it is there.
const FIRST_BYTES: usize = 64 * 1024;

/// What is known about a connection. Part of each of its requests.
#[derive(Clone)]
pub(crate) struct Peer {
    /// Who its client is.
    pub caller: Arc<Caller>,
    pub place: Place,
}

impl Peer {
    /// Whether there is room for this connection. Somebody who may do nothing here
    /// takes no place from others.
    pub fn has_room(&self, limits: &Limits) -> bool {
        self.caller.is_nobody() || self.place.prove(self.caller.comes_first(), limits)
    }
}

/// Whoever has sent a request, for a handler that says what else they can do. A route
/// does not need it for its own permission.
pub struct Client(Arc<Caller>);

impl Client {
    pub fn may(&self, permission: Permission) -> bool {
        self.0.may(permission)
    }
}

impl<S: Sync> FromRequestParts<S> for Client {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(Self(caller(&parts.extensions)))
    }
}

pub(crate) struct Guard {
    pub rules: Rules,
    /// Host names of web sites whose pages may use the service.
    pub allowed_hosts: Vec<String>,
    pub limits: Limits,
}

impl Guard {
    /// Refuse what a page from another web site can make a browser send. It would
    /// add the certificate by itself.
    fn check_browser(&self, request: &Request) -> Result<(), Refused> {
        let headers = request.headers();
        let host = host(request).ok_or_else(|| {
            Refused::new(
                StatusCode::BAD_REQUEST,
                "exactly one valid Host is required",
            )
        })?;
        for origin in headers.get_all(header::ORIGIN) {
            let origin = origin.to_str().ok().and_then(|o| o.split_once("://"));
            let origin = origin.and_then(|(_, o)| o.parse::<Authority>().ok());
            let own = origin.is_some_and(|o| o == host || self.is_allowed(o.host()));
            if !own {
                return Err(Refused::new(
                    StatusCode::FORBIDDEN,
                    "requests from other web sites are refused",
                ));
            }
        }
        if has_body(request) && !is_json(headers) {
            return Err(Refused::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "the body has to be JSON, with \"Content-Type: application/json\"",
            ));
        }
        Ok(())
    }

    fn is_allowed(&self, host: &str) -> bool {
        let allowed = &self.allowed_hosts;
        allowed.iter().any(|name| name.eq_ignore_ascii_case(host))
    }

    /// The answer to somebody without the permission. What it `needed` is unknown
    /// if nothing is there.
    fn deny(&self, request: &Request, needed: Option<Permission>) -> Response {
        let why = self.rules.refusal(&caller(request.extensions()), needed);
        tracing::debug!(path = request.uri().path(), "refused: {why}");
        refuse(Refused::new(StatusCode::FORBIDDEN, why))
    }
}

fn refuse(refused: Refused) -> Response {
    let mut response = refused.into_response();
    // The rest of the request has not been read.
    let close = HeaderValue::from_static("close");
    response.headers_mut().insert(header::CONNECTION, close);
    response
}

/// By which name the client addresses the service.
fn host(request: &Request) -> Option<Authority> {
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let host: Authority = hosts.next()?.to_str().ok()?.parse().ok()?;
    let same = request.uri().authority().is_none_or(|a| *a == host);
    (hosts.next().is_none() && same && !host.as_str().contains('@')).then_some(host)
}

fn is_read_only(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD)
}

fn has_body(request: &Request) -> bool {
    let headers = request.headers();
    let length = headers.get(header::CONTENT_LENGTH);
    headers.contains_key(header::TRANSFER_ENCODING)
        || headers.contains_key(header::CONTENT_TYPE)
        || length.is_some_and(|length| length != "0")
}

fn is_json(headers: &HeaderMap) -> bool {
    let mut types = headers.get_all(header::CONTENT_TYPE).iter();
    let content_type = types.next().and_then(|t| t.to_str().ok()).unwrap_or("");
    let essence = content_type.split(';').next().unwrap_or("").trim();
    types.next().is_none() && essence.eq_ignore_ascii_case("application/json")
}

/// First of all: whether a request comes from where it seems to come from, and
/// whether there is room for its connection.
pub(crate) async fn admit(
    State(guard): State<Arc<Guard>>,
    request: Request,
    next: Next,
) -> Response {
    if let Err(e) = guard.check_browser(&request) {
        return refuse(e);
    }
    let peer = request.extensions().get::<Peer>();
    if peer.is_some_and(|peer| !peer.has_room(&guard.limits)) {
        return refuse(Refused::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many connections: close some that are not used, or try again later",
        ));
    }
    let mut response = next.run(request).await;
    if response.status() == StatusCode::FORBIDDEN {
        // The router adds the methods that a path has, whoever asks for another one.
        response.headers_mut().remove(header::ALLOW);
    }
    response
}

/// Who has sent it. Nobody, unless somebody has looked at the certificate.
fn caller(extensions: &Extensions) -> Arc<Caller> {
    let peer = extensions.get::<Peer>();
    peer.map(|peer| peer.caller.clone()).unwrap_or_default()
}

/// Let only those pass who have the permission.
pub(crate) async fn require(
    State((guard, needed)): State<(Arc<Guard>, Permission)>,
    request: Request,
    next: Next,
) -> Response {
    if !caller(request.extensions()).may(needed) {
        return guard.deny(&request, Some(needed));
    }
    if is_read_only(request.method()) {
        return next.run(request).await;
    }
    match read_body(request, &guard.limits).await {
        Ok(request) => next.run(request).await,
        Err(e) => refuse(e),
    }
}

/// Say that something is not there. Whoever may do nothing is refused as anywhere
/// else.
pub(crate) async fn absent(guard: Arc<Guard>, request: Request, answer: Refused) -> Response {
    let caller = caller(request.extensions());
    if caller.is_nobody() {
        return guard.deny(&request, None);
    }
    if is_read_only(request.method()) {
        return answer.into_response();
    }
    // Whoever can only look has no reason to send anything.
    if !caller.can_change() {
        return refuse(answer);
    }
    match read_body(request, &guard.limits).await {
        Ok(_) => answer.into_response(),
        Err(e) => refuse(e),
    }
}

/// Receive the whole body, so that handlers never wait for a client.
async fn read_body(request: Request, limits: &Limits) -> Result<Request, Refused> {
    let too_large = || {
        let message = format!("the body is larger than {MAX_BODY_BYTES} bytes");
        Refused::new(StatusCode::PAYLOAD_TOO_LARGE, message)
    };
    let (parts, mut body) = request.into_parts();
    let length = parts.headers.get(header::CONTENT_LENGTH);
    let length = length.and_then(|l| l.to_str().ok()?.parse::<usize>().ok());
    if length.is_some_and(|length| length > MAX_BODY_BYTES) {
        // A client that asks first has sent nothing yet.
        if !parts.headers.get(header::EXPECT).is_some_and(is_continue) {
            discard(body, limits.body).await;
        }
        return Err(too_large());
    }
    let receive = async {
        let mut received = Vec::with_capacity(length.unwrap_or(0).min(FIRST_BYTES));
        while let Some(data) = next_data(&mut body).await {
            let data = data.map_err(|e| {
                let message = format!("the body is incomplete: {e}");
                Some(Refused::new(StatusCode::BAD_REQUEST, message))
            })?;
            if received.len() + data.len() > MAX_BODY_BYTES {
                return Err(None);
            }
            received.extend_from_slice(&data);
        }
        Ok(received)
    };
    match tokio::time::timeout(limits.body, receive).await {
        Ok(Ok(received)) => Ok(Request::from_parts(parts, Body::from(received))),
        Ok(Err(Some(refused))) => Err(refused),
        Ok(Err(None)) => {
            discard(body, limits.body).await;
            Err(too_large())
        }
        Err(_) => Err(Refused::new(
            StatusCode::REQUEST_TIMEOUT,
            "the body took too long",
        )),
    }
}

fn is_continue(expect: &HeaderValue) -> bool {
    expect.as_bytes().eq_ignore_ascii_case(b"100-continue")
}

async fn next_data(body: &mut Body) -> Option<Result<Bytes, axum::Error>> {
    loop {
        let frame = poll_fn(|cx| HttpBody::poll_frame(Pin::new(&mut *body), cx)).await?;
        match frame.map(|frame| frame.into_data()) {
            Ok(Ok(data)) => return Some(Ok(data)),
            // Trailers.
            Ok(Err(_)) => {}
            Err(e) => return Some(Err(e)),
        }
    }
}

/// Receive the rest of a body that is refused. Many clients only look at the
/// answer when they have sent everything, and if the connection is closed before,
/// they lose it. Gives up on one that takes too long, sends too much or pauses.
async fn discard(mut body: Body, patience: Duration) {
    let all = async {
        let mut left = MAX_DISCARDED_BYTES;
        while let Ok(Some(Ok(data))) =
            tokio::time::timeout(LONGEST_PAUSE, next_data(&mut body)).await
        {
            left = left.saturating_sub(data.len());
            if left == 0 {
                return;
            }
        }
    };
    let _ = tokio::time::timeout(patience, all).await;
}

/// Keep the scripts of a page away from the service that it describes.
pub(crate) async fn sandbox(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox allow-scripts allow-popups"),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}
