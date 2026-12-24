//! What happens to a request before its handler sees it.

use std::error::Error;
use std::net::IpAddr;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::uri::Authority;
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::identity::San;
use crate::limits::{Limits, Place};
use crate::{Access, Role};

/// Largest accepted body. A test can contain a plugin.
pub const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

/// What is known about a connection. Part of each of its requests.
#[derive(Clone, Default)]
pub(crate) struct Peer {
    /// Names in the client's certificate.
    pub sans: Arc<Vec<San>>,
    /// Proven by a certificate or a request that gives it a role, or on a service
    /// that everybody may control.
    pub place: Option<Place>,
}

pub(crate) struct Guard {
    pub access: Access,
    pub limits: Limits,
    /// Whether clients can only read metrics, so that it does not matter who
    /// they are and how they found the service.
    pub only_metrics: bool,
    /// The names of this machine.
    names: Vec<String>,
}

impl Guard {
    pub fn new(access: Access, limits: Limits, only_metrics: bool) -> Self {
        let own = hostname::get()
            .ok()
            .and_then(|name| name.into_string().ok());
        let mut names = access.allowed_hosts.clone();
        names.extend(own);
        names.push("localhost".into());
        for name in &mut names {
            name.make_ascii_lowercase();
        }
        Self {
            access,
            limits,
            only_metrics,
            names,
        }
    }

    /// Whether somebody who means this service would call it that.
    fn knows(&self, authority: &Authority) -> bool {
        let host = authority.host().trim_matches(['[', ']']);
        // No name was looked up, so nobody can have lied about it.
        host.parse::<IpAddr>().is_ok() || self.is_named(host)
    }

    fn is_named(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.');
        self.names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(host))
    }

    /// Refuse what a page from another web site can make a browser send.
    fn check_browser(&self, request: &Request) -> Result<(), Refusal> {
        let headers = request.headers();
        let host = host(request).ok_or_else(|| {
            refusal(
                StatusCode::BAD_REQUEST,
                "exactly one valid Host is required",
            )
        })?;
        if !self.access.is_protected() && !self.only_metrics && !self.knows(&host) {
            let host = host.host();
            return Err(refusal(
                StatusCode::FORBIDDEN,
                format!("unknown host name {host:?}: use the IP address, or --allowed-host {host}"),
            ));
        }
        if self.is_open_only_here() {
            // Everybody who can reach the proxy would seem to be on this machine.
            if let Some(name) = headers.keys().find(|name| is_from_proxy(name)) {
                return Err(refusal(
                    StatusCode::FORBIDDEN,
                    format!(
                        "the header {name} says that this request came through a proxy, but \
                         without a token or certificates only programs on this machine may use \
                         this service"
                    ),
                ));
            }
        }
        for origin in headers.get_all(header::ORIGIN) {
            let origin = origin.to_str().ok().and_then(|o| o.split_once("://"));
            let origin = origin.and_then(|(_, o)| o.parse::<Authority>().ok());
            let own = origin.is_some_and(|o| o == host || self.is_allowed(o.host()));
            if !own {
                return Err(refusal(
                    StatusCode::FORBIDDEN,
                    "requests from other web sites are refused",
                ));
            }
        }
        if has_body(request) && !is_json(headers) {
            return Err(refusal(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "the body has to be JSON, with \"Content-Type: application/json\"",
            ));
        }
        Ok(())
    }

    /// Whether nothing but its address protects this service.
    fn is_open_only_here(&self) -> bool {
        let anybody = self.access.allow_unauthenticated_remote_control;
        !self.access.is_protected() && !self.only_metrics && !anybody
    }

    fn is_allowed(&self, host: &str) -> bool {
        let allowed = &self.access.allowed_hosts;
        allowed.iter().any(|name| name.eq_ignore_ascii_case(host))
    }
}

type Refusal = (StatusCode, String);

fn refusal(status: StatusCode, message: impl Into<String>) -> Refusal {
    (status, message.into())
}

fn refuse((status, message): Refusal) -> Response {
    let body = Json(serde_json::json!({ "ok": false, "error": message }));
    let mut response = (status, body).into_response();
    // The rest of the request has not been read.
    let headers = response.headers_mut();
    headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
    if status == StatusCode::METHOD_NOT_ALLOWED {
        headers.insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
    }
    if status == StatusCode::UNAUTHORIZED {
        let scheme = HeaderValue::from_static("Bearer");
        headers.insert(header::WWW_AUTHENTICATE, scheme);
    }
    response
}

/// By which name the client addresses the service.
fn host(request: &Request) -> Option<Authority> {
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let host: Authority = hosts.next()?.to_str().ok()?.parse().ok()?;
    let same = request.uri().authority().is_none_or(|a| *a == host);
    (hosts.next().is_none() && same && !host.as_str().contains('@')).then_some(host)
}

/// Whether proxies add this header.
fn is_from_proxy(name: &HeaderName) -> bool {
    let name = name.as_str();
    matches!(name, "forwarded" | "via" | "x-real-ip") || name.starts_with("x-forwarded-")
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

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let (scheme, token) = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// First of all: find out where a request comes from and what it may do.
pub(crate) async fn identify(
    State(guard): State<Arc<Guard>>,
    mut request: Request,
    next: Next,
) -> Response {
    if let Err(e) = guard.check_browser(&request) {
        return refuse(e);
    }
    if guard.only_metrics && !is_read_only(request.method()) {
        return refuse(not_read_only());
    }
    let peer = request
        .extensions()
        .get::<Peer>()
        .cloned()
        .unwrap_or_default();
    let role = guard.access.role(&peer.sans, bearer(request.headers()));
    // Of an open service for metrics, every client is a stranger.
    let is_stranger = guard.only_metrics && !guard.access.is_protected();
    if role > Role::Nobody && !is_stranger {
        let place = peer.place.as_ref();
        if place.is_some_and(|place| !place.prove(role, &guard.limits)) {
            return refuse(refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "too many connections: close some that are not used, or try again later",
            ));
        }
    }
    request.extensions_mut().insert(role);
    let mut response = next.run(request).await;
    if is_stranger {
        // They get no time to spare.
        let close = HeaderValue::from_static("close");
        response.headers_mut().insert(header::CONNECTION, close);
    }
    response
}

/// Let only clients pass that have the role.
pub(crate) async fn require(
    State((guard, needed)): State<(Arc<Guard>, Role)>,
    request: Request,
    next: Next,
) -> Response {
    let role = request.extensions().get::<Role>().copied();
    let role = role.unwrap_or(Role::Nobody);
    if role < needed {
        return refuse(missing(&guard, role, &request));
    }
    if is_read_only(request.method()) {
        return next.run(request).await;
    }
    if needed < Role::Control {
        return refuse(not_read_only());
    }
    match read_body(request, &guard.limits).await {
        Ok(request) => next.run(request).await,
        Err(e) => refuse(e),
    }
}

fn not_read_only() -> Refusal {
    let message = "metrics can only be read, with GET or HEAD";
    refusal(StatusCode::METHOD_NOT_ALLOWED, message)
}

/// Why a client has no higher role.
fn missing(guard: &Guard, role: Role, request: &Request) -> Refusal {
    let access = &guard.access;
    let has_token = bearer(request.headers())
        .is_some_and(|given| access.token.as_ref().is_some_and(|t| t.matches(given)));
    tracing::debug!(path = request.uri().path(), "request without permission");
    if role == Role::Metrics {
        return refusal(StatusCode::FORBIDDEN, "this token is only for metrics");
    }
    if access.token.is_some() && !has_token {
        return refusal(StatusCode::UNAUTHORIZED, "a valid token is required");
    }
    refusal(
        StatusCode::FORBIDDEN,
        "the names in the client certificate are not trusted",
    )
}

/// Receive the whole body, so that handlers never wait for a client.
async fn read_body(request: Request, limits: &Limits) -> Result<Request, Refusal> {
    let too_large = || {
        let message = format!("the body is larger than {MAX_BODY_BYTES} bytes");
        refusal(StatusCode::PAYLOAD_TOO_LARGE, message)
    };
    let (parts, body) = request.into_parts();
    let length = parts.headers.get(header::CONTENT_LENGTH);
    let length = length.and_then(|l| l.to_str().ok()?.parse::<usize>().ok());
    if length.is_some_and(|length| length > MAX_BODY_BYTES) {
        return Err(too_large());
    }
    match tokio::time::timeout(limits.body, to_bytes(body, MAX_BODY_BYTES)).await {
        Ok(Ok(bytes)) => Ok(Request::from_parts(parts, Body::from(bytes))),
        Ok(Err(e)) => Err(match e.source() {
            Some(cause) if cause.to_string().contains("length limit") => too_large(),
            _ => refusal(
                StatusCode::BAD_REQUEST,
                format!("the body is incomplete: {e}"),
            ),
        }),
        Err(_) => Err(refusal(
            StatusCode::REQUEST_TIMEOUT,
            "the body took too long",
        )),
    }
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
