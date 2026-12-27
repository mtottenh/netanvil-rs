//! Whole services, reached over the network by clients with certificates.

use std::collections::HashSet;
use std::future::Future;
use std::io::{Read, Write};
use std::mem::MaybeUninit;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{FromRequestParts, State};
use axum::http::Request;
use axum::middleware::from_fn_with_state;
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine as _;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert, WantsServerCert};
use rustls::sign::CertifiedKey;
use rustls::version::TLS12;
use rustls::{
    ClientConfig, ClientConnection, ConfigBuilder, RootCertStore, ServerConfig, StreamOwned,
};
use serde_json::json;
use tokio::net::TcpSocket;
use tokio::sync::Notify;
use tower::ServiceExt;
use utoipa::openapi::{Info, OpenApi, Paths};

use crate::access::Rules;
use crate::changes::Changes;
use crate::guard::{require, Guard, Peer, Purpose};
use crate::limits::{Connections, Limits};
use crate::server::over_tls;
use crate::{
    causes, connection, route, work_on, About, Access, Answer, ApiResponse, Audit, Caller,
    ClientAddress, Connector, Door, JsonBody, Kind, LargeAnswers, LoggedIn, Look, NotOpen,
    OwnCertificate, Path, Permission, Port, Query, Refused, Route, Routes, ServerTls, Service,
    Visit, LOGIN_PROTOCOL, MAX_BODY_BYTES, MAX_COMMAND_BYTES, MAX_VALUES,
};

const JSON: &str = "Content-Type: application/json\r\n";

/// Kinds of clients, and somebody whose certificate says nothing about him.
const LEADER: &str = "leader";
const METRICS: &str = "metrics";
const VIEWER: &str = "viewer";
const SIGNAL: &str = "signal";
const SUBMITTER: &str = "submitter";
const OPERATOR: &str = "operator";
const NOBODY: &str = "";

/// Signs the certificates of services and clients.
pub(crate) struct Ca {
    certificate: rcgen::Certificate,
    key: rcgen::KeyPair,
}

type Key = PrivatePkcs8KeyDer<'static>;

impl Ca {
    pub fn new() -> Self {
        Self::named("a CA")
    }

    fn named(name: &str) -> Self {
        let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        let certificate = params.self_signed(&key).unwrap();
        Self { certificate, key }
    }

    /// For a client whose certificate has these marks.
    pub fn client(&self, marks: &[&str]) -> (CertificateDer<'static>, Key) {
        let marks = marks.iter().map(|mark| (*mark).try_into().unwrap());
        self.sign(
            marks.map(rcgen::SanType::URI).collect(),
            rcgen::ExtendedKeyUsagePurpose::ClientAuth,
        )
    }

    fn sign(
        &self,
        names: Vec<rcgen::SanType>,
        usage: rcgen::ExtendedKeyUsagePurpose,
    ) -> (CertificateDer<'static>, Key) {
        let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
        params.subject_alt_names = names;
        params.extended_key_usages = vec![usage];
        let key = rcgen::KeyPair::generate().unwrap();
        let certificate = params.signed_by(&key, &self.certificate, &self.key);
        (
            certificate.unwrap().der().clone(),
            key.serialize_der().into(),
        )
    }

    fn roots(&self) -> Arc<RootCertStore> {
        let mut roots = RootCertStore::empty();
        roots.add(self.certificate.der().clone()).unwrap();
        roots.into()
    }

    fn server_config(&self) -> ServerConfig {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            self.roots(),
            provider.clone(),
        );
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier.build().unwrap());
        self.server(config)
    }

    /// For those who log in. It would also accept older versions of TLS.
    fn door_config(&self) -> ServerConfig {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth();
        let mut config = self.server(config);
        config.alpn_protocols = vec![LOGIN_PROTOCOL.to_vec()];
        config
    }

    fn server(&self, config: ConfigBuilder<ServerConfig, WantsServerCert>) -> ServerConfig {
        let name = rcgen::SanType::DnsName("localhost".try_into().unwrap());
        let (certificate, key) = self.sign(vec![name], rcgen::ExtendedKeyUsagePurpose::ServerAuth);
        let config = config.with_single_cert(vec![certificate], key.into());
        config.unwrap()
    }

    /// `kind` is one of the words above, or `None` for a client that shows no
    /// certificate. With `kind:name`, it is somebody else than all others.
    fn client_config(&self, kind: Option<&str>) -> ClientConfig {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(self.roots());
        let Some(kind) = kind else {
            return config.with_no_client_auth();
        };
        let mark = match kind.contains(':') {
            true => format!("netanvil:{kind}"),
            false => format!("netanvil:{kind}:x"),
        };
        let marks = [mark.as_str()];
        let (certificate, key) = self.client(match kind {
            NOBODY => &[],
            _ => &marks,
        });
        let config = config.with_client_auth_cert(vec![certificate], key.into());
        config.unwrap()
    }
}

/// That of all services here.
static CA: LazyLock<Ca> = LazyLock::new(Ca::new);

/// The certificate of a service, and what is wrong with those of its clients.
struct Tls {
    config: Mutex<Arc<ServerConfig>>,
    wrong: Mutex<Option<&'static str>>,
    /// What only becomes known when somebody looks at the files.
    unseen: Mutex<Option<&'static str>>,
    has_disk: AtomicBool,
    /// The ID of whoever has logged in with this certificate.
    user: Box<UserOf>,
}

type UserOf = dyn Fn(&CertificateDer<'static>) -> Option<String> + Send + Sync;

impl Tls {
    fn new() -> Arc<Self> {
        Self::for_user(None)
    }

    /// All certificates are of this one.
    fn for_user(user: Option<&'static str>) -> Arc<Self> {
        Self::for_users(Box::new(move |_| user.map(String::from)))
    }

    fn for_users(user: Box<UserOf>) -> Arc<Self> {
        Arc::new(Self {
            config: Mutex::new(CA.server_config().into()),
            wrong: Mutex::new(None),
            unseen: Mutex::new(None),
            has_disk: AtomicBool::new(true),
            user,
        })
    }
}

impl ServerTls for Tls {
    fn kind(&self) -> Kind {
        Kind::Server
    }

    fn config(&self) -> Arc<ServerConfig> {
        self.config.lock().unwrap().clone()
    }

    fn needs_restart(&self) -> bool {
        false
    }

    fn check(&self, certificates: &[CertificateDer<'static>]) -> Result<(), Refused> {
        assert_eq!(certificates.len(), 1);
        match *self.wrong.lock().unwrap() {
            Some(why) => Err(Refused::forbidden(why)),
            None => Ok(()),
        }
    }

    fn look(&self) -> Pin<Box<dyn Future<Output = Result<(), Refused>> + Send + '_>> {
        Box::pin(async {
            if !self.has_disk.load(Ordering::Relaxed) {
                return Err(Refused::unavailable("the disk does not answer"));
            }
            if let Some(why) = *self.unseen.lock().unwrap() {
                *self.wrong.lock().unwrap() = Some(why);
            }
            Ok(())
        })
    }

    fn user(&self, certificate: &CertificateDer<'static>) -> Option<String> {
        (self.user)(certificate)
    }

    fn until(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(2_000_000_000)
    }
}

fn access() -> Access {
    access_with(Tls::new())
}

fn access_with(tls: Arc<Tls>) -> Access {
    Access {
        tls,
        allowed_hosts: Vec::new(),
    }
}

/// More than the buffers of a connection can hold: up to 4 MB where it is sent, and what
/// [`connect_with`] leaves to the other side.
const LONG: usize = 8 << 20;

/// Handlers that say `ok`.
macro_rules! ok {
    ($($name:ident $method:ident $path:literal)+) => {$(
        #[utoipa::path($method, path = $path, responses((status = 200)))]
        async fn $name() -> &'static str {
            "ok"
        }
    )+};
}

ok! {
    get_metrics get "/metrics"
    put_metrics put "/metrics"
    see get "/see"
    signal put "/signal"
    plugin post "/plugin"
    drive post "/drive"
    stop post "/stop"
    get_test get "/tests/{id}"
    delete_test delete "/tests/{id}"
}

#[utoipa::path(get, path = "/metrics/long", responses((status = 200)))]
async fn long() -> String {
    "x".repeat(LONG)
}

/// Says how long the body is.
#[utoipa::path(post, path = "/do", responses((status = 200, body = Length)))]
async fn length(body: String) -> String {
    body.len().to_string()
}

#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // Only for the documentation.
struct Length(usize);

#[utoipa::path(put, path = "/own", responses((status = 200)))]
async fn name(caller: Caller) -> String {
    let who = caller.who();
    format!("{} {}", who.name, who.user.as_deref().unwrap_or("nobody"))
}

fn undocumented_routes() -> Routes {
    use Permission::*;
    Routes::default()
        .health()
        .add(ReadMetrics, route!(get_metrics))
        .add_large(ReadMetrics, route!(long))
        .add(ReadTests, route!(see))
        .add(PushSignal, route!(signal))
        .add_large(SubmitTest, route!(length))
        .add(SubmitPlugin, route!(plugin))
        .add(ControlOwnTests, route!(name))
        // The same path for others.
        .add(ControlAnyTest, route!(put_metrics))
        // Only an agent has such a route.
        .add(DriveAgent, route!(drive))
}

fn routes() -> Routes {
    undocumented_routes().docs(Permission::ReadTests, "A service")
}

fn start(mut service: Service, change: impl FnOnce(&mut Service)) -> SocketAddr {
    change(&mut service);
    serve(service, routes())
}

fn serve(service: Service, routes: Routes) -> SocketAddr {
    let addr = service.local_addr().unwrap();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        runtime.unwrap().block_on(service.serve(routes))
    });
    addr
}

fn bind(port: Port) -> Service {
    let mut service = Service::bind(port, "127.0.0.1:0", access()).unwrap();
    // This machine can have a lot to do. Tests about this set it.
    service.guard.limits.stuck = Duration::from_secs(3600);
    service
}

fn service() -> SocketAddr {
    start(bind(Port::LeaderServer), |_| ())
}

fn only_metrics(port: Port) -> SocketAddr {
    let service = Service::bind_metrics(port, "127.0.0.1:0", access()).unwrap();
    start(service, |_| ())
}

type Connection = StreamOwned<ClientConnection, TcpStream>;

/// Until the client is through its handshake. The service may not have looked at its
/// certificate yet.
fn shake_hands(mut stream: Connection) -> Connection {
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock).unwrap();
    }
    stream
}

/// The handshake begins when something is sent.
fn connect(addr: SocketAddr, kind: Option<&str>) -> Connection {
    connect_with(addr, CA.client_config(kind))
}

fn connect_with(addr: SocketAddr, config: impl Into<Arc<ClientConfig>>) -> Connection {
    let stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    // It could grow to many megabytes.
    let socket = socket2::SockRef::from(&stream);
    socket.set_recv_buffer_size(128 << 10).unwrap();
    let connection = ClientConnection::new(config.into(), "localhost".try_into().unwrap());
    StreamOwned::new(connection.unwrap(), stream)
}

/// Send this and return everything that comes back.
fn exchange(addr: SocketAddr, kind: &str, sent: &str) -> String {
    let mut stream = connect(addr, Some(kind));
    // The service may have had enough before the end.
    let _ = stream.write_all(sent.as_bytes());
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    String::from_utf8(answer).unwrap()
}

fn status(addr: SocketAddr, kind: &str, request: &str, headers: &str, body: &str) -> u16 {
    let host = match headers.contains("Host:") {
        true => "",
        false => "Host: 127.0.0.1\r\n",
    };
    let length = match body.is_empty() {
        true => String::new(),
        false => format!("Content-Length: {}\r\n", body.len()),
    };
    let head = format!("{request} HTTP/1.1\r\n{host}{headers}{length}Connection: close\r\n\r\n");
    let answer = exchange(addr, kind, &(head + body));
    let status = answer
        .split(' ')
        .nth(1)
        .unwrap_or_else(|| panic!("{answer:?}"));
    status.parse().unwrap()
}

#[test]
fn everything_needs_its_permission() {
    let addr = service();
    let kinds = [METRICS, VIEWER, SIGNAL, SUBMITTER, OPERATOR];
    for (request, expected) in [
        ("GET /health", [200, 200, 403, 200, 200]),
        ("GET /docs", [403, 200, 403, 200, 200]),
        ("GET /metrics", [200, 200, 403, 200, 200]),
        ("HEAD /metrics", [200, 200, 403, 200, 200]),
        ("GET /see", [403, 200, 403, 200, 200]),
        ("PUT /signal", [403, 403, 200, 403, 200]),
        ("POST /do", [403, 403, 403, 200, 200]),
        ("POST /plugin", [403, 403, 403, 403, 200]),
        ("PUT /own", [403, 403, 403, 200, 200]),
        ("PUT /metrics", [403, 403, 403, 403, 200]),
        ("POST /drive", [403; 5]),
        // Nothing is there, but whoever may do nothing is refused all the same.
        ("GET /unknown", [404; 5]),
        ("GET /metrics/", [404; 5]),
        ("GET //metrics", [404; 5]),
        ("POST /unknown", [404; 5]),
        ("DELETE /see", [405; 5]),
        ("DELETE /health", [405; 5]),
    ] {
        let status = |kind| status(addr, kind, request, "", "");
        for nobody in [NOBODY, LEADER, "agent", "server"] {
            assert_eq!(status(nobody), 403, "{nobody}: {request}");
        }
        assert_eq!(kinds.map(status), expected, "{request}");
    }
}

/// An operator has nearly all permissions. So this is about clients with just one.
#[test]
fn a_route_needs_the_permission_that_it_names_and_no_other() {
    let guard = Arc::new(bind(Port::LeaderServer).guard);
    let router = routes().into_router(guard.clone());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let connections = Connections::default();
    let address: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let slot = connections.admit(address.ip(), &guard.limits);
    let list = routes().list();
    let mut tried = HashSet::new();
    for (port, kind) in [
        (Port::LeaderServer, Kind::Operator),
        (Port::Agent, Kind::Leader),
    ] {
        let certificate = CA.client(&[&format!("netanvil:{kind}:x")]).0;
        for &permission in kind.permissions() {
            tried.insert(permission);
            let only = Some(permission);
            let client = Rules { port, only }.client(address, [certificate.clone()].into());
            let peer = Peer {
                client: client.into(),
                place: slot.place.clone(),
                service: guard.tls.clone(),
            };
            for route in &list {
                let request = Request::builder()
                    .method(&route.method)
                    .uri(&route.path)
                    .header("Host", "x")
                    .extension(peer.clone())
                    .body(Body::empty());
                let answer = router.clone().oneshot(request.unwrap());
                let status = runtime.block_on(answer).unwrap().status();
                let expected = match permission == route.permission {
                    true => 200,
                    false => 403,
                };
                assert_eq!(status, expected, "{route:?} with {permission:?}");
            }
        }
    }
    let all = Kind::ALL.iter().flat_map(|kind| kind.permissions());
    assert_eq!(tried, all.copied().collect());
    assert_eq!(tried, list.iter().map(|route| route.permission).collect());
}

/// Which permissions that are is written down beside `Port`.
#[test]
fn every_kind_of_client_can_do_what_the_port_lets_it_do() {
    for port in Port::ALL {
        let addr = start(bind(port), |_| ());
        for kind in Kind::ALL {
            for route in routes().list() {
                if route.path == "/metrics/long" {
                    continue;
                }
                let request = format!("{} {}", route.method, route.path);
                let head = format!("{request} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
                let answer = exchange(addr, kind.as_str(), &head);
                let what = format!("{port:?}: {request} as {kind}: {answer}");
                if port.permissions(*kind).contains(&route.permission) {
                    assert!(answer.starts_with("HTTP/1.1 200 "), "{what}");
                } else {
                    assert!(answer.starts_with("HTTP/1.1 403 "), "{what}");
                    let is_for = route.permission.what_for();
                    let may = |kind: &Kind| port.permissions(*kind).contains(&route.permission);
                    let reason = match Kind::ALL.iter().any(may) {
                        true => format!("to {is_for} you need"),
                        false => format!("nobody can {is_for} here"),
                    };
                    assert!(answer.contains(&reason), "{what}");
                }
            }
        }
    }
}

#[test]
fn a_handler_can_ask_who_that_is() {
    for (user, expected) in [(None, "x nobody"), (Some("u-1"), "x u-1")] {
        let access = access_with(Tls::for_user(user));
        let service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
        let addr = start(service, |_| ());
        let answer = exchange(addr, SUBMITTER, "PUT /own HTTP/1.0\r\nHost: x\r\n\r\n");
        assert!(
            answer.contains(" 200 ") && answer.ends_with(&format!("\r\n\r\n{expected}")),
            "{answer}"
        );
    }
}

/// Start a service on the runtime of the test, for clients in its process.
fn serve_locally(mut service: Service) -> crate::Local {
    let local = service.local();
    tokio::spawn(service.serve(routes()));
    local
}

/// The answer to a request without a body from a client of this kind in the
/// process of the service: its status and its body, or why there is none.
async fn ask_locally(local: &crate::Local, kind: Option<&str>, request: &str) -> (u16, String) {
    let (method, path) = request.split_once(' ').unwrap();
    let uri = format!("https://localhost{path}");
    let request = Request::builder().method(method).uri(uri);
    let tls = CA.client_config(kind).into();
    match local
        .request(tls, request.body(Body::empty()).unwrap())
        .await
    {
        Ok(answer) => {
            let body = String::from_utf8(answer.body().to_vec()).unwrap();
            (answer.status().as_u16(), body)
        }
        Err(e) => (0, e.to_string()),
    }
}

/// The tests of other crates use services like this, on a clock that they have
/// paused: it only stands still if nothing waits for anything outside the
/// process.
#[tokio::test(start_paused = true)]
async fn a_client_in_the_process_of_a_service_is_checked_like_any_other() {
    let started = tokio::time::Instant::now();
    let local = serve_locally(bind(Port::LeaderServer));
    for (request, expected) in [
        ("GET /see", [403, 200, 403, 200]),
        ("PUT /signal", [403, 403, 200, 200]),
        ("PUT /own", [403, 403, 403, 200]),
        ("POST /drive", [403; 4]),
        ("GET /unknown", [403, 404, 404, 404]),
        ("DELETE /see", [403, 405, 405, 405]),
    ] {
        for (kind, expected) in [LEADER, VIEWER, SIGNAL, OPERATOR].into_iter().zip(expected) {
            let (status, body) = ask_locally(&local, Some(kind), request).await;
            assert_eq!(status, expected, "{kind}: {request}: {body}");
        }
    }
    // Its name, and that its certificate is not that of a user.
    let name = ask_locally(&local, Some(SUBMITTER), "PUT /own").await;
    assert_eq!(name, (200, "x nobody".to_owned()));
    let (status, why) = ask_locally(&local, None, "GET /health").await;
    assert_eq!(status, 0, "{why}");
    assert_eq!(started.elapsed(), Duration::ZERO);
}

/// As over the network. A leader tells its agents apart by it.
#[tokio::test(start_paused = true)]
async fn a_client_in_the_process_of_a_service_sees_its_certificate() {
    let shown = async |local: &crate::Local| {
        let request = Request::get("https://localhost/see").body(Body::empty());
        let tls = CA.client_config(Some(VIEWER)).into();
        let answer = local.request(tls, request.unwrap()).await.unwrap();
        assert_eq!(answer.status(), 200);
        let shown = answer.extensions().get::<crate::ShownCertificate>();
        shown.cloned().expect("the answer does not have it")
    };
    // Each has a certificate of its own.
    let one = serve_locally(bind(Port::LeaderServer));
    let other = serve_locally(bind(Port::LeaderServer));
    let first = shown(&one).await;
    assert_eq!(shown(&one).await, first);
    assert_ne!(shown(&other).await, first);

    // It is what the client has checked: of this CA, and for the name in the request.
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier =
        rustls::client::WebPkiServerVerifier::builder_with_provider(CA.roots(), provider);
    let verifier = verifier.build().unwrap();
    let check = |name: &'static str| {
        rustls::client::danger::ServerCertVerifier::verify_server_cert(
            &*verifier,
            &CertificateDer::from(first.0.clone()),
            &[],
            &name.try_into().unwrap(),
            &[],
            rustls::pki_types::UnixTime::now(),
        )
    };
    assert!(check("localhost").is_ok());
    assert!(check("elsewhere").is_err());
}

/// Another service can have a certificate of the same CA.
#[tokio::test]
async fn a_connection_is_only_open_with_the_certificate_for_its_host() {
    let addr = service();
    let config = CA.client_config(Some(OPERATOR)).into();
    let connector = Connector::new(config, Connector::PATIENCE);
    let open = async |host| {
        let url = format!("https://{host}:{}/tests", addr.port());
        connector.open(&url.parse().unwrap()).await
    };
    let stream = open("localhost").await.unwrap();
    assert!(stream.tls().peer_certificates().is_some());
    let Err(NotOpen::Failed(error)) = open("127.0.0.1").await else {
        panic!("this is not the name in the certificate");
    };
    let error = causes(&*error).next();
    assert!(
        matches!(error, Some(rustls::Error::InvalidCertificate(_))),
        "{error:?}"
    );
}

/// Their connections take places like those from the network.
#[tokio::test(start_paused = true)]
async fn a_client_in_the_process_of_a_service_needs_a_place() {
    #[utoipa::path(get, path = "/see", responses((status = 200)))]
    async fn wait(State((begin, go_on)): State<(Arc<Notify>, Arc<Notify>)>) {
        begin.notify_one();
        go_on.notified().await;
    }
    let (begin, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let routes = Routes::default()
        .add(Permission::ReadTests, route!(wait))
        .with_state((begin.clone(), go_on.clone()));
    let mut service = bind(Port::LeaderServer);
    service.guard.limits.connections = 1;
    let local = service.local();
    tokio::spawn(service.serve(routes));

    let first = local.clone();
    let first = tokio::spawn(async move { ask_locally(&first, Some(VIEWER), "GET /see").await.0 });
    begin.notified().await;
    assert_eq!(ask_locally(&local, Some(VIEWER), "GET /see").await.0, 503);
    go_on.notify_one();
    assert_eq!(first.await.unwrap(), 200);
    // The clock goes on when the service has seen that the connection is closed.
    tokio::time::sleep(Duration::from_millis(1)).await;
    go_on.notify_one();
    assert_eq!(ask_locally(&local, Some(VIEWER), "GET /see").await.0, 200);
}

#[test]
fn a_handler_can_ask_from_where_a_request_comes() {
    #[utoipa::path(get, path = "/metrics", responses((status = 200)))]
    async fn from(ClientAddress(address): ClientAddress) -> String {
        address.to_string()
    }
    let routes = Routes::default().add(Permission::ReadMetrics, route!(from));
    let addr = serve(bind(Port::LeaderServer), routes);
    let answer = exchange(addr, METRICS, "GET /metrics HTTP/1.0\r\nHost: x\r\n\r\n");
    assert!(answer.ends_with("\r\n\r\n127.0.0.1"), "{answer}");
}

/// A service on `[::]` sees clients with IPv4 like this. Not every machine has IPv6, so there
/// is no connection here.
#[test]
fn an_ipv4_address_looks_like_one_on_every_service() {
    let address: SocketAddr = "[::ffff:192.0.2.1]:4000".parse().unwrap();
    let limits = Limits::default();
    let rules = Rules {
        port: Port::Agent,
        only: None,
    };
    let peer = Peer {
        client: rules.client(address, [].into()).into(),
        place: Connections::default()
            .admit(address.ip(), &limits)
            .place
            .clone(),
        service: Tls::new(),
    };
    let request = Request::builder().extension(peer).body(()).unwrap();
    let mut parts = request.into_parts().0;
    let runtime = tokio::runtime::Builder::new_current_thread().build();
    let found = ClientAddress::from_request_parts(&mut parts, &());
    let ClientAddress(found) = runtime.unwrap().block_on(found).unwrap();
    assert_eq!(found.to_string(), "192.0.2.1");
}

/// Others can warn people then, before nobody can reach the service any more.
#[test]
fn a_service_tells_when_its_certificate_ends() {
    #[utoipa::path(get, path = "/metrics", responses((status = 200)))]
    async fn ends(own: OwnCertificate) -> String {
        let leader = UNIX_EPOCH + Duration::from_secs(1_900_000_000);
        own.exposition(&[(Kind::Leader, leader)])
    }
    let routes = Routes::default().add(Permission::ReadMetrics, route!(ends));
    let addr = serve(bind(Port::LeaderServer), routes);
    let answer = exchange(addr, METRICS, "GET /metrics HTTP/1.0\r\nHost: x\r\n\r\n");
    let expected = "\r\n\r\n\
        # HELP netanvil_certificate_end_timestamp_seconds When a certificate that is in use here \
        ends.\n\
        # TYPE netanvil_certificate_end_timestamp_seconds gauge\n\
        netanvil_certificate_end_timestamp_seconds{kind=\"server\"} 2000000000\n\
        netanvil_certificate_end_timestamp_seconds{kind=\"leader\"} 1900000000\n";
    assert!(answer.ends_with(expected), "{answer}");
}

/// The lines in a file, once there are as many.
fn lines(path: &std::path::Path, count: usize) -> Vec<serde_json::Value> {
    let started = Instant::now();
    loop {
        let text = std::fs::read_to_string(path).unwrap();
        let lines: Vec<_> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        if lines.len() >= count {
            return lines;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "{text}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn changes_and_refusals_are_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit");
    let mut service = bind(Port::LeaderServer);
    service.set_audit(Audit::to(path.clone()).unwrap());
    #[utoipa::path(post, path = "/tests", responses((status = 200)))]
    async fn new() -> (axum::Extension<About>, &'static str) {
        (axum::Extension(About::Test("t-9".into())), "ok")
    }
    use Permission::*;
    let routes = Routes::default()
        .add(ReadTests, route!(get_test))
        .add(SubmitTest, route!(new))
        .add(ControlOwnTests, route!(delete_test));
    let addr = serve(service, routes);
    for (kind, request, headers, expected) in [
        (SUBMITTER, "GET /tests/t-9", "", 200),
        (SUBMITTER, "POST /tests", "", 200),
        (SUBMITTER, "DELETE /tests/t-9", "", 200),
        (VIEWER, "DELETE /tests/t-9", "", 403),
        (METRICS, "GET /tests/t-9", "", 403),
        (NOBODY, "GET /unknown", "", 403),
        (
            OPERATOR,
            "GET /tests/t-9",
            "Origin: http://elsewhere.example\r\n",
            403,
        ),
    ] {
        assert_eq!(
            status(addr, kind, request, headers, ""),
            expected,
            "{request}"
        );
    }
    let lines: Vec<_> = lines(&path, 6)
        .iter()
        .map(|line| {
            let text = |name: &str| line[name].as_str().unwrap_or("-").to_owned();
            let who = format!("{} {}", text("kind"), text("permission"));
            let what = format!("{} {} {}", text("method"), text("path"), text("test"));
            (who, what, line["status"].as_u64().unwrap())
        })
        .collect();
    let expected = [
        ("submitter submit_test", "POST /tests t-9", 200),
        ("submitter control_own_tests", "DELETE /tests/t-9 t-9", 200),
        ("viewer control_own_tests", "DELETE /tests/t-9 t-9", 403),
        ("metrics read_tests", "GET /tests/t-9 t-9", 403),
        ("- -", "GET /unknown -", 403),
        ("operator -", "GET /tests/t-9 -", 403),
    ];
    assert_eq!(
        lines,
        expected.map(|(who, what, status)| (who.into(), what.into(), status))
    );
}

/// Each change has a line in the audit log, so there have to be limits for those. A test can
/// be ended whatever else somebody has done, and programs send signals all the time.
#[test]
fn a_person_can_only_make_so_many_changes_within_a_minute() {
    #[utoipa::path(put, path = "/conflict", responses((status = 200)))]
    async fn conflict() -> Refused {
        Refused::conflict("not now")
    }
    #[utoipa::path(delete, path = "/hold", responses((status = 200)))]
    async fn already_done() -> impl axum::response::IntoResponse {
        (About::nothing_unless(false), "ok")
    }
    let routes = || {
        use Permission::*;
        Routes::default()
            .add(ReadTests, route!(see))
            .add(PushSignal, route!(signal))
            .add_large(SubmitTest, route!(length))
            .add(ControlOwnTests, route!(name))
            .add(ControlOwnTests, route!(conflict))
            .add_end(ControlOwnTests, route!(stop))
            .add_end(ControlOwnTests, route!(already_done))
    };
    let dir = tempfile::tempdir().unwrap();
    // Without a login, the name says who somebody is, and with one it is the ID.
    let users: [(Box<UserOf>, _); 2] = [
        (Box::new(|_| None), ["operator:ann"; 2]),
        (
            Box::new(|_| Some("1".into())),
            ["operator:ann", "operator:amy"],
        ),
    ];
    for (n, (users, [ann, again])) in users.into_iter().enumerate() {
        let access = access_with(Tls::for_users(users));
        let mut service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
        let path = dir.path().join(n.to_string());
        service.set_audit(Audit::to(path.clone()).unwrap());
        service.guard.limits.changes = 3;
        let addr = serve(service, routes());
        let status = |kind, request| status(addr, kind, request, "", "");
        // They change nothing.
        for _ in 0..5 {
            assert_eq!(status(ann, "PUT /conflict"), 409);
        }
        assert_eq!(status(ann, "PUT /own"), 200);
        assert_eq!(status(again, "POST /do"), 200);
        assert_eq!(status(ann, "PUT /own"), 200);
        // It does not help to come with another certificate.
        for kind in [ann, again] {
            for request in ["PUT /own", "POST /do", "PUT /conflict"] {
                assert_eq!(status(kind, request), 429, "{kind} {request}");
            }
        }
        let request = "PUT /own HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
        let refused = exchange(addr, ann, request).to_lowercase();
        let (_, wait) = refused.split_once("retry-after: ").unwrap();
        let (wait, _) = wait.split_once("\r\n").unwrap();
        assert!((30..=60).contains(&wait.parse::<u32>().unwrap()), "{wait}");
        assert!(
            refused.contains(&format!("try again in {wait} s")),
            "{refused}"
        );

        // Always with the same certificate.
        let config = Arc::new(CA.client_config(Some(ann)));
        let send = |request: &&str| {
            let mut stream = connect_with(addr, config.clone());
            let head = format!("{request} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
            stream.write_all(head.as_bytes()).unwrap();
            let mut answer = String::new();
            let _ = stream.read_to_string(&mut answer);
            assert!(answer.starts_with("HTTP/1.1 200 "), "{request}: {answer}");
        };
        for _ in 0..5 {
            ["PUT /signal", "DELETE /hold", "POST /stop", "GET /see"]
                .iter()
                .for_each(&send);
        }
        if n == 0 {
            assert_eq!(status("operator:bob", "PUT /own"), 200);
        }
        // Also beyond the limit, each stop has a line of its own. That of the signals comes
        // later.
        let lines = lines(&path, 3 + 5 + 1 + usize::from(n == 0));
        let of = |path: &str| lines.iter().filter(|line| line["path"] == path).count();
        assert_eq!((of("/stop"), of("/hold"), of("/signal")), (5, 0, 1));
    }
}

/// Not even the same connection is lost, and the record says what somebody has tried.
#[test]
fn a_mistake_in_a_handler_costs_one_request() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit");
    let mut service = bind(Port::LeaderServer);
    service.set_audit(Audit::to(path.clone()).unwrap());
    #[utoipa::path(post, path = "/do", responses((status = 200)))]
    async fn mistake(body: String) {
        assert_eq!(body, "", "a mistake");
    }
    let routes = Routes::default().add(Permission::SubmitTest, route!(mistake));
    let mut client = connect(serve(service, routes), Some(OPERATOR));
    let error = "the service has made a mistake, which its log describes";
    let answers = [(500, json!(error)), (200, json!(null))];
    for (body, (status, _)) in ["{}", ""].into_iter().zip(&answers) {
        let request = format!(
            "POST /do HTTP/1.1\r\nHost: x\r\n{JSON}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let answer = ask(&mut client, &request).unwrap();
        assert!(answer.contains(&format!(" {status} ")), "{answer}");
    }
    for (line, (status, error)) in lines(&path, 2).iter().zip(answers) {
        assert_eq!((&line["status"], &line["error"]), (&json!(status), &error));
    }
}

#[test]
fn a_change_is_recorded_even_if_the_client_hangs_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit");
    let mut service = bind(Port::LeaderServer);
    service.set_audit(Audit::to(path.clone()).unwrap());
    let (begin, begun) = mpsc::channel();
    let go_on = Arc::new(Notify::new());
    let wait = go_on.clone();
    #[utoipa::path(post, path = "/slow", responses((status = 200)))]
    async fn slow(State((begin, wait)): State<(Sender<()>, Arc<Notify>)>) {
        begin.send(()).unwrap();
        wait.notified().await;
    }
    let routes = Routes::default().add(Permission::SubmitTest, route!(slow));
    let routes = routes.with_state((begin, wait));
    let mut client = connect(serve(service, routes), Some(OPERATOR));
    client
        .write_all(b"POST /slow HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    begun.recv().unwrap();
    drop(client);
    // So that the service has noticed that.
    std::thread::sleep(Duration::from_millis(300));
    go_on.notify_one();
    assert_eq!(lines(&path, 1)[0]["path"], "/slow");
}

/// The same certificates are worth something else there.
#[test]
fn an_agent_is_not_the_api_of_a_leader() {
    let addr = start(bind(Port::Agent), |_| ());
    for (request, leader, metrics) in [
        ("GET /see", 403, 403),
        ("POST /do", 403, 403),
        ("POST /drive", 200, 403),
        // A leader asks for what it needs itself.
        ("GET /metrics", 403, 200),
        ("GET /unknown", 404, 404),
    ] {
        let status = |kind| status(addr, kind, request, "", "");
        assert_eq!(status(LEADER), leader, "{request}");
        assert_eq!(status(METRICS), metrics, "{request}");
        assert_eq!(status(OPERATOR), 403, "{request}");
    }
}

#[test]
fn a_service_for_metrics_has_nothing_else() {
    for (port, operator) in [
        (Port::Agent, 403),
        (Port::Test, 200),
        (Port::LeaderServer, 200),
    ] {
        let addr = only_metrics(port);
        for path in ["/metrics", "/health"] {
            let see = |kind| status(addr, kind, &format!("GET {path}"), "", "");
            assert_eq!(see(METRICS), 200, "{path}");
            assert_eq!(see(OPERATOR), operator, "{path}");
            for nobody in [NOBODY, LEADER, SIGNAL] {
                assert_eq!(see(nobody), 403, "{nobody}: {path}");
            }
        }
        for request in ["GET /docs", "GET /see", "POST /do", "GET /other"] {
            assert_eq!(status(addr, METRICS, request, "", ""), 404, "{request}");
        }
        assert_eq!(status(addr, METRICS, "PUT /metrics", "", ""), 405);
    }
}

/// Without a certificate, there is not even an answer. The reason gets to those who
/// have sent much more by then.
#[test]
fn nobody_can_talk_to_a_service_without_a_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit");
    let audit = Audit::to(path.clone()).unwrap();
    let addr = start(bind(Port::LeaderServer), |service| service.set_audit(audit));
    let request = format!(
        "GET /health HTTP/1.1\r\nHost: x\r\n\r\n{}",
        "x".repeat(1 << 20)
    );
    let refused = |config: ClientConfig| {
        let stream = TcpStream::connect(addr).unwrap();
        let name = "localhost".try_into().unwrap();
        let connection = ClientConnection::new(config.into(), name).unwrap();
        let mut stream = StreamOwned::new(connection, stream);
        let mut answer = String::new();
        let sent = stream.write_all(request.as_bytes());
        let error = sent.and_then(|()| stream.read_to_string(&mut answer));
        assert_eq!(answer, "");
        error.unwrap_err().to_string()
    };
    let with = |(certificate, key): (_, Key)| {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(CA.roots())
            .with_client_auth_cert(vec![certificate], key.into());
        config.unwrap()
    };
    let mark = ["netanvil:operator:x"];
    let of_a_service = CA.sign(vec![], rcgen::ExtendedKeyUsagePurpose::ServerAuth);
    for (config, reason) in [
        (CA.client_config(None), "CertificateRequired"),
        // The CA of the service has the first of these names, but another key.
        (with(Ca::new().client(&mark)), "DecryptError"),
        (with(Ca::named("another CA").client(&mark)), "UnknownCA"),
        (CA.client_config(None), "CertificateRequired"),
        (with(of_a_service), "UnsupportedCertificate"),
    ] {
        let error = refused(config);
        assert!(error.contains(reason), "{error}");
    }
    // Two of them are like one before, so they are only counted.
    let expected = [
        "the certificate comes from another CA",
        "the certificate is not for a client",
        "there was no certificate",
    ];
    let mut lines = lines(&path, expected.len());
    assert_eq!(lines.len(), expected.len(), "{lines:?}");
    lines.sort_by_key(|line| line["error"].to_string());
    for (line, expected) in lines.iter().zip(expected) {
        assert_eq!(line["error"], expected);
        let address: SocketAddr = line["address"].as_str().unwrap().parse().unwrap();
        assert!(address.ip().is_loopback());
        // Nobody has asked for anything, and nobody knows who that was.
        for unknown in ["name", "kind", "serial", "method", "path", "test", "status"] {
            assert!(line[unknown].is_null(), "{unknown}: {line}");
        }
    }
}

/// Whoever can only look sends nothing that has to be received.
#[test]
fn a_service_reads_no_bodies_from_those_who_only_look() {
    let head = |path: &str| {
        let length = "Content-Length: 60000000\r\n";
        format!("POST {path} HTTP/1.1\r\nHost: x\r\n{JSON}{length}\r\n")
    };
    for (addr, cases) in [
        (only_metrics(Port::Test), [("/metrics", 405), ("/do", 404)]),
        (service(), [("/metrics", 405), ("/do", 403)]),
    ] {
        for (path, status) in cases.into_iter().chain([("/other", 404)]) {
            // The body never comes, but the answer does.
            let started = Instant::now();
            let answer = exchange(addr, METRICS, &head(path));
            assert!(answer.contains(&format!(" {status} ")), "{answer}");
            assert!(started.elapsed() < Duration::from_secs(10));
        }
    }
}

#[test]
fn a_refusal_says_what_is_missing() {
    let addr = service();
    for (kind, reason) in [
        (NOBODY, "does not say who has it"),
        (
            METRICS,
            "of kind submitter or operator, and yours is of kind metrics (x)",
        ),
        (
            LEADER,
            "of kind submitter or operator, and yours is of kind leader (x)",
        ),
    ] {
        let answer = exchange(addr, kind, "POST /do HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        assert!(answer.contains(reason), "{answer}");
        assert!(answer.contains(r#""ok":false"#), "{answer}");
    }
}

/// A client that is allowed to send something has sent it before it reads the
/// answer.
#[test]
fn a_connection_can_be_used_after_a_wrong_path() {
    let mut stream = connect(service(), Some(OPERATOR));
    let body = format!("{JSON}Content-Length: 2\r\n\r\n{{}}");
    for (request, rest, status) in [
        ("POST /other", body.as_str(), " 404 "),
        ("DELETE /do", &body, " 405 "),
        ("GET /see", "\r\n", " 200 "),
    ] {
        let sent = format!("{request} HTTP/1.1\r\nHost: x\r\n{rest}");
        let answer = ask(&mut stream, &sent).unwrap();
        assert!(answer.contains(status), "{request}: {answer}");
    }
}

#[test]
fn a_request_names_one_host() {
    let addr = service();
    let see = |host: &str| {
        let headers = format!("Host: {host}\r\n");
        status(addr, OPERATOR, "GET /see", &headers, "")
    };
    for valid in ["127.0.0.1:9090", "[::1]:9090", "leader.example"] {
        assert_eq!(see(valid), 200, "{valid}");
    }
    for invalid in ["", "localhost\r\nHost: localhost", "x@localhost"] {
        assert_eq!(see(invalid), 400, "{invalid}");
    }
    // Two names for one request.
    let request = "GET http://elsewhere.example/see";
    let answer = status(addr, OPERATOR, request, "Host: localhost\r\n", "");
    assert_eq!(answer, 400);
    let missing = exchange(addr, OPERATOR, "GET /see HTTP/1.0\r\n\r\n");
    assert!(missing.contains(" 400 "), "{missing}");
}

/// Also by what axum does before a handler, whose own errors are plain text.
#[test]
fn a_wrong_address_is_refused_like_everything_else() {
    #[derive(serde::Deserialize, utoipa::IntoParams)]
    struct Limit {
        limit: Option<usize>,
    }
    #[utoipa::path(get, path = "/of/{id}", params(Limit), responses((status = 200)))]
    async fn list(Path(id): Path<String>, Query(q): Query<Limit>) -> String {
        format!("{} of {id}", q.limit.unwrap_or(0))
    }
    let routes = Routes::default().add(Permission::ReadTests, route!(list));
    let documentation = serde_json::to_value(routes.documentation()).unwrap();
    let operation = &documentation["paths"]["/of/{id}"]["get"];
    let schema = &operation["responses"]["400"]["content"]["application/json"]["schema"];
    assert_eq!(schema["$ref"], "#/components/schemas/ApiResponse");
    assert_eq!(operation["parameters"][0]["name"], "limit");
    assert_eq!(operation["parameters"][1]["name"], "id");
    let schemas = &documentation["components"]["schemas"];
    assert!(schemas["ApiResponse"].is_object());

    let addr = serve(bind(Port::LeaderServer), routes);
    let get = |path| {
        let request = format!("GET {path} HTTP/1.0\r\nHost: x\r\n\r\n");
        exchange(addr, VIEWER, &request)
    };
    assert!(get("/of/a?limit=3").ends_with("\r\n\r\n3 of a"));
    for path in ["/of/a?limit=x", "/of/a?limit=1&limit=2", "/of/%ff"] {
        let answer = get(path);
        let (header, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(header.contains(" 400 "), "{path}: {answer}");
        let body: ApiResponse = serde_json::from_str(body).unwrap();
        assert!(!body.ok && body.error.is_some(), "{path}: {answer}");
    }
}

/// The browser of somebody with a certificate adds it by itself.
#[test]
fn other_web_sites_cannot_use_a_service() {
    let access = Access {
        allowed_hosts: vec!["Dashboard.example".into()],
        ..access()
    };
    let service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
    let addr = start(service, |_| ());
    let post = |headers: &str, body| status(addr, OPERATOR, "POST /do", headers, body);
    let host = "Host: localhost:9090\r\n";
    for (origin, expected) in [
        ("https://localhost:9090", 200),
        ("https://dashboard.example", 200),
        ("https://localhost:3000", 403),
        ("https://elsewhere.example", 403),
        ("null", 403),
        ("", 403),
    ] {
        let headers = format!("{host}Origin: {origin}\r\n");
        assert_eq!(post(&headers, ""), expected, "{origin}");
    }
    assert_eq!(post(JSON, "{}"), 200);
    assert_eq!(
        post("Content-Type: Application/JSON; charset=utf-8\r\n", "{}"),
        200
    );
    for content_type in [
        "",
        "Content-Type: text/plain\r\n",
        "Content-Type: application/x-www-form-urlencoded\r\n",
        "Content-Type: text/plain; application/json\r\n",
        "Content-Type: application/json\r\nContent-Type: text/plain\r\n",
    ] {
        assert_eq!(post(content_type, "{}"), 415, "{content_type}");
    }
    assert_eq!(post("Content-Type: text/plain\r\n", ""), 415);
}

#[test]
fn pages_are_not_of_the_same_origin_as_the_service() {
    let request = "GET /docs HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    let answer = exchange(service(), OPERATOR, request);
    let policy = "content-security-policy: sandbox allow-scripts";
    assert!(answer.contains(policy), "{answer}");
    let (header, page) = answer.split_once("\r\n\r\n").unwrap();
    assert!(!header.contains("allow-same-origin"));
    assert!(!header.to_lowercase().contains("access-control-allow"));

    // The script can neither load nor send anything.
    let (_, policy) = header.split_once("content-security-policy: ").unwrap();
    let policy: Vec<_> = policy.lines().next().unwrap().split("; ").collect();
    assert!(policy.contains(&"default-src 'none'"), "{policy:?}");
    let (_, script) = page.split_once("src=\"").unwrap();
    let (script, _) = script.split_once('"').unwrap();
    let (_, inline) = page.split_once("<script>").unwrap();
    let (inline, _) = inline.split_once("</script>").unwrap();
    let hash = ring::digest::digest(&ring::digest::SHA256, inline.as_bytes());
    let hash = base64::engine::general_purpose::STANDARD.encode(hash);
    // Any other script would not run, nor would this one after a change.
    let only_script = format!("script-src 'sha256-{hash}' {script}");
    assert!(policy.contains(&only_script.as_str()), "{policy:?}");
    let others = policy.iter().filter(|part| part.contains("-src "));
    let others: Vec<_> = others.filter(|part| **part != only_script).collect();
    assert_eq!(
        others,
        [
            &"default-src 'none'",
            &"style-src 'unsafe-inline'",
            &"img-src data:",
            &"font-src data:"
        ]
    );
    // Nor does it offer to.
    let (_, settings) = page.split_once("data-configuration='").unwrap();
    let (settings, _) = settings.split_once('\'').unwrap();
    let settings: serde_json::Value = serde_json::from_str(settings).unwrap();
    assert_eq!(
        settings,
        json!({
            "agent": {"disabled": true},
            "mcp": {"disabled": true},
            "showDeveloperTools": "never",
            "telemetry": false,
            "withDefaultFonts": false,
            "hideClientButton": true,
            "hideTestRequestButton": true,
            "documentDownloadType": "none",
        })
    );

    // Without an origin, there is no storage either, and the script needs one.
    let at = |text: &str| page.find(text).unwrap_or_else(|| panic!("no {text:?}"));
    let from_elsewhere = at("src=");
    let storage = at(r#"["localStorage", "sessionStorage"]"#);
    assert!(storage < from_elsewhere && at("Object.defineProperty(window") < from_elsewhere);

    // It is one that somebody has looked at.
    assert_eq!(page.matches("src=").count(), 1);
    let (tag, _) = page[from_elsewhere..].split_once('>').unwrap();
    let (_, version) = tag.split_once("/@scalar/api-reference@").unwrap();
    let (version, file) = version.split_once('/').unwrap();
    let numbers: Vec<_> = version.split('.').map(str::parse::<u32>).collect();
    assert!(
        numbers.len() == 3 && numbers.iter().all(Result::is_ok),
        "{version}"
    );
    assert!(file.starts_with("dist/browser/standalone.js\""), "{file}");
    let (_, hash) = tag.split_once("integrity=\"sha384-").unwrap();
    assert_eq!(hash.find('"'), Some(64), "{hash}");
    assert!(tag.contains("crossorigin=\"anonymous\""), "{tag}");
}

/// A text can contain anything, but does not end the element that it is in.
#[test]
fn the_page_shows_texts_as_they_are() {
    let texts = "a </script><script>alert(1)</script> $title";
    let mut documentation = OpenApi::new(Info::new(texts, "1"), Paths::new());
    documentation.info.description = Some("<!--".into());
    let page = crate::route::page("A service", &documentation);
    assert!(page.contains("<title>A service</title>"));
    let (_, shown) = page.split_once("}'>").unwrap();
    let (shown, _) = shown.split_once("</script>").unwrap();
    let shown: serde_json::Value = serde_json::from_str(shown).unwrap();
    assert_eq!(shown, serde_json::to_value(documentation).unwrap());
}

#[test]
fn a_body_is_only_read_with_the_permission() {
    let addr = service();
    let post = |length: usize| {
        format!("POST /do HTTP/1.1\r\nHost: x\r\n{JSON}Content-Length: {length}\r\n\r\n")
    };
    // The body never comes, but the answer does.
    let started = Instant::now();
    for kind in [NOBODY, SIGNAL] {
        let refused = exchange(addr, kind, &post(1000));
        assert!(refused.contains(" 403 "), "{refused}");
    }
    let large = exchange(addr, OPERATOR, &post(MAX_BODY_BYTES + 1));
    assert!(large.contains(" 413 "), "{large}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// Otherwise it would see a broken connection instead.
#[test]
fn whoever_sends_too_much_gets_to_know_it() {
    let mebibyte = vec![b' '; 1 << 20];
    let chunk = [b"100000\r\n".as_slice(), &mebibyte, b"\r\n"].concat();
    let length = MAX_BODY_BYTES + mebibyte.len();
    for (header, part, parts) in [
        (format!("Content-Length: {length}"), &mebibyte, 65),
        ("Transfer-Encoding: chunked".into(), &chunk, 80),
    ] {
        let mut stream = connect(service(), Some(OPERATOR));
        let head = format!("POST /do HTTP/1.1\r\nHost: x\r\n{JSON}{header}\r\n\r\n");
        stream.write_all(head.as_bytes()).unwrap();
        for _ in 0..parts {
            stream.write_all(part).unwrap();
        }
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        let answer = String::from_utf8(answer).unwrap();
        assert!(answer.contains(" 413 "), "{answer}");
        assert!(answer.contains(r#""ok":false"#), "{answer}");
    }
}

/// Work on a body begins when `begun` hears of it, and ends when `go_on` does.
#[derive(Clone)]
struct HeldUp {
    begun: Sender<usize>,
    go_on: Arc<std::sync::Mutex<mpsc::Receiver<()>>>,
}

#[utoipa::path(post, path = "/work", responses((status = 200)))]
async fn held_up(State(state): State<HeldUp>, request: Request<Body>) -> Result<String, Refused> {
    let work = move |body: axum::body::Bytes, _: &_| {
        state.begun.send(body.len()).unwrap();
        state.go_on.lock().unwrap().recv().unwrap();
        body.len().to_string()
    };
    work_on(request, work).await
}

/// A service with [`held_up`], what it has begun with, and what lets it go on.
fn with_long_work(
    limits: impl FnOnce(&mut Limits),
) -> (SocketAddr, mpsc::Receiver<usize>, Sender<()>) {
    let (begun, begins) = mpsc::channel();
    let (end, go_on) = mpsc::channel();
    let go_on = Arc::new(go_on.into());
    let mut service = bind(Port::LeaderServer);
    limits(&mut service.guard.limits);
    let routes = Routes::default()
        .health()
        .add(Permission::PushSignal, route!(put_small))
        .add_large(Permission::SubmitTest, route!(held_up))
        .with_state(HeldUp { begun, go_on });
    (serve(service, routes), begins, end)
}

/// A command, which has to be read as well.
#[utoipa::path(put, path = "/command", responses((status = 200)))]
async fn put_small(body: String) -> String {
    body.len().to_string()
}

fn post(path: &str, length: usize) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{JSON}Content-Length: \
         {length}\r\n\r\n"
    )
}

/// A body that needs a place.
const BIG: usize = 300 * 1024;

fn send_big(addr: SocketAddr, kind: &'static str) -> std::thread::JoinHandle<String> {
    let request = post("/work", BIG) + &" ".repeat(BIG);
    std::thread::spawn(move || exchange(addr, kind, &request))
}

const SOON: Duration = Duration::from_secs(20);
const A_WHILE: Duration = Duration::from_millis(300);

/// The one who controls a running test must not notice what others send.
#[test]
fn work_on_a_large_body_holds_nobody_up() {
    let (addr, begins, go_on) = with_long_work(|_| ());
    let ann = send_big(addr, "submitter:ann");
    assert_eq!(begins.recv_timeout(SOON), Ok(BIG));
    let others = ["submitter:bob", "submitter:carl"].map(|other| send_big(addr, other));
    // One after the other.
    assert!(begins.recv_timeout(A_WHILE).is_err());
    for _ in 0..3 {
        assert_eq!(status(addr, VIEWER, "GET /health", "", ""), 200);
        assert_eq!(status(addr, SIGNAL, "PUT /command", JSON, "{}"), 200);
    }
    for i in 0..3 {
        go_on.send(()).unwrap();
        if i < 2 {
            assert_eq!(begins.recv_timeout(SOON), Ok(BIG));
        }
    }
    for answer in others.into_iter().chain([ann]) {
        let answer = answer.join().unwrap();
        assert!(answer.contains(" 200 "), "{answer}");
    }
}

/// Otherwise there could be any number of them.
#[test]
fn work_keeps_its_place_when_the_client_hangs_up() {
    let (addr, begins, go_on) = with_long_work(|limits| limits.large_bodies = 1);
    let mut ann = connect(addr, Some("submitter:ann"));
    ann.write_all(post("/work", BIG).as_bytes()).unwrap();
    ann.write_all(&[b' '; BIG]).unwrap();
    assert_eq!(begins.recv_timeout(SOON), Ok(BIG));
    drop(ann);
    let bob = send_big(addr, "submitter:bob");
    assert!(begins.recv_timeout(A_WHILE).is_err());
    go_on.send(()).unwrap();
    assert_eq!(begins.recv_timeout(SOON), Ok(BIG));
    go_on.send(()).unwrap();
    assert!(bob.join().unwrap().contains(" 200 "));
}

/// Ann has begun to send, or only says so.
#[test]
fn slow_senders_do_not_keep_the_places_for_large_bodies() {
    let patience = Duration::from_secs(2);
    let (addr, _begins, go_on) = with_long_work(|limits| {
        limits.large_bodies = 2;
        limits.body = patience;
    });
    (0..10).for_each(|_| go_on.send(()).unwrap());
    let begin = |kind| {
        let mut stream = connect(addr, Some(kind));
        stream.write_all(post("/work", BIG).as_bytes()).unwrap();
        stream.flush().unwrap();
        stream
    };
    let of_ann = [(); 5].map(|()| begin("submitter:ann"));
    std::thread::sleep(A_WHILE);
    // She only has one of the two places.
    let started = Instant::now();
    let answer = send_big(addr, "submitter:bob").join().unwrap();
    assert!(answer.contains(" 200 "), "{answer}");
    assert!(started.elapsed() < patience / 2, "{:?}", started.elapsed());

    // Whoever comes when there is none waits, and small ones need none.
    let dora = begin("submitter:dora");
    std::thread::sleep(A_WHILE);
    let bob = send_big(addr, "submitter:bob");
    let small = status(addr, "submitter:carl", "POST /work", JSON, "{}");
    assert_eq!(small, 200);
    let answer = bob.join().unwrap();
    assert!(answer.contains(" 200 "), "{answer}");
    drop((of_ann, dora));
}

/// Without a place, it is not received.
#[test]
fn whoever_waits_too_long_for_a_place_gets_to_know_it() {
    let (addr, begins, go_on) = with_long_work(|limits| {
        limits.large_bodies = 1;
        limits.body = Duration::from_secs(1);
    });
    let ann = send_big(addr, "submitter:ann");
    assert_eq!(begins.recv_timeout(SOON), Ok(BIG));
    let answer = send_big(addr, "submitter:bob").join().unwrap();
    assert!(answer.contains(" 503 "), "{answer}");
    assert!(answer.contains("try again later"), "{answer}");
    // A size that is not known can be any.
    let chunked = format!(
        "POST /work HTTP/1.1\r\nHost: x\r\n{JSON}Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
    );
    let answer = exchange(addr, "submitter:bob", &chunked);
    assert!(answer.contains(" 503 "), "{answer}");
    go_on.send(()).unwrap();
    assert!(ann.join().unwrap().contains(" 200 "));
}

/// Submits something, which takes as long as [`HeldUp`] says.
#[utoipa::path(post, path = "/work", responses((status = 200)))]
async fn submit_slowly(
    State(state): State<HeldUp>,
    request: Request<Body>,
) -> Result<&'static str, Refused> {
    let submit = move |_: serde_json::Value| {
        state.begun.send(0).unwrap();
        state.go_on.lock().unwrap().recv().unwrap();
        Ok("submitted")
    };
    JsonBody::read(request, None, submit).await
}

/// The work on what others have sent can take a while.
#[test]
fn a_client_is_checked_again_when_its_turn_comes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit");
    let tls = Tls::new();
    let access = access_with(tls.clone());
    let mut service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
    service.set_audit(Audit::to(path.clone()).unwrap());
    // Ann and Bob have a place, and Carl waits for one.
    service.guard.limits.large_bodies = 2;
    let (begun, begins) = mpsc::channel();
    let (end, go_on) = mpsc::channel();
    let go_on = Arc::new(go_on.into());
    let routes = Routes::default().add_large(Permission::SubmitTest, route!(submit_slowly));
    let addr = serve(service, routes.with_state(HeldUp { begun, go_on }));
    let send = |kind: &'static str| {
        let request = post("/work", BIG) + "{}" + &" ".repeat(BIG - 2);
        std::thread::spawn(move || exchange(addr, kind, &request))
    };
    let ann = send("submitter:ann");
    assert_eq!(begins.recv_timeout(SOON), Ok(0));
    let others = ["submitter:bob", "submitter:carl"].map(send);
    std::thread::sleep(A_WHILE);
    *tls.wrong.lock().unwrap() = Some("it has been revoked");
    end.send(()).unwrap();
    // Hers was accepted before.
    assert!(ann.join().unwrap().contains(" 200 "));
    for other in others {
        let answer = other.join().unwrap();
        assert!(answer.contains(" 403 "), "{answer}");
        assert!(answer.contains("it has been revoked"), "{answer}");
    }
    assert!(begins.try_recv().is_err());
    let lines = lines(&path, 3);
    let what = |line: &serde_json::Value| {
        let [name, permission] = ["name", "permission"].map(|f| line[f].as_str().unwrap().into());
        (name, line["status"].as_u64().unwrap(), permission)
    };
    let mut all: Vec<(String, u64, String)> = lines.iter().map(what).collect();
    all.sort();
    let expected = [("ann", 200), ("bob", 403), ("carl", 403)];
    let expected = expected.map(|(name, status)| (name.into(), status, "submit_test".into()));
    assert_eq!(all, expected);
}

/// Reading a body takes a while as well.
#[test]
fn a_client_is_checked_again_when_its_body_was_read() {
    static TLS: LazyLock<Arc<Tls>> = LazyLock::new(Tls::new);
    /// Its client is not welcome any more when it was read.
    struct Slow;
    impl<'de> serde::Deserialize<'de> for Slow {
        fn deserialize<D: serde::Deserializer<'de>>(json: D) -> Result<Self, D::Error> {
            serde::de::IgnoredAny::deserialize(json)?;
            *TLS.wrong.lock().unwrap() = Some("it has been revoked");
            Ok(Self)
        }
    }
    #[utoipa::path(post, path = "/work", responses((status = 200)))]
    async fn submit(request: Request<Body>) -> Result<&'static str, Refused> {
        JsonBody::read(request, None, |_: Slow| Ok("submitted")).await
    }
    let access = access_with(TLS.clone());
    let service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
    let addr = serve(
        service,
        Routes::default().add_large(Permission::SubmitTest, route!(submit)),
    );
    let request = post("/work", BIG) + "{}" + &" ".repeat(BIG - 2);
    let answer = exchange(addr, SUBMITTER, &request);
    assert!(answer.contains(" 403 "), "{answer}");
}

/// Somebody can read an answer as slowly as they like.
#[test]
fn a_client_is_checked_again_when_it_can_get_another_large_answer() {
    let made = Made::default();
    let tls = Tls::new();
    let access = access_with(tls.clone());
    let service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
    let routes = Routes::default().add_large(Permission::ReadTests, route!(get_large));
    let addr = serve(service, routes.with_state(made.clone()));
    let request = "GET /large HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let mut first = connect(addr, Some(VIEWER));
    first.write_all(request.as_bytes()).unwrap();
    first.read_exact(&mut [0; 100]).unwrap();
    let next = std::thread::spawn(move || exchange(addr, VIEWER, request));
    std::thread::sleep(A_WHILE);
    *tls.wrong.lock().unwrap() = Some("it has been revoked");
    first.read_to_end(&mut Vec::new()).unwrap();
    let answer = next.join().unwrap();
    assert!(answer.starts_with("HTTP/1.1 403 "), "{:.200}", answer);
    assert_eq!(made.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// Whoever writes a program against a service has to know when to try again.
#[test]
fn the_documentation_has_the_answers_about_large_bodies() {
    let routes = Routes::<()>::default()
        .add(Permission::ReadTests, route!(see))
        .add(Permission::PushSignal, route!(signal))
        .add_large(Permission::SubmitTest, route!(length));
    let documentation = serde_json::to_value(routes.documentation()).unwrap();
    for (method, path, expected) in [
        ("get", "/see", [false, false]),
        ("put", "/signal", [true, false]),
        ("post", "/do", [true, true]),
    ] {
        let responses = &documentation["paths"][path][method]["responses"];
        let there = ["413", "503"].map(|status| responses.get(status).is_some());
        assert_eq!(there, expected, "{path}");
    }
}

#[test]
fn only_some_routes_accept_large_bodies() {
    let (addr, _begins, go_on) = with_long_work(|_| ());
    (0..2).for_each(|_| go_on.send(()).unwrap());
    let exact = " ".repeat(MAX_COMMAND_BYTES);
    let larger = " ".repeat(MAX_COMMAND_BYTES + 1);
    for (request, body, expected) in [
        ("PUT /command", &exact, 200),
        ("PUT /command", &larger, 413),
        ("PUT /unknown", &larger, 413),
        ("POST /work", &larger, 200),
    ] {
        let status = status(addr, OPERATOR, request, JSON, body);
        assert_eq!(status, expected, "{request}: {}", body.len());
    }
}

#[test]
fn a_large_body_cannot_have_any_number_of_values() {
    let (addr, begins, go_on) = with_long_work(|_| ());
    let most = format!("[0{}]", ",0".repeat(MAX_VALUES - 2));
    let more = format!("[0{}]", ",0".repeat(MAX_VALUES - 1));
    assert_eq!(status(addr, OPERATOR, "POST /work", JSON, &more), 413);
    assert!(begins.try_recv().is_err());
    go_on.send(()).unwrap();
    assert_eq!(status(addr, OPERATOR, "POST /work", JSON, &most), 200);
}

/// How many large answers there are, and what makes one.
type Made = Arc<std::sync::atomic::AtomicUsize>;

#[utoipa::path(get, path = "/large", responses((status = 200)))]
async fn get_large(
    State(made): State<Made>,
    answers: LargeAnswers,
) -> Result<axum::response::Response, Refused> {
    let text = move || {
        made.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(" ".repeat(LONG))
    };
    answers.make(Some(LONG as u64), text).await
}

/// They would take any amount of memory, since a client can leave them unread.
#[test]
fn a_client_gets_one_large_answer_at_a_time() {
    let made = Made::default();
    let service = bind(Port::LeaderServer);
    let routes = Routes::default().add_large(Permission::ReadTests, route!(get_large));
    let addr = serve(service, routes.with_state(made.clone()));
    let begin = move |kind| {
        let mut stream = connect(addr, Some(kind));
        // How long each one waits depends on the others and on this machine.
        stream.sock.set_read_timeout(None).unwrap();
        let request = "GET /large HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
        stream.write_all(request.as_bytes()).unwrap();
        stream
    };
    let ask = |kind| {
        let mut stream = begin(kind);
        stream.read_exact(&mut [0; 100]).unwrap();
        stream
    };
    let made = || made.load(std::sync::atomic::Ordering::SeqCst);
    let mut first = ask("viewer:ann");
    let next = std::thread::spawn(move || {
        let mut answer = Vec::new();
        begin("viewer:ann").read_to_end(&mut answer).unwrap();
        answer.len()
    });
    // Others are not concerned.
    let _bob = ask("viewer:bob");
    std::thread::sleep(A_WHILE);
    assert_eq!(made(), 2);
    let mut rest = Vec::new();
    first.read_to_end(&mut rest).unwrap();
    assert!(next.join().unwrap() > LONG);
    assert_eq!(made(), 3);
}

/// Asks for a large answer, of which nothing more is read yet.
fn ask_for_large(addr: SocketAddr) -> Connection {
    let mut stream = connect(addr, Some("viewer:ann"));
    let request = "GET /large HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    stream.write_all(request.as_bytes()).unwrap();
    stream.read_exact(&mut [0; 100]).unwrap();
    stream
}

fn with_large_answers(stuck: Duration) -> SocketAddr {
    let mut service = bind(Port::LeaderServer);
    service.guard.limits.stuck = stuck;
    let routes = Routes::default().add_large(Permission::ReadTests, route!(get_large));
    serve(service, routes.with_state(Made::default()))
}

/// How much comes until the end, and whether that is all.
fn rest(stream: &mut Connection) -> (usize, bool) {
    let mut rest = Vec::new();
    let end = stream.read_to_end(&mut rest);
    (rest.len(), end.is_ok() && rest.len() > LONG - 100)
}

/// The network of the first client is gone. The system would only notice after a quarter of
/// an hour, and until then, the client could not even see its test with a new connection.
#[test]
fn an_answer_that_does_not_move_makes_room_for_the_next_one() {
    let addr = with_large_answers(Duration::from_secs(1));
    let mut gone = ask_for_large(addr);
    for _ in 0..2 {
        assert!(rest(&mut ask_for_large(addr)).1);
    }
    let (received, is_all) = rest(&mut gone);
    assert!(!is_all && received < LONG / 2, "{received}");
}

/// The one after it waits for as long as it moves at all.
#[test]
fn a_slow_client_gets_all_of_its_answer() {
    let stuck = Duration::from_secs(3);
    let addr = with_large_answers(stuck);
    let mut slow = ask_for_large(addr);
    let next = std::thread::spawn(move || rest(&mut ask_for_large(addr)).1);
    let begin = Instant::now();
    let mut part = vec![0; LONG / 50];
    for _ in 0..45 {
        slow.read_exact(&mut part).unwrap();
        std::thread::sleep(stuck / 20);
    }
    assert!(begin.elapsed() > 2 * stuck);
    assert!(!next.is_finished());
    let (received, _) = rest(&mut slow);
    assert!(received > LONG / 50 * 5 - 100, "{received}");
    assert!(next.join().unwrap());
}

/// It is only in the way of others if there are any.
#[test]
fn a_client_can_pause_for_as_long_as_it_wants() {
    let stuck = Duration::from_millis(100);
    let mut patient = ask_for_large(with_large_answers(stuck));
    std::thread::sleep(10 * stuck);
    assert!(rest(&mut patient).1);
}

/// However many of them there are.
#[test]
fn others_who_do_not_read_their_large_answers_keep_nobody_out() {
    let service = bind(Port::LeaderServer);
    let routes = Routes::default().add_large(Permission::ReadTests, route!(get_large));
    let addr = serve(service, routes.with_state(Made::default()));
    let request = "GET /large HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let slow = (0..10).map(|i| {
        let mut stream = connect(addr, Some(&format!("viewer:slow{i}")));
        stream.write_all(request.as_bytes()).unwrap();
        // The rest of it stays there.
        stream.read_exact(&mut [0; 100]).unwrap();
        stream
    });
    let _slow: Vec<_> = slow.collect();
    let answer = exchange(addr, "viewer:ann", request);
    assert!(answer.starts_with("HTTP/1.1 200 ") && answer.len() > LONG);
}

/// As long as the number in its path, which nobody knows before.
#[utoipa::path(get, path = "/any/{length}", responses((status = 200)))]
async fn get_any(
    State(made): State<Made>,
    answers: LargeAnswers,
    Path(length): Path<usize>,
) -> Result<axum::response::Response, Refused> {
    let text = async {
        made.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(" ".repeat(length))
    };
    answers.send(text).await
}

/// Works for a while on each one that is large, and says how many it has worked on at the
/// same time.
#[utoipa::path(get, path = "/slow/{bytes}", responses((status = 200)))]
async fn get_slow(
    State(making): State<Made>,
    answers: LargeAnswers,
    Path(bytes): Path<u64>,
) -> Result<axum::response::Response, Refused> {
    let text = move || {
        let others = making.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(A_WHILE);
        making.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        Ok(others)
    };
    answers.make(Some(bytes), text).await
}

/// Each takes several times its size in memory until it is made.
#[test]
fn one_large_answer_is_made_at_a_time() {
    let at_a_time = |bytes: usize| {
        let service = bind(Port::LeaderServer);
        let routes = Routes::default().add_large(Permission::ReadTests, route!(get_slow));
        let addr = serve(service, routes.with_state(Made::default()));
        let ask = |kind| {
            let request =
                format!("GET /slow/{bytes} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
            std::thread::spawn(move || exchange(addr, kind, &request))
        };
        let all = ["viewer:ann", "viewer:bob", "viewer:carl"].map(ask);
        let others = all.map(|answer| {
            let answer = answer.join().unwrap();
            let (_, others) = answer.split_once("\r\n\r\n").unwrap();
            others.parse::<usize>().unwrap()
        });
        others.into_iter().max().unwrap() + 1
    };
    assert_eq!(at_a_time(LONG), 1);
    // Nobody waits for others with a small one.
    assert_eq!(at_a_time(1), 3);
}

/// This text is ready, so that it takes no time to send it.
static GROWN: std::sync::LazyLock<Box<serde_json::value::RawValue>> =
    std::sync::LazyLock::new(|| {
        let text = format!("\"{}\"", " ".repeat(LONG));
        serde_json::value::RawValue::from_string(text).unwrap()
    });

/// Takes itself for small.
#[utoipa::path(get, path = "/grown", responses((status = 200)))]
async fn get_grown(
    State(made): State<Made>,
    answers: LargeAnswers,
) -> Result<axum::response::Response, Refused> {
    let text = move || {
        made.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(&*GROWN)
    };
    answers.make(Some(1), text).await
}

#[test]
fn an_answer_that_is_larger_than_expected_needs_a_place() {
    std::sync::LazyLock::force(&GROWN);
    let made = Made::default();
    let service = bind(Port::LeaderServer);
    let routes = Routes::default().add_large(Permission::ReadTests, route!(get_grown));
    let addr = serve(service, routes.with_state(made.clone()));
    let ask = move || {
        let mut stream = connect(addr, Some("viewer:ann"));
        let request = "GET /grown HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
        stream.write_all(request.as_bytes()).unwrap();
        stream.read_exact(&mut [0; 100]).unwrap();
        stream
    };
    let mut first = ask();
    let next = std::thread::spawn(ask);
    while made.load(std::sync::atomic::Ordering::SeqCst) < 2 {
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(A_WHILE);
    assert!(!next.is_finished());
    first.read_to_end(&mut Vec::new()).unwrap();
    next.join().unwrap();
}

/// Whether there is a place is only asked when it is ready.
#[test]
fn a_client_is_checked_again_if_an_answer_is_larger_than_expected() {
    std::sync::LazyLock::force(&GROWN);
    let made = Made::default();
    let tls = Tls::new();
    let mut service =
        Service::bind(Port::LeaderServer, "127.0.0.1:0", access_with(tls.clone())).unwrap();
    service.guard.limits.stuck = Duration::from_secs(3600);
    let routes = Routes::default().add_large(Permission::ReadTests, route!(get_grown));
    let addr = serve(service, routes.with_state(made.clone()));
    let request = "GET /grown HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let mut first = connect(addr, Some(VIEWER));
    first.write_all(request.as_bytes()).unwrap();
    first.read_exact(&mut [0; 100]).unwrap();
    let next = std::thread::spawn(move || exchange(addr, VIEWER, request));
    while made.load(std::sync::atomic::Ordering::SeqCst) < 2 {
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(A_WHILE);
    *tls.wrong.lock().unwrap() = Some("it has been revoked");
    first.read_to_end(&mut Vec::new()).unwrap();
    let answer = next.join().unwrap();
    assert!(answer.starts_with("HTTP/1.1 403 "), "{answer:.200}");
}

/// Forgets that there can be many.
#[utoipa::path(get, path = "/list", responses((status = 200)))]
async fn get_list() -> String {
    " ".repeat(LONG)
}

#[test]
fn a_large_answer_without_a_place_is_noticed_in_tests() {
    let service = bind(Port::LeaderServer);
    let routes = Routes::default().add(Permission::ReadTests, route!(get_list));
    let addr = serve(service, routes);
    let request = "GET /list HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let mut stream = connect(addr, Some("viewer:ann"));
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    assert!(answer.is_empty(), "{} bytes", answer.len());
}

#[test]
fn only_a_large_answer_keeps_its_place() {
    let service = bind(Port::LeaderServer);
    let routes = Routes::default().add_large(Permission::ReadTests, route!(get_any));
    let made = Made::default();
    let addr = serve(service, routes.with_state(made.clone()));
    let ask = move |length: usize| {
        let mut stream = connect(addr, Some("viewer:ann"));
        let request = format!("GET /any/{length} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        stream.read_exact(&mut [0; 100]).unwrap();
        stream
    };
    let _small = [(); 3].map(|()| ask(1000));
    let mut large = ask(LONG);
    let next = std::thread::spawn(move || ask(1000));
    std::thread::sleep(A_WHILE);
    assert!(!next.is_finished());
    // It takes memory as soon as it is made.
    assert_eq!(made.load(std::sync::atomic::Ordering::SeqCst), 4);
    large.read_to_end(&mut Vec::new()).unwrap();
    next.join().unwrap();
}

#[test]
fn whoever_asks_before_sending_too_much_need_not_send_it() {
    let addr = service();
    let post = |length: usize| {
        let expect = "Expect: 100-continue\r\nConnection: close\r\n";
        format!("POST /do HTTP/1.1\r\nHost: x\r\n{JSON}{expect}Content-Length: {length}\r\n\r\n")
    };
    let refused = exchange(addr, OPERATOR, &post(MAX_BODY_BYTES + 1));
    assert!(refused.starts_with("HTTP/1.1 413 "), "{refused}");
    // One that is not too large is welcome.
    let accepted = exchange(addr, OPERATOR, &(post(2) + "{}"));
    assert!(accepted.starts_with("HTTP/1.1 100 "), "{accepted}");
    assert!(accepted.contains(" 200 "), "{accepted}");
}

#[test]
fn a_method_that_a_path_does_not_have_is_refused_like_everything_else() {
    let addr = service();
    for (request, allowed) in [
        ("DELETE /do", "POST"),
        ("POST /see", "GET,HEAD"),
        ("POST /health", "GET,HEAD"),
    ] {
        let sent = format!("{request} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        let answer = exchange(addr, OPERATOR, &sent);
        assert!(answer.contains(" 405 "), "{answer}");
        let head = answer.to_lowercase();
        let allow = format!("\r\nallow: {}\r\n", allowed.to_lowercase());
        assert!(head.contains(&allow), "{answer}");
        let (_, body) = answer.split_once("\r\n\r\n").unwrap();
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["ok"], false);
        assert!(body["error"].as_str().unwrap().contains("method"), "{body}");

        // Whoever may do nothing here gets the same answer as for any other path.
        for nobody in [NOBODY, LEADER] {
            let nothing = "PATCH /unknown HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
            let [refused, other] = [sent.as_str(), nothing].map(|sent| {
                let answer = exchange(addr, nobody, sent).to_lowercase();
                let is_date = |line: &&str| line.starts_with("date: ");
                answer.lines().filter(|l| !is_date(l)).collect::<String>()
            });
            assert!(refused.contains(" 403 "), "{refused}");
            assert_eq!(refused, other);
        }
    }
}

/// Send this on an open connection. Returns the answer, if there is one.
fn ask(stream: &mut Connection, request: &str) -> Option<String> {
    stream.write_all(request.as_bytes()).ok()?;
    let mut answer = [0; 1024];
    let n = stream.read(&mut answer).ok().filter(|n| *n > 0)?;
    Some(String::from_utf8_lossy(&answer[..n]).into())
}

#[test]
fn a_client_is_checked_again_for_each_request() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit");
    let tls = Tls::new();
    let mut service = Service::bind(Port::Agent, "127.0.0.1:0", access_with(tls.clone())).unwrap();
    service.set_audit(Audit::to(path.clone()).unwrap());
    let addr = start(service, |_| ());

    let request = "POST /drive HTTP/1.1\r\nHost: x\r\n\r\n";
    let unknown = "GET /unknown HTTP/1.1\r\nHost: x\r\n\r\n";
    let mut open = [request, unknown].map(|request| {
        let mut stream = connect(addr, Some(LEADER));
        let answer = ask(&mut stream, request).unwrap();
        assert!(!answer.contains(" 403 "), "{answer}");
        stream
    });
    *tls.wrong.lock().unwrap() = Some("it is too old");
    for (stream, request) in open.iter_mut().zip([request, unknown]) {
        let answer = ask(stream, request).unwrap();
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        assert!(answer.contains(r#""error":"it is too old""#), "{answer}");
        assert!(answer.contains("\r\nconnection: close\r\n"), "{answer}");
        assert_eq!(ask(stream, request), None);
    }
    for line in lines(&path, 2) {
        assert_eq!((&line["status"], &line["name"]), (&403.into(), &"x".into()));
        assert_eq!(line["error"], "it is too old");
    }

    // Nothing was wrong with whoever comes now.
    *tls.wrong.lock().unwrap() = None;
    assert_eq!(status(addr, LEADER, "POST /drive", "", ""), 200);
}

/// It can begin with a request, and send the rest when its certificate does not count any
/// more.
#[test]
fn a_client_is_checked_again_when_its_request_is_complete() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit");
    let tls = Tls::new();
    let access = access_with(tls.clone());
    let mut service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
    service.set_audit(Audit::to(path.clone()).unwrap());
    let changes = Arc::new(AtomicUsize::new(0));
    #[utoipa::path(post, path = "/do", responses((status = 200)))]
    async fn submit(State(changes): State<Arc<AtomicUsize>>) {
        changes.fetch_add(1, Ordering::Relaxed);
    }
    #[utoipa::path(put, path = "/signal", responses((status = 200)))]
    async fn push(State(changes): State<Arc<AtomicUsize>>) {
        changes.fetch_add(1, Ordering::Relaxed);
    }
    use Permission::*;
    let routes = Routes::default()
        .add(SubmitTest, route!(submit))
        .add(PushSignal, route!(push));
    let addr = serve(service, routes.with_state(changes.clone()));
    let begin = |request| {
        let mut client = connect(addr, Some(OPERATOR));
        let expect = "Expect: 100-continue\r\nContent-Length: 2\r\n";
        let head = format!("{request} HTTP/1.1\r\nHost: x\r\n{JSON}{expect}\r\n");
        // Now the service only waits for the body.
        let answer = ask(&mut client, &head).unwrap();
        assert!(answer.starts_with("HTTP/1.1 100 "), "{answer}");
        client
    };
    let requests = ["POST /do", "PUT /signal"];
    let clients = requests.map(|request| (begin(request), begin(request)));
    let (good, revoked): (Vec<_>, Vec<_>) = clients.into_iter().unzip();
    for mut client in good {
        let answer = ask(&mut client, "{}").unwrap();
        assert!(answer.contains(" 200 "), "{answer}");
    }
    *tls.wrong.lock().unwrap() = Some("it has been revoked");
    for mut client in revoked {
        let answer = ask(&mut client, "{}").unwrap();
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        assert!(
            answer.contains(r#""error":"it has been revoked""#),
            "{answer}"
        );
        assert_eq!(ask(&mut client, "GET /metrics HTTP/1.1\r\n"), None);
    }
    assert_eq!(changes.load(Ordering::Relaxed), 2);
    let refused = &lines(&path, 4)[2..];
    let what = refused.iter().map(|line| {
        let error = line["error"].as_str().unwrap();
        let permission = line["permission"].as_str().unwrap();
        (line["status"].as_u64().unwrap(), error, permission)
    });
    let expected = ["submit_test", "push_signal"].map(|p| (403, "it has been revoked", p));
    assert_eq!(what.collect::<Vec<_>>(), expected);
}

/// Somebody has just been removed, and does not know it yet. What he can still do has an end
/// in a few seconds, unless it goes on without him.
#[test]
fn nobody_begins_something_without_a_look_at_the_files() {
    let tls = Tls::new();
    let service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access_with(tls.clone()));
    let addr = start(service.unwrap(), |_| ());
    for (request, begins) in [
        ("GET /see", false),
        ("PUT /signal", false),
        ("PUT /own", false),
        ("PUT /metrics", false),
        ("POST /do", true),
        ("POST /plugin", true),
    ] {
        let status = |request| status(addr, OPERATOR, request, JSON, "{}");
        *tls.wrong.lock().unwrap() = None;
        *tls.unseen.lock().unwrap() = Some("this is nobody any more");
        assert_eq!(status(request), if begins { 403 } else { 200 }, "{request}");
        // By now, everybody knows.
        assert_eq!(status("GET /see"), if begins { 403 } else { 200 });

        *tls.wrong.lock().unwrap() = None;
        *tls.unseen.lock().unwrap() = None;
        assert_eq!(status(request), 200, "{request}");
        tls.has_disk.store(false, Ordering::Relaxed);
        assert_eq!(status(request), if begins { 503 } else { 200 }, "{request}");
        tls.has_disk.store(true, Ordering::Relaxed);
    }
}

/// Somebody is removed while a handler stores what he has begun.
#[test]
fn a_handler_can_look_once_more() {
    #[utoipa::path(post, path = "/begin", responses((status = 200)))]
    async fn begin(State(tls): State<Arc<Tls>>, look: Look) -> Result<&'static str, Refused> {
        look.again().await?;
        *tls.unseen.lock().unwrap() = Some("this is nobody any more");
        look.again().await?;
        Ok("begun")
    }
    let tls = Tls::new();
    let service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access_with(tls.clone()));
    let routes = Routes::default().add(Permission::SubmitTest, route!(begin));
    let addr = serve(service.unwrap(), routes.with_state(tls));
    let request = format!("POST /begin HTTP/1.1\r\nHost: x\r\n{JSON}Content-Length: 2\r\n\r\n{{}}");
    let answer = ask(&mut connect(addr, Some(OPERATOR)), &request).unwrap();
    assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
    assert!(answer.contains("this is nobody any more"), "{answer}");
}

#[test]
fn a_new_connection_gets_the_present_certificate() {
    let tls = Tls::new();
    let service = Service::bind(Port::Agent, "127.0.0.1:0", access_with(tls.clone())).unwrap();
    let addr = start(service, |_| ());
    let shown = |stream: &Connection| stream.conn.peer_certificates().unwrap().to_vec();
    let request = "GET /unknown HTTP/1.1\r\nHost: x\r\n\r\n";
    let mut open = connect(addr, Some(LEADER));
    ask(&mut open, request).unwrap();

    *tls.config.lock().unwrap() = CA.server_config().into();
    let mut new = connect(addr, Some(LEADER));
    ask(&mut new, request).unwrap();
    assert_ne!(shown(&open), shown(&new));
    // What runs already goes on.
    assert!(ask(&mut open, request).unwrap().contains(" 404 "));
}

#[test]
fn nobody_can_occupy_a_service_without_a_certificate_that_counts() {
    let patience = Duration::from_millis(1000);
    let addr = start(bind(Port::LeaderServer), |s| {
        s.guard.limits.unproven = patience;
        s.guard.limits.body = patience;
    });
    let ends_soon = |mut stream: &TcpStream| {
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let started = Instant::now();
        // An error if it was reset.
        let _ = stream.read_to_end(&mut Vec::new());
        assert!(started.elapsed() < Duration::from_secs(10));
    };
    // One says nothing, the other sends a long handshake very slowly.
    let silent = TcpStream::connect(addr).unwrap();
    let mut slow = TcpStream::connect(addr).unwrap();
    slow.write_all(&[22, 3, 1, 0x40, 0, 1, 0, 0x3f, 0xfc])
        .unwrap();
    let mut dripping = slow.try_clone().unwrap();
    let dripper = std::thread::spawn(move || {
        while dripping.write_all(&[3]).is_ok() {
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    ends_soon(&silent);
    ends_soon(&slow);
    dripper.join().unwrap();

    // Nor does it help to have proven that one is somebody else.
    let stranger = shake_hands(connect(addr, Some(LEADER)));
    ends_soon(&stranger.sock);

    // Whoever has a certificate that counts can stay, but not begin a request and
    // leave it at that.
    let mut trusted = connect(addr, Some(OPERATOR));
    let see = "GET /see HTTP/1.1\r\nHost: x\r\n\r\n";
    for _ in 0..6 {
        let answer = ask(&mut trusted, see).unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        std::thread::sleep(patience / 4);
    }
    trusted.write_all(b"GET /see HTTP/1.1\r\n").unwrap();
    ends_soon(&trusted.sock);
    let head = format!("POST /do HTTP/1.1\r\nHost: x\r\n{JSON}Content-Length: 5\r\n\r\n");
    let late = exchange(addr, OPERATOR, &head);
    assert!(late.contains(" 408 "), "{late}");
}

/// A service with only a few places for connections.
fn small_service(port: Port) -> SocketAddr {
    start(bind(port), |s| {
        s.guard.limits.unproven_connections = 8;
        s.guard.limits.connections = 2;
    })
}

/// Whether the service has closed the connection. It sent nothing before.
fn is_closed(stream: &TcpStream) -> bool {
    stream.set_nonblocking(true).unwrap();
    let mut stream = stream;
    match stream.read(&mut [0]) {
        Ok(n) => n == 0,
        Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
    }
}

#[test]
fn unfinished_handshakes_do_not_keep_others_out() {
    let addr = small_service(Port::LeaderServer);
    // A ClientHello that says it is longer.
    let others: Vec<_> = (0..200)
        .map(|_| {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.write_all(&[22, 3, 1, 2, 0, 1]).unwrap();
            stream
        })
        .collect();
    ask(&mut connect(addr, Some(OPERATOR)), &request("/see")).unwrap();

    // It took the place of an eighth for a moment.
    let started = Instant::now();
    loop {
        let open = others.iter().filter(|other| !is_closed(other)).count();
        if open == 7 {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "{open}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A client whose certificate counts can stay before it has asked for anything.
#[test]
fn a_certificate_that_does_not_count_keeps_no_place() {
    let see = request("/see");
    for (kind, stays) in [(OPERATOR, true), (LEADER, false)] {
        let addr = small_service(Port::LeaderServer);
        let mut first = shake_hands(connect(addr, Some(kind)));
        // The service has seen its certificate when it knows the next one.
        let answer = ask(&mut connect(addr, Some(kind)), &see).unwrap();
        assert_eq!(answer.contains(" 200 "), stays, "{answer}");
        // After this many who get as far as it, one of a million would have kept its place.
        let others = (0..60).map(|_| shake_hands(connect(addr, Some(LEADER))));
        let _others: Vec<_> = others.collect();
        assert!(ask(&mut connect(addr, Some(kind)), &see).is_some());
        assert_eq!(ask(&mut first, &see).is_some(), stays);
    }
}

/// Wait until everything has arrived at the other end.
fn has_arrived(stream: &TcpStream) {
    let mut left: libc::c_int = 1;
    while left > 0 {
        std::thread::sleep(Duration::from_millis(1));
        // SAFETY: the pointer is to a valid, writable number.
        let done = unsafe { libc::ioctl(stream.as_raw_fd(), libc::TIOCOUTQ, &mut left) };
        assert_eq!(done, 0);
    }
}

/// How many connections wait there until they are accepted.
fn waiting(listener: &TcpListener) -> usize {
    let mut info = MaybeUninit::<libc::tcp_info>::zeroed();
    let mut length = size_of::<libc::tcp_info>() as libc::socklen_t;
    let (fd, to) = (listener.as_raw_fd(), info.as_mut_ptr().cast());
    // SAFETY: the pointers are to valid, writable memory, and that of `to` has this length.
    let done = unsafe { libc::getsockopt(fd, libc::IPPROTO_TCP, libc::TCP_INFO, to, &mut length) };
    assert_eq!(done, 0);
    // SAFETY: these are numbers, and all of them have been set.
    unsafe { info.assume_init() }.tcpi_unacked as usize
}

/// Knows for which names clients have asked, in the order in which the service has answered
/// them: each handshake asks for its certificate once.
#[derive(Debug)]
struct Listed {
    certificate: Arc<dyn ResolvesServerCert>,
    names: Arc<Mutex<Vec<String>>>,
}

impl ResolvesServerCert for Listed {
    fn resolve(&self, hello: ClientHello) -> Option<Arc<CertifiedKey>> {
        let name = hello.server_name().unwrap_or_default();
        self.names.lock().unwrap().push(name.into());
        self.certificate.resolve(hello)
    }
}

/// A service that does nothing at all while somebody keeps it busy.
struct Busy {
    addr: SocketAddr,
    names: Arc<Mutex<Vec<String>>>,
    /// Clients that the test has put there.
    clients: Arc<Mutex<Vec<TcpStream>>>,
    begun: Receiver<()>,
    go_on: Sender<()>,
}

impl Busy {
    fn start() -> Self {
        #[derive(Clone)]
        struct Shared {
            listener: Arc<TcpListener>,
            names: Arc<Mutex<Vec<String>>>,
            clients: Arc<Mutex<Vec<TcpStream>>>,
            begin: Sender<()>,
            wait: Arc<Mutex<Receiver<()>>>,
        }
        /// How many handshakes have been answered, how many connections have not been accepted,
        /// and how many of the clients have been told something.
        #[utoipa::path(get, path = "/state", responses((status = 200)))]
        async fn state(State(shared): State<Shared>) -> Json<[usize; 3]> {
            let handshakes = shared.names.lock().unwrap().len();
            let clients = shared.clients.lock().unwrap();
            let is_told = |client: &&TcpStream| client.peek(&mut [0]).is_ok_and(|n| n > 0);
            let told = clients.iter().filter(is_told).count();
            Json([handshakes, waiting(&shared.listener), told])
        }
        #[utoipa::path(get, path = "/busy", responses((status = 200)))]
        async fn busy(State(shared): State<Shared>) {
            shared.begin.send(()).unwrap();
            shared.wait.lock().unwrap().recv().unwrap();
        }
        let tls = Tls::new();
        let names = Arc::<Mutex<Vec<String>>>::default();
        let clients = Arc::<Mutex<Vec<TcpStream>>>::default();
        let listed = |mut config: ServerConfig| {
            config.cert_resolver = Arc::new(Listed {
                certificate: config.cert_resolver,
                names: names.clone(),
            });
            Arc::new(config)
        };
        let config = listed(ServerConfig::clone(&tls.config()));
        *tls.config.lock().unwrap() = config;
        let door = Doorkeeper(listed(CA.door_config()));
        let (begin, begun) = mpsc::channel();
        let (go_on, wait) = mpsc::channel();
        let access = access_with(tls);
        let mut service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
        service.set_door(Arc::new(door));
        let routes = Routes::default()
            .add(Permission::ReadTests, route!(state))
            .add(Permission::ReadTests, route!(busy))
            .with_state(Shared {
                listener: service.listener.try_clone().unwrap().into(),
                names: names.clone(),
                clients: clients.clone(),
                begin,
                wait: Mutex::new(wait).into(),
            });
        Self {
            addr: serve(service, routes),
            names,
            clients,
            begun,
            go_on,
        }
    }

    /// Until the test lets it go on.
    fn keep(&self, stream: &mut Connection) {
        stream.write_all(request("/busy").as_bytes()).unwrap();
        self.begun.recv().unwrap();
    }

    /// What it says to somebody who has a connection when the others have all come before.
    fn state_after(&self, open: [Connection; 2], others: impl FnOnce()) -> [usize; 3] {
        let [mut first, mut second] = open;
        self.keep(&mut first);
        others();
        second.write_all(request("/state").as_bytes()).unwrap();
        has_arrived(&second.sock);
        self.go_on.send(()).unwrap();
        let answer = ask(&mut second, "").unwrap();
        serde_json::from_str(answer.rsplit('\n').next().unwrap()).unwrap()
    }

    /// When it has answered these, all who have come before are accepted.
    fn open(&self) -> [Connection; 2] {
        [(); 2].map(|()| {
            let mut stream = connect(self.addr, Some(OPERATOR));
            ask(&mut stream, &request("/state")).unwrap();
            stream
        })
    }
}

fn request(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n")
}

/// Send the first message of a handshake, and nothing else.
fn begin(stream: &mut Connection) {
    stream.conn.write_tls(&mut stream.sock).unwrap();
    has_arrived(&stream.sock);
}

/// Of those that begin at the same moment, a request on an open connection waits for one
/// at most. It also waits for some new connections, but not for all of them.
#[test]
fn many_handshakes_do_not_hold_up_whoever_has_a_connection() {
    many_begin(|addr| connect(addr, None));
}

/// The same goes for those who have no certificate yet.
#[test]
fn many_logins_do_not_hold_up_whoever_has_a_connection() {
    many_begin(|addr| visitor(addr, None));
}

fn many_begin(new_client: impl Fn(SocketAddr) -> Connection) {
    let service = Busy::start();
    let addr = service.addr;
    let mut others: Vec<_> = (0..100).map(|_| new_client(addr)).collect();
    let mut new = Vec::new();
    let [handshakes, waiting, _] = service.state_after(service.open(), || {
        new.extend((0..300).map(|_| TcpStream::connect(addr).unwrap()));
        others.iter_mut().for_each(begin);
    });
    // Two are those of the open connections.
    assert!((2..=3).contains(&handshakes), "{handshakes}");
    let accepted = new.len() - waiting;
    // If one was accepted for each step of a handshake, the last one would wait for 300 steps.
    assert!((50..=100).contains(&accepted), "{accepted}");
}

/// Nor does anybody wait for all who have to be told that they need TLS.
#[test]
fn many_without_tls_do_not_hold_up_whoever_has_a_connection() {
    let service = Busy::start();
    let others = [(); 100].map(|()| TcpStream::connect(service.addr).unwrap());
    let open = service.open();
    let clients = service.clients.clone();
    let [.., told] = service.state_after(open, || {
        for mut client in others {
            client.write_all(request("/state").as_bytes()).unwrap();
            has_arrived(&client);
            client.set_nonblocking(true).unwrap();
            clients.lock().unwrap().push(client);
        }
    });
    assert!(told <= 1, "{told}");
}

/// Most of the new clients have come before it, and each of them from its own address.
#[test]
fn whoever_comes_back_goes_before_new_clients() {
    let service = Busy::start();
    let mut first = connect(service.addr, Some(OPERATOR));
    ask(&mut first, &request("/state")).unwrap();
    service.keep(&mut first);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .unwrap();
    let config = Arc::new(CA.client_config(None));
    let connect_from = |ip: [u8; 4], name: &'static str| {
        let connect = async {
            let socket = TcpSocket::new_v4()?;
            socket.bind((ip, 0).into())?;
            socket.connect(service.addr).await?.into_std()
        };
        let stream = runtime.block_on(connect).unwrap();
        stream.set_nonblocking(false).unwrap();
        let client = ClientConnection::new(config.clone(), name.try_into().unwrap());
        let mut stream = StreamOwned::new(client.unwrap(), stream);
        begin(&mut stream);
        stream
    };
    let mut all = Vec::new();
    for i in 1..=200 {
        all.push(connect_from([127, 1, 0, i], "new.test"));
        if i == 150 {
            all.push(connect_from([127, 0, 0, 1], "back.test"));
        }
    }
    service.go_on.send(()).unwrap();
    for stream in &mut all {
        // An answer of any kind.
        stream.sock.read_exact(&mut [0]).unwrap();
    }
    let names = service.names.lock().unwrap();
    assert_eq!(names.len(), 1 + all.len());
    let place = names.iter().position(|name| name == "back.test").unwrap();
    // It is accepted with the third 64, and until then somebody else has a turn each time.
    assert!(place < 16, "{place}");
}

#[test]
fn whoever_finds_no_place_is_told_so() {
    let addr = small_service(Port::LeaderServer);
    let see = "GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n";
    let mut metrics = connect(addr, Some(METRICS));
    let mut first = connect(addr, Some(OPERATOR));
    for stream in [&mut metrics, &mut first] {
        assert!(ask(stream, see).unwrap().contains(" 200 "));
    }
    let answer = ask(&mut connect(addr, Some(METRICS)), see).unwrap();
    assert!(answer.contains(" 503 "), "{answer}");
    // To control the service is more important than to read its metrics.
    let mut second = connect(addr, Some(OPERATOR));
    assert!(ask(&mut second, see).unwrap().contains(" 200 "));
    assert!(ask(&mut metrics, see).is_none());
    assert_eq!(status(addr, OPERATOR, "GET /see", "", ""), 503);
    // Whoever is refused anyway takes no place.
    assert_eq!(status(addr, LEADER, "GET /see", "", ""), 403);
    drop(first);
    let started = Instant::now();
    while status(addr, OPERATOR, "GET /see", "", "") != 200 {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Programs may leave connections open. Somebody still has to be able to stop a test.
#[test]
fn there_is_always_a_place_for_whoever_controls_everything() {
    let status = |stream: &mut Connection, kind| {
        let line = match kind {
            METRICS => "GET /metrics",
            SIGNAL => "PUT /signal",
            VIEWER | SUBMITTER | OPERATOR => "GET /see",
            LEADER => "POST /drive",
            _ => panic!("what does a {kind} do?"),
        };
        let answer = ask(stream, &format!("{line} HTTP/1.1\r\nHost: x\r\n\r\n"));
        answer
            .expect("an answer")
            .split(' ')
            .nth(1)
            .unwrap()
            .to_owned()
    };
    for (port, first) in [
        (Port::Agent, LEADER),
        (Port::Test, OPERATOR),
        (Port::LeaderServer, OPERATOR),
    ] {
        let kinds = Kind::ALL
            .iter()
            .filter(|kind| !port.permissions(**kind).is_empty());
        let kinds: Vec<_> = kinds.map(|kind| kind.as_str()).collect();
        assert!(kinds.contains(&first));
        for (&there, &next) in kinds.iter().flat_map(|a| kinds.iter().map(move |b| (a, b))) {
            let addr = small_service(port);
            // They have all places.
            let mut others = [there; 2].map(|kind| connect(addr, Some(kind)));
            for stream in &mut others {
                assert_eq!(status(stream, there), "200");
            }
            let expected = match next == first && there != first {
                true => "200",
                false => "503",
            };
            let found = status(&mut connect(addr, Some(next)), next);
            assert_eq!(found, expected, "{port:?}: {next} after {there}");
        }
    }
}

/// Somebody who has the key of a leader cannot keep the others away from an agent, who may
/// have come to say that this key does not count any more.
#[test]
fn nobody_keeps_others_out_with_one_certificate() {
    let addr = start(bind(Port::Agent), |s| {
        s.guard.limits.connections = 5;
        s.guard.limits.kept_per_holder = 3;
    });
    let drive = "POST /drive HTTP/1.1\r\nHost: x\r\n\r\n";
    let see = "GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n";
    let config = Arc::new(CA.client_config(Some(LEADER)));
    let mut all: Vec<_> = (0..5).map(|_| connect_with(addr, config.clone())).collect();
    let mut answers = |request: &str, expected: usize| {
        let answers = all.iter_mut().filter_map(|stream| ask(stream, request));
        let answers: Vec<_> = answers.collect();
        assert_eq!(answers.len(), expected);
        assert!(answers.iter().all(|answer| answer.contains(" 200 ")));
    };
    answers(drive, 5);
    let mut others = Vec::new();
    for (kind, request, left) in [(LEADER, drive, 4), (METRICS, see, 3)] {
        let mut other = connect(addr, Some(kind));
        assert!(ask(&mut other, request).unwrap().contains(" 200 "));
        answers(drive, left);
        others.push(other);
    }
    // It does not get them back.
    let answer = ask(&mut connect_with(addr, config), drive).unwrap();
    assert!(answer.contains(" 503 "), "{answer}");
    assert!(ask(&mut others[0], drive).unwrap().contains(" 200 "));
    assert!(ask(&mut others[1], see).is_some());
}

/// Whoever has logged in gets as many certificates as he likes.
#[test]
fn nobody_keeps_others_out_with_many_logins() {
    // One is a viewer, and somebody else reads metrics.
    let access = access_with(Tls::for_users(Box::new(|certificate| {
        let mut parts = certificate.windows(VIEWER.len());
        let is_viewer = parts.any(|part| part == VIEWER.as_bytes());
        Some(if is_viewer { "u-1" } else { "u-2" }.into())
    })));
    let service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
    let addr = start(service, |s| s.guard.limits.connections = 3);
    let see = "GET /see HTTP/1.1\r\nHost: x\r\n\r\n";
    // Each has its own certificate.
    let mut all = [(); 3].map(|()| connect(addr, Some(VIEWER)));
    for stream in &mut all {
        assert!(ask(stream, see).unwrap().contains(" 200 "));
    }
    let answer = ask(&mut connect(addr, Some(VIEWER)), see).unwrap();
    assert!(answer.contains(" 503 "), "{answer}");
    // All three are of the same user, so one of them makes room.
    let see_metrics = "GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n";
    let answer = ask(&mut connect(addr, Some(METRICS)), see_metrics).unwrap();
    assert!(answer.contains(" 200 "), "{answer}");
    let still_open = all.iter_mut().filter_map(|stream| ask(stream, see));
    assert_eq!(still_open.count(), 2);
}

/// The same certificate may be worth a lot elsewhere.
#[test]
fn whoever_may_do_nothing_at_a_port_takes_no_place_there() {
    let addr = small_service(Port::Agent);
    let see = "GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n";
    let mut metrics = [METRICS; 2].map(|kind| connect(addr, Some(kind)));
    let mut answers = |expected: usize| {
        let answers = metrics.iter_mut().filter_map(|stream| ask(stream, see));
        let answers: Vec<_> = answers.collect();
        assert_eq!(answers.len(), expected);
        assert!(answers.iter().all(|answer| answer.contains(" 200 ")));
    };
    answers(2);
    // There is no other place, and an operator would get one of these if it counted
    // here: elsewhere, others make room for it.
    for kind in [OPERATOR, SIGNAL, "submitter", "viewer", NOBODY] {
        let answer = ask(&mut connect(addr, Some(kind)), see).unwrap();
        assert!(answer.contains(" 403 "), "{kind}: {answer}");
    }
    answers(2);
    let drive = "POST /drive HTTP/1.1\r\nHost: x\r\n\r\n";
    let mut leader = connect(addr, Some(LEADER));
    assert!(ask(&mut leader, drive).unwrap().contains(" 200 "));
    answers(1);
}

/// It is told so before its request is complete, so that nothing has to be kept.
#[test]
fn a_client_without_tls_is_told_that_it_needs_it() {
    let long = format!("GET / HTTP/1.1\r\nX: {}", "y".repeat(500_000));
    for (addr, command) in [
        (service(), "netanvil-cli certs"),
        (service_with_door(|_| ()), "netanvil-cli login"),
    ] {
        for request in ["GET", &long, "something else"] {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
            let (_, body) = answer.split_once("\r\n\r\n").unwrap();
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            let error = body["error"].as_str().unwrap();
            assert!(error.contains("only accepts TLS"), "{error}");
            assert!(error.contains(command), "{error}");
        }
    }
}

#[test]
fn a_head_cannot_be_longer_than_the_buffer() {
    let addr = service();
    let head = |length| {
        let long = "y".repeat(length);
        format!("GET /health HTTP/1.1\r\nHost: x\r\nX: {long}")
    };
    let request = format!("{}\r\nConnection: close\r\n\r\n", head(12_000));
    let answer = exchange(addr, OPERATOR, &request);
    assert!(answer.contains(" 200 "), "{answer}");
    // It gets no time to go on.
    let started = Instant::now();
    let answer = exchange(addr, OPERATOR, &head(20_000));
    assert!(answer.is_empty() || answer.contains(" 431 "), "{answer}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_request_that_nobody_has_identified_is_refused() {
    let guard = Guard {
        rules: Rules {
            port: Port::LeaderServer,
            only: None,
        },
        tls: Tls::new(),
        allowed_hosts: Vec::new(),
        limits: Limits::default(),
        audit: Audit::default(),
        door: None,
        changes: Changes::default(),
    };
    let purpose = Purpose {
        needed: Permission::ReadMetrics,
        ends: false,
    };
    let needed = (Arc::new(guard), purpose);
    let router = Router::new()
        .route("/metrics", get(|| async { "ok" }))
        .route_layer(from_fn_with_state(needed, require));
    let request = Request::get("/metrics").body(Body::empty()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread().build();
    let answer = runtime.unwrap().block_on(router.oneshot(request)).unwrap();
    assert_eq!(answer.status(), 403);
}

#[test]
fn a_list_has_every_route() {
    let list = routes().list();
    let list: Vec<_> = list
        .iter()
        .map(|r| (r.method.as_str(), r.path.as_str(), r.permission))
        .collect();
    use Permission::*;
    let expected = [
        ("GET", "/health", ReadMetrics),
        ("GET", "/metrics", ReadMetrics),
        ("GET", "/metrics/long", ReadMetrics),
        ("GET", "/see", ReadTests),
        ("PUT", "/signal", PushSignal),
        ("POST", "/do", SubmitTest),
        ("POST", "/plugin", SubmitPlugin),
        ("PUT", "/own", ControlOwnTests),
        ("PUT", "/metrics", ControlAnyTest),
        ("POST", "/drive", DriveAgent),
        ("GET", "/docs", ReadTests),
    ];
    assert_eq!(list, expected);
}

#[test]
#[should_panic(expected = "GET /see exists")]
fn a_route_can_only_be_added_once() {
    undocumented_routes().add(Permission::DriveAgent, route!(see));
}

/// Whoever may only look must not find a route that does something.
#[test]
#[should_panic(expected = "ReadTests is not enough for POST /stop")]
fn looking_changes_nothing() {
    undocumented_routes().add(Permission::ReadTests, route!(stop));
}

/// Otherwise the page would lack routes, and nobody would notice.
#[test]
#[should_panic(expected = "POST /stop would not be in /docs")]
fn nothing_comes_after_the_documentation() {
    routes().add(Permission::DriveAgent, route!(stop));
}

#[test]
fn the_documentation_has_every_route_and_who_may_use_it() {
    let routes = routes();
    let document = serde_json::to_value(routes.documentation()).unwrap();
    let mut count = 0;
    for (path, methods) in document["paths"].as_object().unwrap() {
        for (method, operation) in methods.as_object().unwrap() {
            let is_it = |r: &&Route| r.path == *path && r.method.as_str() == method.to_uppercase();
            let route = routes.list().iter().find(is_it).unwrap().permission;
            let needed = format!("Clients need permission to {}.", route.what_for());
            let text = operation["description"].as_str().unwrap();
            assert!(text.ends_with(&needed), "{method} {path}: {text}");
            count += 1;
        }
    }
    // All but the page itself.
    assert_eq!(count, routes.list().len() - 1);
    let length = &document["paths"]["/do"]["post"];
    assert_eq!(length["summary"], "Says how long the body is.");
    // What a handler refers to is explained as well.
    assert!(document["components"]["schemas"]["Length"].is_object());

    let request = "GET /docs HTTP/1.0\r\nHost: x\r\n\r\n";
    let page = exchange(service(), VIEWER, request);
    assert!(page.contains("Says how long the body is."), "{page}");
}

/// Says what it knows about whoever comes, and how long the message was. "I am NAME" is a
/// login.
struct Doorkeeper(Arc<ServerConfig>);

impl Door for Doorkeeper {
    fn config(&self) -> Arc<ServerConfig> {
        self.0.clone()
    }

    fn answer(
        &self,
        visit: Visit,
    ) -> Pin<Box<dyn Future<Output = Result<Answer, Refused>> + Send + '_>> {
        Box::pin(async move {
            let message = std::str::from_utf8(&visit.message).unwrap();
            if message == "no" {
                return Err(Refused::forbidden("not you"));
            }
            Ok(Answer {
                text: json!([visit.connection, message.len()]).to_string(),
                user: message.strip_prefix("I am ").map(Into::into),
            })
        })
    }
}

/// A leader at which people can log in.
fn service_with_door(change: impl FnOnce(&mut Service)) -> SocketAddr {
    start(bind(Port::LeaderServer), |service| {
        service.set_door(Arc::new(Doorkeeper(CA.door_config().into())));
        change(service);
    })
}

/// A client with these names for what it wants.
fn wants(protocols: &[&[u8]], mut config: ClientConfig) -> ClientConfig {
    config.alpn_protocols = protocols.iter().map(|p| p.to_vec()).collect();
    config
}

/// Somebody who wants to log in, with or without a certificate.
fn visitor(addr: SocketAddr, kind: Option<&str>) -> Connection {
    connect_with(addr, wants(&[LOGIN_PROTOCOL], CA.client_config(kind)))
}

/// Everything that comes back, which is nothing if the connection fails.
fn converse(mut stream: Connection, sent: &str) -> (String, Connection) {
    let _ = stream.write_all(sent.as_bytes());
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    (String::from_utf8(answer).unwrap(), stream)
}

fn login(message: &str) -> String {
    format!(
        "POST /login HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{message}",
        message.len()
    )
}

#[test]
fn whoever_logs_in_needs_no_certificate_and_gets_nothing_else() {
    let addr = service_with_door(|_| ());
    // Nor does it help to have one: nobody asks for it here.
    for kind in [None, Some(OPERATOR)] {
        let (answer, _) = converse(visitor(addr, kind), &login("hello"));
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        assert!(
            answer.contains("content-type: application/json"),
            "{answer}"
        );
        // The next message needs another connection.
        assert!(answer.contains("connection: close"), "{answer}");
        assert!(answer.ends_with(",5]"), "{answer}");
        let (answer, _) = converse(visitor(addr, kind), &login("no"));
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        assert!(
            answer.ends_with(r#"{"ok":false,"error":"not you"}"#),
            "{answer}"
        );

        let routes = routes().list();
        let others = routes.iter().map(|r| format!("{} {}", r.method, r.path));
        let wrong = ["GET /login", "POST /login/", "POST //login", "POST /"];
        for request in others.chain(wrong.map(Into::into)) {
            let head = format!("{request} HTTP/1.1\r\nHost: x\r\n\r\n");
            let (answer, _) = converse(visitor(addr, kind), &head);
            assert!(answer.starts_with("HTTP/1.1 404 "), "{request}: {answer}");
            assert!(
                answer.contains("nothing here but POST /login"),
                "{request}: {answer}"
            );
        }
    }
}

#[test]
fn nobody_gets_in_through_the_door_without_saying_so() {
    let (with, without) = (service_with_door(|_| ()), service());
    let see = "GET /see HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let others: [&[&[u8]]; 4] = [
        &[],
        &[b"http/1.1"],
        &[b"netanvil-login/2", b"netanvil-login"],
        &[b"NETANVIL-LOGIN/1"],
    ];
    for protocols in others {
        for request in [see, &login("hello")] {
            let config = wants(protocols, CA.client_config(None));
            let (answer, _) = converse(connect_with(with, config), request);
            assert_eq!(answer, "", "{protocols:?}");
        }
        // With a certificate, everything is as it always is.
        let config = || wants(protocols, CA.client_config(Some(OPERATOR)));
        let (answer, _) = converse(connect_with(with, config()), see);
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        let head = "POST /login HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
        let (answer, _) = converse(connect_with(with, config()), head);
        assert!(answer.starts_with("HTTP/1.1 404 "), "{answer}");
        assert!(!answer.contains("/login"), "{answer}");
    }
    // Where nobody can log in, it does not help to want it.
    for request in [see, &login("hello")] {
        assert_eq!(converse(visitor(without, None), request).0, "");
    }
}

/// So the first request with the new certificate does not wait for all strangers.
#[tokio::test]
async fn a_service_remembers_from_where_somebody_has_logged_in() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut service = bind(Port::LeaderServer);
    service.set_door(Arc::new(Doorkeeper(CA.door_config().into())));
    service.guard.limits.kept_per_holder = 1;
    let (guard, connections) = (service.guard, Connections::default());
    for (client, message, expected) in [
        // A login can need several messages.
        (1, "hello", &[][..]),
        (2, "no", &[]),
        (3, "I am ann", &[3]),
        // Nobody takes the place of somebody else.
        (4, "I am ben", &[3, 4]),
        (5, "I am ann", &[4, 5]),
    ] {
        let address = SocketAddr::from(([192, 0, 2, client], 1234));
        let slot = connections.admit(address.ip(), &guard.limits);
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let talk = async {
            let config = wants(&[LOGIN_PROTOCOL], CA.client_config(None));
            let name = "localhost".try_into().unwrap();
            let tls = tokio_rustls::TlsConnector::from(Arc::new(config));
            let mut stream = tls.connect(name, ours).await.unwrap();
            stream.write_all(login(message).as_bytes()).await.unwrap();
            let mut answer = String::new();
            let _ = stream.read_to_string(&mut answer).await;
            answer
        };
        let served = over_tls(theirs, address, Router::new(), &guard, &slot);
        let (_, answer) = tokio::join!(served, talk);
        assert!(answer.starts_with("HTTP/1.1 "), "{answer}");
        drop(slot);
        let is_known = |client: &u8| {
            let next = connections.admit([192, 0, 2, *client].into(), &guard.limits);
            next.place.is_known()
        };
        let known: Vec<u8> = (1..=5).filter(is_known).collect();
        assert_eq!(known, expected, "{message}");
    }
}

/// So a proof that is tied to this value is good for one connection.
#[test]
fn both_ends_of_a_connection_know_the_same_and_nobody_else() {
    let addr = service_with_door(|_| ());
    let mut seen = HashSet::new();
    for _ in 0..3 {
        let (answer, stream) = converse(visitor(addr, None), &login(""));
        let known = connection(&stream.conn).unwrap();
        let (_, answer) = answer.split_once("\r\n\r\n").unwrap();
        assert_eq!(answer, json!([known, 0]).to_string());
        assert!(seen.insert(known));
    }

    // With an older version, two connections could have the same value.
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let old = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS12])
        .unwrap()
        .with_root_certificates(CA.roots())
        .with_no_client_auth();
    let old = connect_with(addr, wants(&[LOGIN_PROTOCOL], old));
    let (answer, stream) = converse(old, &login("hello"));
    assert!(!stream.conn.is_handshaking());
    assert_eq!(answer, "");
    assert!(connection(&stream.conn).is_err());
}

#[test]
fn a_message_for_a_login_is_short() {
    let addr = service_with_door(|_| ());
    let ask = |request: &str| converse(visitor(addr, None), request).0;
    let most = Service::MAX_LOGIN_BYTES;
    let answer = ask(&login(&"x".repeat(most)));
    assert!(answer.ends_with(&format!(",{most}]")), "{}", answer.len());
    let too_large = "a message for a login has 16384 bytes at most";
    let answer = ask(&login(&"x".repeat(most + 1)));
    assert!(answer.starts_with("HTTP/1.1 413 "), "{answer}");
    assert!(answer.contains(too_large), "{answer}");
    // It need not come to be too large, and it need not say so.
    let head = "POST /login HTTP/1.1\r\nHost: x\r\n";
    let answer = ask(&format!("{head}Content-Length: 1000000000\r\n\r\n"));
    assert!(answer.contains(too_large), "{answer}");
    let chunk = format!("1000\r\n{}\r\n", "x".repeat(0x1000)).repeat(5);
    let answer = ask(&format!("{head}Transfer-Encoding: chunked\r\n\r\n{chunk}"));
    assert!(answer.contains(too_large), "{answer}");
}

/// Somebody may have to type a passphrase in between, but not for ever.
#[test]
fn whoever_logs_in_has_more_time() {
    let patience = Duration::from_millis(300);
    let addr = service_with_door(|s| s.guard.limits.unproven = patience);
    let is_over = |mut stream: Connection| {
        // An error if it was reset.
        let ended = stream.read_to_end(&mut Vec::new());
        ended.map_or_else(|e| e.kind() != std::io::ErrorKind::WouldBlock, |_| true)
    };
    let visitor_there = shake_hands(visitor(addr, None));
    assert!(is_over(shake_hands(connect(addr, Some(LEADER)))));
    std::thread::sleep(patience);
    let (answer, _) = converse(visitor_there, &login("hello"));
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");

    let addr = service_with_door(|s| {
        s.guard.limits.unproven = patience;
        s.guard.limits.login = 2 * patience;
    });
    // Nor does it help to begin a message that never ends.
    let begun = "POST /login HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhell";
    for said in ["", begun] {
        let mut stream = shake_hands(visitor(addr, None));
        stream.write_all(said.as_bytes()).unwrap();
        assert!(is_over(stream), "{said:?}");
    }
}

#[test]
fn a_login_is_on_the_disk_before_anybody_can_use_it() {
    let dir = tempfile::tempdir().unwrap();
    let place = dir.path().join("logs");
    std::fs::create_dir(&place).unwrap();
    let path = place.join("audit");
    let audit = Audit::to(path.clone()).unwrap();
    let certificate = CA.client(&["netanvil:operator:ann"]).0;
    let caller = Caller::at(Port::LeaderServer, [certificate].into()).unwrap();
    let who = caller.of_user("u-1").who().clone();
    let login = LoggedIn {
        who: &who,
        kind: Kind::Operator,
        method: "ssh-key",
        subject: "SHA256:abc\n",
    };
    let client = "[::ffff:10.0.0.7]:80".parse().unwrap();
    // The same person can do that again and again, and each time counts.
    for _ in 0..3 {
        audit.record_login(client, &login).unwrap();
    }
    for line in lines(&path, 3) {
        let mut line = line;
        line["time"].take();
        let expected = json!({
            "time": null,
            "name": "ann",
            "user": "u-1",
            "kind": "operator",
            "serial": who.serial,
            "proof": {"method": "ssh-key", "subject": "SHA256:abc\n"},
            "address": "10.0.0.7:80",
            "permission": null,
            "method": "POST",
            "path": "/login",
            "test": null,
            "signal": null,
            "status": 200,
            "error": null,
            "left_out": 0,
        });
        assert_eq!(line, expected);
    }
    std::fs::remove_dir_all(&place).unwrap();
    let error = audit.record_login(client, &login).unwrap_err().to_string();
    assert!(error.contains("cannot write to the audit log"), "{error}");
}
