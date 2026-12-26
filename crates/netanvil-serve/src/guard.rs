//! What happens to a request before its handler sees it.

use std::future::poll_fn;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::uri::Authority;
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokio::time::Instant;

use crate::access::{Client, Rules};
use crate::answer::Refused;
use crate::audit::{has_changed, is_change, is_recorded, Asked};
use crate::bodies::{is_large, Places, MAX_BODY_BYTES, MAX_COMMAND_BYTES};
use crate::changes::{Changes, Maker, TooMany};
use crate::limits::{Limits, Place};
use crate::{Audit, Door, Permission, ServerTls, Service};

/// How much is received of a larger body, only to say that it is too large.
const MAX_DISCARDED_BYTES: usize = 2 * MAX_BODY_BYTES;

/// How long a client may pause while that is received.
const LONGEST_PAUSE: Duration = Duration::from_secs(1);

/// Memory that is taken for a body before any of it is there.
const FIRST_BYTES: usize = 64 * 1024;

/// What is known about a connection. Part of each of its requests.
#[derive(Clone)]
pub(crate) struct Peer {
    pub client: Arc<Client>,
    pub place: Place,
    /// The other end.
    pub service: Arc<dyn ServerTls>,
}

impl Peer {
    /// Whether there is room for this connection. Somebody who may do nothing here
    /// needs none.
    pub fn has_room(&self, limits: &Limits) -> bool {
        let holder = self.client.holder();
        holder.is_none_or(|holder| self.place.prove(holder, limits))
    }

    /// See [`check`].
    pub fn check(&self) -> Result<(), Refused> {
        check(&*self.service, &self.client)
    }

    /// The same for whoever begins something, see [`ServerTls::look`].
    pub async fn look_and_check(&self) -> Result<(), Refused> {
        self.service.look().await?;
        self.check()
    }
}

/// Whether the certificate of the client counts now. Its connection can be older than
/// the last change of what the service trusts, and so can the beginning of a request.
fn check(service: &dyn ServerTls, client: &Client) -> Result<(), Refused> {
    service.check(&client.certificates)
}

pub(crate) struct Guard {
    pub rules: Rules,
    /// Knows whose certificates are good.
    pub tls: Arc<dyn ServerTls>,
    /// Host names of web sites whose pages may use the service.
    pub allowed_hosts: Vec<String>,
    pub limits: Limits,
    pub audit: Audit,
    /// For those who have no certificate yet.
    pub door: Option<Arc<dyn Door>>,
    pub changes: Changes,
}

/// What a route is for.
#[derive(Clone, Copy)]
pub(crate) struct Purpose {
    pub needed: Permission,
    pub ends_tests: bool,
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
            return Err(Refused::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, NOT_JSON));
        }
        Ok(())
    }

    fn is_allowed(&self, host: &str) -> bool {
        let allowed = &self.allowed_hosts;
        allowed.iter().any(|name| name.eq_ignore_ascii_case(host))
    }

    /// The answer to somebody without the permission.
    fn deny(&self, asked: &Asked) -> Response {
        let why = asked.client.refusal(asked.needed.get());
        self.refuse(asked, Refused::new(StatusCode::FORBIDDEN, why))
    }

    /// Count a change, or say why it cannot be made now. Whoever ends a test is never refused.
    fn begin_change(&self, asked: &mut Asked, change: &Change) -> Result<(), Response> {
        let most = self.limits.changes;
        let Err(TooMany { wait, is_news }) = self.changes.begin(&change.maker, most, change.at)
        else {
            return Ok(());
        };
        let period = Service::CHANGES_PERIOD.as_secs();
        let who = asked.client.caller.as_ref().map(|caller| caller.who());
        let who = who.map_or("?".into(), |who| who.name.to_string());
        if change.maker.ends_tests {
            if is_news {
                tracing::warn!("{who} has ended tests more than {most} times in {period} seconds");
            }
            asked.is_one_of_too_many = true;
            return Ok(());
        }
        if is_news {
            tracing::warn!(
                "{who} has made more than {most} changes in {period} seconds: others are refused"
            );
        }
        // Not a moment too early.
        let wait = wait.as_secs() + 1;
        let error = format!(
            "you have made {most} changes within {period} seconds, and there cannot be more: try \
             again in {wait} s"
        );
        let mut response = Refused::new(StatusCode::TOO_MANY_REQUESTS, error).into_response();
        let headers = response.headers_mut();
        headers.insert(header::RETRY_AFTER, wait.into());
        Err(response)
    }

    fn refuse(&self, asked: &Asked, why: Refused) -> Response {
        let response = refuse(why);
        self.audit.record(asked, &response);
        response
    }
}

/// A change that somebody wants to make.
struct Change {
    maker: Maker,
    at: Instant,
}

impl Change {
    /// Anything else is none.
    fn new(client: &Client, purpose: Purpose) -> Option<Self> {
        let Purpose { needed, ends_tests } = purpose;
        let caller = client.caller.as_ref().ok().filter(|_| is_change(needed))?;
        let person = caller.who().person();
        Some(Self {
            maker: Maker { person, ends_tests },
            at: Instant::now(),
        })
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

pub(crate) const NOT_JSON: &str =
    "the body has to be JSON, with \"Content-Type: application/json\"";

pub(crate) fn is_json(headers: &HeaderMap) -> bool {
    let mut types = headers.get_all(header::CONTENT_TYPE).iter();
    let content_type = types.next().and_then(|t| t.to_str().ok()).unwrap_or("");
    let essence = content_type.split(';').next().unwrap_or("").trim();
    types.next().is_none() && essence.eq_ignore_ascii_case("application/json")
}

/// First of all: whether the certificate of the client is still good, whether the
/// request comes from where it seems to come from, and whether there is room for its
/// connection.
pub(crate) async fn admit(
    State(guard): State<Arc<Guard>>,
    mut request: Request,
    next: Next,
) -> Response {
    let client = match client(&request) {
        Ok(client) => client,
        Err(e) => return refuse(e),
    };
    let is_good = check(&*guard.tls, &client);
    if let Err(e) = is_good.and_then(|()| guard.check_browser(&request)) {
        return guard.refuse(&Asked::new(client, None, &mut request).await, e);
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

fn client(request: &Request) -> Result<Arc<Client>, Refused> {
    let peer = request.extensions().get::<Peer>();
    let client = peer.map(|peer| peer.client.clone());
    client.ok_or_else(Refused::unknown_client)
}

/// Let only those pass who have the permission.
pub(crate) async fn require(
    State((guard, purpose)): State<(Arc<Guard>, Purpose)>,
    mut request: Request,
    next: Next,
) -> Response {
    let client = match client(&request) {
        Ok(client) => client,
        Err(e) => return refuse(e),
    };
    let needed = purpose.needed;
    let mut asked = Asked::new(client, Some(needed), &mut request).await;
    if !asked.client.may(needed) {
        return guard.deny(&asked);
    }
    let reads = is_read_only(request.method());
    let next = Handler {
        next,
        must_be_small: reads && request.extensions().get::<Places>().is_none(),
    };
    if !reads {
        request = match read_body(request, &guard.limits).await {
            Ok(request) => request,
            Err(e) => return refuse(e),
        };
        // The client can take its time for that, and may have waited for a place.
        let looked = match needed.begins_something() {
            true => guard.tls.look().await,
            false => Ok(()),
        };
        if let Err(e) = looked.and_then(|()| check(&*guard.tls, &asked.client)) {
            return guard.refuse(&asked, e);
        }
    }
    if !is_recorded(needed) {
        // Ends with its client. An agent counts on that: a test whose leader has gone away
        // never runs.
        let response = next.run(request).await;
        guard.audit.record(&asked, &response);
        return response;
    }
    let change = Change::new(&asked.client, purpose);
    if let Some(change) = &change {
        if let Err(response) = guard.begin_change(&mut asked, change) {
            return response;
        }
    }
    // Goes on if the client hangs up, or if the handler panics, so that no change is
    // left without a record.
    let recorded = tokio::spawn(async move {
        let handled = tokio::spawn(next.run(request)).await;
        let response = handled.unwrap_or_else(|_| {
            let error = "the service has made a mistake, which its log describes";
            Refused::new(StatusCode::INTERNAL_SERVER_ERROR, error).into_response()
        });
        guard.audit.record(&asked, &response);
        if let Some(Change { maker, at }) = change {
            if !has_changed(needed, response.status()) {
                guard.changes.undo(&maker, at);
            }
        }
        response
    });
    recorded.await.expect("nothing in it panics")
}

/// What answers a request that has got through.
struct Handler {
    next: Next,
    /// A client can ask for it any number of times and leave the answers unread.
    must_be_small: bool,
}

impl Handler {
    async fn run(self, request: Request) -> Response {
        let response = self.next.run(request).await;
        // No client can do anything about that. It is for those who add a route.
        debug_assert!(
            !self.must_be_small || !is_large(HttpBody::size_hint(response.body()).upper()),
            "this route needs `add_large`, and `LargeAnswers` for its answers"
        );
        response
    }
}

/// Say that something is not there. Whoever may do nothing is refused as anywhere
/// else.
pub(crate) async fn absent(guard: Arc<Guard>, mut request: Request, answer: Refused) -> Response {
    let client = match client(&request) {
        Ok(client) => client,
        Err(e) => return refuse(e),
    };
    if client.is_nobody() {
        return guard.deny(&Asked::new(client, None, &mut request).await);
    }
    if is_read_only(request.method()) {
        return answer.into_response();
    }
    // Whoever can only look has no reason to send anything.
    if !client.can_change() {
        return refuse(answer);
    }
    match read_body(request, &guard.limits).await {
        Ok(_) => answer.into_response(),
        Err(e) => refuse(e),
    }
}

/// Receive the whole body, so that handlers never wait for a client. A large one gets a
/// place first, which it then has in its extensions.
async fn read_body(request: Request, limits: &Limits) -> Result<Request, Refused> {
    let (mut parts, mut body) = request.into_parts();
    let places = parts.extensions.get::<Places>();
    let most = places.map_or(MAX_COMMAND_BYTES, |_| MAX_BODY_BYTES);
    let too_large = || {
        let message = format!("the body is larger than {most} bytes");
        Refused::new(StatusCode::PAYLOAD_TOO_LARGE, message)
    };
    let length = parts.headers.get(header::CONTENT_LENGTH);
    let length = length.and_then(|l| l.to_str().ok()?.parse::<usize>().ok());
    // A client that asks first has sent nothing yet.
    let asks_first = parts.headers.get(header::EXPECT).is_some_and(is_continue);
    let place = match places {
        _ if length.is_some_and(|length| length > most) => Err(too_large()),
        Some(places) if is_large(HttpBody::size_hint(&body).upper()) => {
            let peer = parts.extensions.get::<Peer>();
            let caller = peer.and_then(|peer| peer.client.caller.as_ref().ok());
            let caller = caller.ok_or_else(Refused::unknown_client)?;
            let person = caller.who().person();
            places.wait_for(&person, limits.body).await.map(Some)
        }
        _ => Ok(None),
    };
    match place {
        Ok(None) => {}
        Ok(Some(place)) => {
            parts.extensions.insert(Arc::new(place));
        }
        Err(refused) => {
            if !asks_first {
                discard(body, limits.body).await;
            }
            return Err(refused);
        }
    }
    let receive = async {
        let mut received = Vec::with_capacity(length.unwrap_or(0).min(FIRST_BYTES));
        while let Some(data) = next_data(&mut body).await {
            let data = data.map_err(|e| {
                let message = format!("the body is incomplete: {e}");
                Some(Refused::new(StatusCode::BAD_REQUEST, message))
            })?;
            if received.len() + data.len() > most {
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

/// What the page about a service loads from elsewhere. A new version needs its own hash in
/// `docs.html`: that of `dist/browser/standalone.js` in the npm package. Only the full path
/// is the unchanged file.
pub(crate) const DOCS_SCRIPT: &str =
    "https://cdn.jsdelivr.net/npm/@scalar/api-reference@1.89.0/dist/browser/standalone.js";

/// The hash of the script that is in `docs.html` itself. A test compares them.
const INLINE_SCRIPT: &str = "sha256-WFDb9FxtFDm3BoI1esseG1QatILMj0j0cpMxroryPtw=";

/// Keep the script of a page away from the service that it describes, and let it neither
/// load nor send anything else by itself.
pub(crate) async fn sandbox(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    let policy = format!(
        "sandbox allow-scripts allow-popups; default-src 'none'; \
         script-src '{INLINE_SCRIPT}' {DOCS_SCRIPT}; style-src 'unsafe-inline'; \
         img-src data:; font-src data:; base-uri 'none'; form-action 'none'"
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::try_from(policy).expect("visible characters"),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}
