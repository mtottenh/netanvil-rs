use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use http::header::{
    HeaderMap, HeaderName, HeaderValue, CONNECTION, CONTENT_LENGTH, HOST, TRANSFER_ENCODING,
};
use http::uri::Authority;
use http::{Method, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Incoming};
use hyper::Response;
use netanvil_net::ReusePolicy;
use netanvil_types::config::HttpVersion;
use netanvil_types::target::Targets;
use netanvil_types::{
    ConnectionPolicy, ExecutionError, ExecutionResult, HttpRequestSpec, RequestContext,
    RequestExecutor,
};

use crate::config::{CaptureHeaders, HttpConfig};
use crate::connect::{Connector, Endpoint, TlsSetup};
use crate::deadline::Deadlines;
use crate::error;
use crate::observed::ObserveConfig;
use crate::pool::{Checkout, Conn, HttpRequest, Origin, Retry, SendFailure};
use crate::progress::Progress;
use crate::tasks::Tasks;

/// Parsed URLs to remember. Tests usually cycle through a few.
const MAX_PARSED_URLS: usize = 1024;

/// How often to send a request again because its HTTP/2 connection ended before
/// the server processed it. Requests that wait for one of a server's few
/// streams can meet the end of several connections in a row.
const MAX_DECLINED: u32 = 32;

/// How long to wait before each time a request is sent again that an HTTP/2
/// server refused. A server that refuses streams is usually overloaded, and
/// this adds to the configured load, so there are only two more attempts.
const REFUSED_BACKOFF: [Duration; 2] = [Duration::from_millis(10), Duration::from_millis(100)];

/// Room for the headers that `exchange` and `address` add.
const ADDED_HEADERS: usize = 3;
/// Usually enough for the headers of a response as well.
const MIN_HEADERS: usize = 12;
/// Limits on the memory of header maps kept for the next requests.
const MAX_KEPT_HEADERS: usize = 100;
const MAX_KEPT_MAPS: usize = 256;

/// HTTP executor on hyper's connections over compio sockets.
///
/// Each core has its own, with its own connections. The executor opens them
/// itself rather than leaving that to a client library, so that every request
/// can say how long its name resolution, TCP connect and TLS handshake took,
/// and what went wrong in which of them.
pub struct HttpExecutor {
    config: Arc<HttpConfig>,
    connector: Connector,
    reuse: Rc<ReusePolicy>,
    origins: RefCell<HashMap<OriginKey, Rc<Origin>>>,
    urls: RefCell<ParsedUrls>,
    deadlines: Rc<Deadlines>,
    tasks: Rc<Tasks>,
    /// Emptied, for the next requests. hyper stores the headers of an HTTP/1
    /// response in the map that those of its request came in.
    header_maps: RefCell<Vec<HeaderMap>>,
}

/// Scheme and authority. Targets that differ in either share no connections.
type OriginKey = (bool, Authority);

/// A URL, taken apart.
struct Target {
    /// With scheme and authority, as HTTP/2 needs it.
    absolute: Uri,
    /// What follows the method in an HTTP/1 request.
    request_target: Uri,
    host_header: HeaderValue,
    origin: Rc<Origin>,
}

/// The last [`MAX_PARSED_URLS`] URLs that were new.
#[derive(Default)]
struct ParsedUrls {
    targets: HashMap<Rc<str>, Rc<Target>>,
    /// The same strings, the oldest one first. It makes room for the next one:
    /// dropping many at once would hold up the requests that are due then.
    by_age: VecDeque<Rc<str>>,
}

impl ParsedUrls {
    fn get(&self, url: &str) -> Option<&Rc<Target>> {
        self.targets.get(url)
    }

    /// Add a URL that is not there yet.
    fn insert(&mut self, url: &str, target: Rc<Target>) {
        if self.by_age.len() >= MAX_PARSED_URLS {
            if let Some(oldest) = self.by_age.pop_front() {
                self.targets.remove(&oldest);
            }
        }
        let url: Rc<str> = url.into();
        self.by_age.push_back(url.clone());
        self.targets.insert(url, target);
    }

    fn retain(&mut self, is_wanted: impl Fn(&Target) -> bool) {
        self.targets.retain(|_, target| is_wanted(target));
        self.by_age.retain(|url| self.targets.contains_key(url));
    }
}

impl Default for HttpExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpExecutor {
    pub fn new() -> Self {
        Self::with_config(HttpConfig::default())
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        Self::with_config(HttpConfig {
            request_timeout: timeout,
            ..Default::default()
        })
    }

    /// An executor on its own. The files its TLS settings refer to are read,
    /// on this thread, when the first `https://` URL is requested. To avoid
    /// that, or for several cores, use an
    /// [`HttpExecutorFactory`](crate::HttpExecutorFactory).
    pub fn with_config(config: HttpConfig) -> Self {
        Self::with_tls_setup(Arc::new(config), None, None)
    }

    pub(crate) fn with_tls_setup(
        config: Arc<HttpConfig>,
        tls: Option<TlsSetup>,
        observe: Option<ObserveConfig>,
    ) -> Self {
        let tasks = Rc::<Tasks>::default();
        Self {
            connector: Connector::new(config.clone(), tls, observe, tasks.clone()),
            deadlines: Deadlines::new(config.request_timeout),
            reuse: Rc::new(ReusePolicy::new(config.connection_policy.clone())),
            config,
            origins: RefCell::default(),
            urls: RefCell::default(),
            tasks,
            header_maps: RefCell::default(),
        }
    }

    fn target(&self, url: &str) -> Result<Rc<Target>, ExecutionError> {
        if let Some(target) = self.urls.borrow().get(url) {
            return Ok(target.clone());
        }
        let target = Rc::new(self.parse(url)?);
        self.urls.borrow_mut().insert(url, target.clone());
        Ok(target)
    }

    fn parse(&self, url: &str) -> Result<Target, ExecutionError> {
        // Not the URL itself, which can contain a token.
        let invalid = |why: String| error::invalid_request(format!("invalid URL: {why}"));
        let absolute = match url.parse::<Uri>() {
            // `Uri` lets other characters pass, but they must be encoded.
            Ok(uri) if url.is_ascii() => uri,
            // The lenient parser encodes characters that a browser would.
            _ => url::Url::parse(url)
                .map_err(|e| invalid(e.to_string()))?
                .as_str()
                .parse::<Uri>()
                .map_err(|e| invalid(e.to_string()))?,
        };
        let https = match absolute.scheme_str() {
            Some("http") => false,
            Some("https") => true,
            _ => return Err(invalid("expected http:// or https://".into())),
        };
        let authority = absolute
            .authority()
            .ok_or_else(|| invalid("missing host".into()))?;
        if authority.as_str().contains('@') {
            return Err(invalid(
                "credentials in URLs are not sent; use an Authorization header".into(),
            ));
        }
        let host = authority.host();
        let bare_host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        if bare_host.is_empty() {
            return Err(invalid("missing host".into()));
        }
        let default_port = if https { 443 } else { 80 };
        let port = match authority.port() {
            Some(port) => port.as_u16(),
            // The parser lets numbers pass that do not fit.
            None => match authority.as_str().rsplit_once(host) {
                Some((_, "" | ":")) => default_port,
                _ => return Err(invalid("invalid port".into())),
            },
        };
        let host_header = if port == default_port {
            HeaderValue::from_str(host)
        } else {
            HeaderValue::from_str(&format!("{host}:{port}"))
        };

        let key = (https, authority.clone());
        let mut origins = self.origins.borrow_mut();
        let origin = origins.entry(key).or_insert_with(|| {
            let endpoint = Endpoint {
                https,
                host: bare_host.to_owned(),
                port,
            };
            let is_h2 = matches!(
                self.config.http_version,
                HttpVersion::Http2 | HttpVersion::Http2c
            );
            Origin::new(
                endpoint,
                self.config.max_connections,
                self.reuse.clone(),
                is_h2,
                self.tasks.clone(),
            )
        });
        let path = match absolute.path_and_query().map_or("", |path| path.as_str()) {
            path if path.starts_with('/') => path.to_owned(),
            query => format!("/{query}"),
        };
        let request_target: Uri = path.parse().map_err(|e| invalid(format!("{e}")))?;
        let mut parts = absolute.clone().into_parts();
        parts.path_and_query = request_target.path_and_query().cloned();
        let absolute = Uri::from_parts(parts).map_err(|e| invalid(e.to_string()))?;
        Ok(Target {
            request_target,
            host_header: host_header.map_err(|e| invalid(e.to_string()))?,
            origin: origin.clone(),
            absolute,
        })
    }

    async fn run(&self, spec: &HttpRequestSpec, progress: &Progress) -> Result<(), ExecutionError> {
        let target = self.target(&spec.url)?;
        let is_head = spec.method == Method::HEAD;
        let (response, conn) = self.exchange(&target, spec, progress).await?;
        self.receive(response, is_head, progress).await?;
        if self.leaves_connections_open() {
            target.origin.abandon(conn);
        } else {
            target.origin.finished(conn);
        }
        Ok(())
    }

    /// Whether connections stay open after their only request.
    fn leaves_connections_open(&self) -> bool {
        matches!(self.config.connection_policy, ConnectionPolicy::NoReuse)
    }

    /// Send the request and wait for the head of the response.
    async fn exchange(
        &self,
        target: &Target,
        spec: &HttpRequestSpec,
        progress: &Progress,
    ) -> Result<(Response<Incoming>, Conn), ExecutionError> {
        let mut request = self.build_request(spec)?;
        let origin = &target.origin;
        let asks_to_close = asks_to_close(request.headers());
        let mut declined = 0;
        let mut backoff = REFUSED_BACKOFF.iter();
        loop {
            let (mut conn, is_reused) = match origin.acquire(progress, asks_to_close).await? {
                Checkout::Reused(conn) => (conn, true),
                Checkout::Open(permit) => {
                    let connect = self.connector.connect(&origin.endpoint, progress);
                    // In a box because it is large and rarely needed.
                    let conn = Box::pin(permit.open(origin, connect)).await?;
                    (conn, false)
                }
            };
            if let Err(e) = progress.sending(conn.traffic()) {
                // Others can use it.
                origin.finished(conn);
                return Err(e);
            }
            if conn.is_last() && !asks_to_close && !self.leaves_connections_open() {
                let close = HeaderValue::from_static("close");
                request.headers_mut().append(CONNECTION, close);
            }
            address(&mut request, target, conn.is_h2())?;
            let SendFailure { error, retry } = match conn.send(request, spec.body.as_ref()).await {
                Ok(response) => {
                    progress.fast_open.set(conn.take_fast_open());
                    return Ok((response, conn));
                }
                Err(failure) => failure,
            };
            request = match retry {
                // The server closed the idle connection just before it was
                // picked. That is a normal part of keep-alive, not a failure
                // of this request.
                Retry::Unsent if is_reused => self.build_request(spec)?,
                // The same for HTTP/2, where the server can also say so after
                // the request was sent.
                Retry::Declined if declined < MAX_DECLINED => {
                    declined += 1;
                    self.build_request(spec)?
                }
                Retry::Declined => return Err(error::declined_repeatedly(&error)),
                Retry::Refused => {
                    let Some(delay) = backoff.next() else {
                        return Err(error::declined_repeatedly(&error));
                    };
                    // Other requests may use the connection meanwhile.
                    drop(conn);
                    compio::time::sleep(*delay).await;
                    self.build_request(spec)?
                }
                Retry::Unsent | Retry::No => return Err(error),
            };
        }
    }

    fn build_request(&self, spec: &HttpRequestSpec) -> Result<HttpRequest, ExecutionError> {
        let body = spec.body.clone().unwrap_or_default();
        let mut request = Request::new(Full::new(body));
        *request.method_mut() = spec.method.clone();
        let shared = spec.shared_headers.as_deref();
        let count = spec.headers.len() + shared.map_or(0, HeaderMap::len);
        let mut headers = self.header_maps.borrow_mut().pop().unwrap_or_default();
        headers
            .try_reserve(MIN_HEADERS.max(count + ADDED_HEADERS))
            .map_err(|_| error::invalid_request("too many headers"))?;
        parse_headers(&spec.headers, &mut headers)?;
        for (name, value) in shared.into_iter().flatten() {
            headers.append(name, value.clone());
        }
        *request.headers_mut() = headers;
        Ok(request)
    }

    fn keep_header_map(&self, mut headers: HeaderMap) {
        let mut kept = self.header_maps.borrow_mut();
        if headers.capacity() <= MAX_KEPT_HEADERS && kept.len() < MAX_KEPT_MAPS {
            headers.clear();
            kept.push(headers);
        }
    }

    async fn receive(
        &self,
        mut response: Response<Incoming>,
        is_head: bool,
        progress: &Progress,
    ) -> Result<(), ExecutionError> {
        progress.response_head(response.status().as_u16());
        match &self.config.capture.headers {
            CaptureHeaders::None => {}
            CaptureHeaders::Named(names) => progress.capture_headers(
                names
                    .iter()
                    .flat_map(|name| {
                        let values = response.headers().get_all(name).into_iter();
                        values.map(move |value| text(name, value))
                    })
                    .collect(),
            ),
            CaptureHeaders::All => {
                let headers = response.headers().iter();
                progress.capture_headers(headers.map(|(k, v)| text(k, v)).collect());
            }
        }

        self.keep_header_map(std::mem::take(response.headers_mut()));

        // The headers of these describe a body that is not there. Without this,
        // an empty one would be compared with its checksum.
        let is_bodiless = is_head
            || matches!(
                response.status(),
                StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
            );
        let capture = self.config.capture.body && !is_bodiless;
        let mut body = response.into_body();
        let mut captured = BytesMut::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| error::exchange(&e))?;
            if let Some(data) = frame.data_ref() {
                progress.body_chunk(data.len());
                if capture {
                    captured.extend_from_slice(data);
                }
            }
        }
        if capture {
            progress.capture_body(captured.freeze());
        }
        Ok(())
    }
}

impl Drop for HttpExecutor {
    fn drop(&mut self) {
        // Connection tasks refer to their origin, which would otherwise keep
        // the idle connections, and so those tasks, alive.
        for origin in self.origins.borrow().values() {
            origin.close();
        }
        self.tasks.close();
    }
}

impl RequestExecutor for HttpExecutor {
    type Spec = HttpRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        let progress = Progress::new(self.config.request_timeout);
        let result = {
            let run = pin!(self.run(spec, &progress));
            self.deadlines.limit(&self.tasks, run).await
        };
        let error = match result {
            Ok(result) => result.err(),
            Err(_elapsed) => Some(progress.timed_out()),
        };
        progress.into_result(context, error)
    }

    fn update_targets(&self, targets: &Targets) {
        let current = targets.names().iter().filter_map(|t| self.target(t).ok());
        let current: HashSet<_> = current.map(|t| Rc::as_ptr(&t.origin)).collect();
        let is_current = |origin: &Rc<Origin>| current.contains(&Rc::as_ptr(origin));
        // A generator may still send to another URL, which then opens a
        // connection again.
        self.urls.borrow_mut().retain(|t| is_current(&t.origin));
        self.origins.borrow_mut().retain(|_, origin| {
            let keep = is_current(origin);
            if !keep {
                origin.close();
            }
            keep
        });
    }
}

/// Add `headers` to the `parsed` ones.
pub(crate) fn parse_headers(
    headers: &[(String, String)],
    parsed: &mut HeaderMap,
) -> Result<(), ExecutionError> {
    for (name, value) in headers {
        let invalid = |why: String| error::invalid_request(format!("header '{name}': {why}"));
        let parsed_name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|e| invalid(e.to_string()))?;
        let value = HeaderValue::from_str(value).map_err(|e| invalid(e.to_string()))?;
        parsed
            .try_append(parsed_name, value)
            .map_err(|e| invalid(e.to_string()))?;
    }
    Ok(())
}

/// Whether the request is to be the last on its connection.
fn asks_to_close(headers: &HeaderMap) -> bool {
    headers.get_all(CONNECTION).iter().any(|value| {
        String::from_utf8_lossy(value.as_bytes())
            .split(',')
            .any(|option| option.trim().eq_ignore_ascii_case("close"))
    })
}

/// Address the request the way the protocol of its connection wants it.
fn address(request: &mut HttpRequest, target: &Target, is_h2: bool) -> Result<(), ExecutionError> {
    if is_h2 {
        // HTTP/2 has neither of these headers. Closing the connection is up to
        // us, and the host is part of the address.
        request.headers_mut().remove(CONNECTION);
        let host = request.headers_mut().remove(HOST);
        *request.uri_mut() = match host.filter(|_| request.method() != Method::CONNECT) {
            Some(host) => with_authority(&target.absolute, &host)?,
            None => target.absolute.clone(),
        };
        return Ok(());
    }
    *request.uri_mut() = if request.method() == Method::CONNECT {
        let authority = target.absolute.authority().expect("checked when parsed");
        Uri::from(authority.clone())
    } else {
        target.request_target.clone()
    };
    // As curl and browsers do: an empty body is only announced for the methods
    // whose requests usually have one, which a server may insist on.
    let length = request.body().size_hint().exact().unwrap_or(0);
    let has_content = length > 0
        || matches!(
            *request.method(),
            Method::POST | Method::PUT | Method::PATCH
        );
    let headers = request.headers_mut();
    if has_content && !headers.contains_key(TRANSFER_ENCODING) {
        headers
            .entry(CONTENT_LENGTH)
            .or_insert_with(|| match length {
                0 => HeaderValue::from_static("0"),
                n => n.into(),
            });
    }
    headers
        .entry(HOST)
        .or_insert_with(|| target.host_header.clone());
    Ok(())
}

fn with_authority(uri: &Uri, host: &HeaderValue) -> Result<Uri, ExecutionError> {
    let mut parts = uri.clone().into_parts();
    let authority = Authority::try_from(host.as_bytes())
        .map_err(|e| error::invalid_request(format!("Host header: {e}")))?;
    parts.authority = Some(authority);
    Uri::from_parts(parts).map_err(|e| error::invalid_request(e.to_string()))
}

fn text(name: &HeaderName, value: &HeaderValue) -> (String, String) {
    let value = String::from_utf8_lossy(value.as_bytes());
    (name.as_str().to_owned(), value.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Otherwise, the end of the executor would not wait for them.
    #[compio::test]
    async fn sockets_of_connections_are_known_to_the_tasks() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let executor = HttpExecutor::new();
        let target = executor.target(&url).unwrap();
        let progress = Progress::new(Duration::from_secs(1));
        let connect = executor
            .connector
            .connect(&target.origin.endpoint, &progress);
        let (stream, _is_h2) = connect.await.unwrap();
        assert_eq!(executor.tasks.sockets().released_by(stream), 1);
    }

    #[test]
    fn requests_are_limited_to_the_configured_time() {
        let timeout = Duration::from_millis(1234);
        let executor = HttpExecutor::with_timeout(timeout);
        assert_eq!(executor.deadlines.duration(), timeout);
    }

    /// One answer with very many headers must not cost memory until the end.
    #[test]
    fn only_a_few_small_header_maps_are_kept() {
        let executor = HttpExecutor::new();
        executor.keep_header_map(HeaderMap::with_capacity(10 * MAX_KEPT_HEADERS));
        assert!(executor.header_maps.borrow().is_empty());
        for _ in 0..2 * MAX_KEPT_MAPS {
            executor.keep_header_map(HeaderMap::with_capacity(MIN_HEADERS));
        }
        assert_eq!(executor.header_maps.borrow().len(), MAX_KEPT_MAPS);
    }

    /// As with a plugin that puts a number into the URL.
    #[test]
    fn a_new_url_drives_out_the_oldest_one_only() {
        let executor = HttpExecutor::new();
        let url = |i: usize| format!("http://localhost/{i}");
        for i in 0..3 * MAX_PARSED_URLS {
            executor.target(&url(i)).unwrap();
            let known = executor.urls.borrow().targets.len();
            assert_eq!(known, MAX_PARSED_URLS.min(i + 1), "after URL {i}");
        }
        // Whatever came before, the newest ones are all there.
        let urls = executor.urls.borrow();
        let mut newest = 2 * MAX_PARSED_URLS..3 * MAX_PARSED_URLS;
        assert!(newest.all(|i| urls.get(&url(i)).is_some()));
    }

    #[test]
    fn urls_of_former_targets_take_no_room() {
        let executor = HttpExecutor::new();
        for url in ["http://former/1", "http://current/1", "http://former/2"] {
            executor.target(url).unwrap();
        }
        executor.update_targets(&vec!["http://current/1".to_string()].into());
        let urls = executor.urls.borrow();
        assert!(urls.get("http://current/1").is_some());
        assert_eq!((urls.targets.len(), urls.by_age.len()), (1, 1));
    }
}
