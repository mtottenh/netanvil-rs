//! Whole services, reached over the network.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Method, Request};
use axum::middleware::from_fn_with_state;
use axum::routing::get;
use axum::Router;
use tower::ServiceExt;

use crate::guard::{require, Guard};
use crate::limits::Limits;
use crate::{Access, Permission, Port, Routes, Service, Token, MAX_BODY_BYTES};

const CONTROL: &str = "Authorization: Bearer example-for-control\r\n";
const METRICS: &str = "authorization: bearer example-for-metrics\r\n";
const JSON: &str = "Content-Type: application/json\r\n";

fn token(secret: &str) -> Option<Token> {
    Some(Token::new(secret).unwrap())
}

fn protected() -> Access {
    Access {
        token: token("example-for-control"),
        metrics_token: token("example-for-metrics"),
        ..Default::default()
    }
}

/// More than the buffers of a connection can hold.
const LONG: usize = 64 << 20;

fn routes() -> Routes {
    let ok = || async { "ok" };
    let long = || async { "x".repeat(LONG) };
    let length = |body: String| async move { body.len().to_string() };
    use Permission::{ControlAnyTest, DriveAgent, ReadMetrics, ReadTests, SubmitTest};
    Routes::default()
        .health()
        .docs("ok".into())
        .add(ReadMetrics, Method::GET, "/metrics", ok)
        .add(ReadMetrics, Method::GET, "/metrics/long", long)
        .add(ReadTests, Method::GET, "/see", ok)
        .add(SubmitTest, Method::POST, "/do", length)
        // The same path for others.
        .add(ControlAnyTest, Method::PUT, "/metrics", ok)
        // Only an agent has such a route.
        .add(DriveAgent, Method::POST, "/drive", ok)
}

fn start(mut service: Service, change: impl FnOnce(&mut Service)) -> SocketAddr {
    change(&mut service);
    let addr = service.local_addr().unwrap();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        runtime.unwrap().block_on(service.serve(routes()))
    });
    addr
}

fn api(access: Access) -> Service {
    Service::bind(Port::Api, "127.0.0.1:0", access).unwrap()
}

fn service(access: Access) -> SocketAddr {
    start(api(access), |_| ())
}

/// Send this and return everything that comes back.
fn exchange(addr: SocketAddr, sent: &str) -> String {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    // The service may have had enough before the end.
    let _ = stream.write_all(sent.as_bytes());
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    String::from_utf8(answer).unwrap()
}

fn status(addr: SocketAddr, request: &str, headers: &str, body: &str) -> u16 {
    let host = match headers.contains("Host:") {
        true => "",
        false => "Host: 127.0.0.1\r\n",
    };
    let length = match body.is_empty() {
        true => String::new(),
        false => format!("Content-Length: {}\r\n", body.len()),
    };
    let head = format!("{request} HTTP/1.1\r\n{host}{headers}{length}Connection: close\r\n\r\n");
    let answer = exchange(addr, &(head + body));
    let status = answer
        .split(' ')
        .nth(1)
        .unwrap_or_else(|| panic!("{answer:?}"));
    status.parse().unwrap()
}

#[test]
fn everything_needs_its_permission() {
    let addr = service(protected());
    let wrong = "Authorization: Bearer example-for-nothing\r\n";
    let basic = "Authorization: Basic example-for-control\r\n";
    for (request, nobody, metrics, control) in [
        ("GET /health", 200, 200, 200),
        ("GET /docs", 200, 200, 200),
        ("GET /metrics", 401, 200, 200),
        ("HEAD /metrics", 401, 200, 200),
        ("GET /see", 401, 403, 200),
        ("POST /do", 401, 403, 200),
        // Nothing is there, but whoever may do nothing is refused all the same.
        ("GET /unknown", 401, 404, 404),
        ("GET /metrics/", 401, 404, 404),
        ("GET //metrics", 401, 404, 404),
        ("POST /unknown", 401, 404, 404),
        ("DELETE /see", 401, 405, 405),
        ("DELETE /health", 401, 405, 405),
    ] {
        for header in ["", wrong, basic] {
            assert_eq!(
                status(addr, request, header, ""),
                nobody,
                "{request} {header}"
            );
        }
        assert_eq!(status(addr, request, METRICS, ""), metrics, "{request}");
        assert_eq!(status(addr, request, CONTROL, ""), control, "{request}");
    }
}

#[test]
fn a_metrics_service_can_be_open_or_not() {
    let open = Service::bind_metrics("127.0.0.1:0", None).unwrap();
    let open = start(open, |_| ());
    // The name does not matter, as there is nothing to be done.
    assert_eq!(
        status(open, "GET /metrics", "Host: agent.example\r\n", ""),
        200
    );
    let secret = token("example-for-metrics");
    let closed = Service::bind_metrics("127.0.0.1:0", secret).unwrap();
    let closed = start(closed, |_| ());
    assert_eq!(status(closed, "GET /metrics", "", ""), 401);
    assert_eq!(status(closed, "GET /metrics", METRICS, ""), 200);
}

/// Nobody has to prove anything there, so nobody may cost much.
#[test]
fn a_metrics_service_reads_no_bodies() {
    let head = |headers: &str| {
        let length = "Content-Length: 60000000\r\n";
        format!("POST /metrics HTTP/1.1\r\nHost: x\r\n{headers}{JSON}{length}\r\n")
    };
    let secret = token("example-for-metrics");
    for (token, headers) in [(None, ""), (secret, METRICS)] {
        let service = Service::bind_metrics("127.0.0.1:0", token).unwrap();
        let addr = start(service, |_| ());
        // The body never comes, but the answer does.
        let started = Instant::now();
        let answer = exchange(addr, &head(headers));
        assert!(answer.contains(" 405 "), "{answer}");
        assert!(answer.contains("allow: GET, HEAD"), "{answer}");
        let other = head(headers).replace("/metrics", "/other");
        assert!(exchange(addr, &other).contains(" 405 "));
        assert!(started.elapsed() < Duration::from_secs(10));
    }
    // The same for those who can only read metrics of another service.
    let addr = service(protected());
    for (path, status) in [("/metrics", "405"), ("/do", "403"), ("/other", "404")] {
        let answer = exchange(addr, &head(METRICS).replace("/metrics", path));
        assert!(answer.contains(&format!(" {status} ")), "{answer}");
    }
}

#[test]
fn a_refusal_says_what_is_missing() {
    let addr = service(protected());
    for (headers, reason) in [
        ("", "a valid token is required"),
        (METRICS, "this token is only for metrics"),
    ] {
        let sent = format!("POST /do HTTP/1.1\r\nHost: x\r\n{headers}\r\n");
        let answer = exchange(addr, &sent);
        assert!(answer.contains(reason), "{answer}");
    }
}

/// A client that is allowed to send something has sent it before it reads the
/// answer.
#[test]
fn a_connection_can_be_used_after_a_wrong_path() {
    let addr = service(protected());
    let stream = TcpStream::connect(addr).unwrap();
    let body = format!("{CONTROL}{JSON}Content-Length: 2\r\n\r\n{{}}");
    for (request, rest, status) in [
        ("POST /other", &body, " 404 "),
        ("DELETE /do", &body, " 405 "),
        ("GET /see", &format!("{CONTROL}\r\n"), " 200 "),
    ] {
        let sent = format!("{request} HTTP/1.1\r\nHost: x\r\n{rest}");
        let answer = ask(&stream, &sent).unwrap();
        assert!(answer.contains(status), "{request}: {answer}");
    }
}

#[test]
fn a_metrics_service_has_nothing_else() {
    let addr = start(Service::bind_metrics("127.0.0.1:0", None).unwrap(), |_| ());
    assert_eq!(status(addr, "GET /metrics", "", ""), 200);
    for path in ["/health", "/docs", "/see", "/other"] {
        assert_eq!(status(addr, &format!("GET {path}"), "", ""), 404, "{path}");
    }
}

#[test]
fn an_open_metrics_service_gives_nobody_more_time() {
    let patience = Duration::from_secs(1);
    let open = |keep: bool| {
        let service = Service::bind_metrics("127.0.0.1:0", None).unwrap();
        let addr = start(service, |s| s.guard.limits.unproven = patience);
        let started = Instant::now();
        let end = if keep { "" } else { "\r\n" };
        let answer = exchange(addr, &format!("GET /metrics HTTP/1.1\r\nHost: x\r\n{end}"));
        (answer, started.elapsed())
    };
    // This client would like to stay.
    let (answer, took) = open(false);
    assert!(
        answer.contains(" 200 ") && took < patience,
        "{answer} {took:?}"
    );
    // And this one never comes to an end.
    assert!(open(true).1 < Duration::from_secs(10));

    // Nor does it help not to read the answer.
    let service = Service::bind_metrics("127.0.0.1:0", None).unwrap();
    let addr = start(service, |s| s.guard.limits.unproven = patience);
    let mut stream = TcpStream::connect(addr).unwrap();
    let request = b"GET /metrics/long HTTP/1.1\r\nHost: x\r\n\r\n";
    stream.write_all(request).unwrap();
    std::thread::sleep(patience * 3);
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    assert!(
        !answer.is_empty() && answer.len() < LONG,
        "{}",
        answer.len()
    );
}

#[test]
fn an_open_service_is_not_for_proxies() {
    let open = service(Access::default());
    let closed = service(protected());
    let forced = service(Access {
        allow_unauthenticated_remote_control: true,
        ..Default::default()
    });
    for header in [
        "Forwarded: for=192.0.2.1",
        "X-Forwarded-For: 192.0.2.1",
        "x-forwarded-proto: https",
        "X-Real-IP: 192.0.2.1",
        "Via: 1.1 proxy",
    ] {
        let header = format!("{header}\r\n");
        assert_eq!(status(open, "GET /see", &header, ""), 403, "{header}");
        assert_eq!(status(forced, "GET /see", &header, ""), 200);
        let headers = format!("{CONTROL}{header}");
        assert_eq!(status(closed, "GET /see", &headers, ""), 200);
    }
}

#[test]
fn an_open_service_only_answers_to_names_of_this_machine() {
    let addr = service(Access {
        allowed_hosts: vec!["Agent.example".into()],
        ..Default::default()
    });
    let see = |host: &str| status(addr, "GET /see", &format!("Host: {host}\r\n"), "");
    for known in [
        "127.0.0.1:9090",
        "[::1]:9090",
        "192.0.2.1",
        "LocalHost:1",
        "localhost.",
        "agent.example:9090",
    ] {
        assert_eq!(see(known), 200, "{known}");
    }
    for unknown in [
        "elsewhere.example",
        "localhost.elsewhere.example",
        "x.localhost",
    ] {
        assert_eq!(see(unknown), 403, "{unknown}");
    }
    for invalid in ["", "localhost\r\nHost: localhost", "x@localhost"] {
        assert_eq!(see(invalid), 400, "{invalid}");
    }
    // Two names for one request.
    let request = "GET http://elsewhere.example/see";
    assert_eq!(status(addr, request, "Host: localhost\r\n", ""), 400);
    let missing = exchange(addr, "GET /see HTTP/1.0\r\n\r\n");
    assert!(missing.contains(" 400 "), "{missing}");

    // With credentials, the name does not matter.
    let addr = service(protected());
    let headers = format!("Host: elsewhere.example\r\n{CONTROL}");
    assert_eq!(status(addr, "GET /see", &headers, ""), 200);
}

#[test]
fn other_web_sites_cannot_use_a_service() {
    let addr = service(Access {
        allowed_hosts: vec!["dashboard.example".into()],
        ..Default::default()
    });
    let post = |headers: &str, body| status(addr, "POST /do", headers, body);
    let host = "Host: localhost:9090\r\n";
    for (origin, expected) in [
        ("http://localhost:9090", 200),
        ("https://dashboard.example", 200),
        ("http://localhost:3000", 403),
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
    let addr = service(Access::default());
    let answer = exchange(
        addr,
        "GET /docs HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    let policy = "content-security-policy: sandbox allow-scripts";
    assert!(answer.contains(policy), "{answer}");
    assert!(!answer.contains("allow-same-origin"));
    assert!(!answer.to_lowercase().contains("access-control-allow"));
}

#[test]
fn a_body_is_only_read_after_authentication() {
    let addr = service(protected());
    let post = |headers: &str, length: usize| {
        format!("POST /do HTTP/1.1\r\nHost: x\r\n{headers}{JSON}Content-Length: {length}\r\n\r\n")
    };
    // The body never comes, but the answer does.
    let started = Instant::now();
    let refused = exchange(addr, &post("", 1000));
    assert!(refused.contains(" 401 "), "{refused}");
    let large = exchange(addr, &post(CONTROL, MAX_BODY_BYTES + 1));
    assert!(large.contains(" 413 "), "{large}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_chunked_body_is_limited_too() {
    let addr = service(protected());
    let mut stream = TcpStream::connect(addr).unwrap();
    let head = format!(
        "POST /do HTTP/1.1\r\nHost: x\r\n{CONTROL}{JSON}Transfer-Encoding: chunked\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).unwrap();
    let mut answers = stream.try_clone().unwrap();
    let writer = std::thread::spawn(move || {
        let chunk = [b"100000\r\n".as_slice(), &vec![b' '; 0x100000], b"\r\n"].concat();
        (0..80).all(|_| stream.write_all(&chunk).is_ok())
    });
    let mut answer = [0; 32];
    answers.read_exact(&mut answer).unwrap();
    let answer = String::from_utf8_lossy(&answer);
    assert!(answer.contains(" 413 "), "{answer}");
    // It could send everything.
    assert!(writer.join().unwrap());
}

/// Otherwise it would see a broken connection instead.
#[test]
fn whoever_sends_too_much_gets_to_know_it() {
    let addr = service(protected());
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let length = MAX_BODY_BYTES + (1 << 20);
    let head =
        format!("POST /do HTTP/1.1\r\nHost: x\r\n{CONTROL}{JSON}Content-Length: {length}\r\n\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    for _ in 0..length >> 20 {
        stream.write_all(&vec![b' '; 1 << 20]).unwrap();
    }
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.contains(" 413 "), "{answer}");
    assert!(answer.contains(r#""ok":false"#), "{answer}");
}

#[test]
fn whoever_asks_before_sending_too_much_need_not_send_it() {
    let addr = service(protected());
    let post = |length: usize| {
        let expect = "Expect: 100-continue\r\nConnection: close\r\n";
        format!(
            "POST /do HTTP/1.1\r\nHost: x\r\n{CONTROL}{JSON}{expect}Content-Length: {length}\r\n\r\n"
        )
    };
    let refused = exchange(addr, &post(MAX_BODY_BYTES + 1));
    assert!(refused.starts_with("HTTP/1.1 413 "), "{refused}");
    // One that is not too large is welcome.
    let accepted = exchange(addr, &(post(2) + "{}"));
    assert!(accepted.starts_with("HTTP/1.1 100 "), "{accepted}");
    assert!(accepted.contains(" 200 "), "{accepted}");
}

#[test]
fn a_method_that_a_path_does_not_have_is_refused_like_everything_else() {
    let addr = service(protected());
    for (request, allowed) in [
        ("DELETE /do", "POST"),
        ("POST /see", "GET,HEAD"),
        ("POST /health", "GET,HEAD"),
    ] {
        let sent = format!("{request} HTTP/1.1\r\nHost: x\r\n{CONTROL}Connection: close\r\n\r\n");
        let answer = exchange(addr, &sent);
        assert!(answer.contains(" 405 "), "{answer}");
        let head = answer.to_lowercase();
        let allow = format!("\r\nallow: {}\r\n", allowed.to_lowercase());
        assert!(head.contains(&allow), "{answer}");
        let (_, body) = answer.split_once("\r\n\r\n").unwrap();
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["ok"], false);
        assert!(body["error"].as_str().unwrap().contains("method"), "{body}");
    }
    // Whoever may do nothing is refused as anywhere else.
    assert_eq!(status(addr, "DELETE /do", "", ""), 401);
}

#[test]
fn nobody_can_occupy_a_service_without_credentials() {
    let patience = Duration::from_millis(1000);
    let addr = start(api(protected()), |s| {
        s.guard.limits.unproven = patience;
        s.guard.limits.body = patience;
    });
    let ends_after = |mut stream: &TcpStream| {
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let started = Instant::now();
        // An error if it was reset.
        let _ = stream.read_to_end(&mut Vec::new());
        started.elapsed()
    };
    // One says nothing, the other something every now and then.
    let silent = TcpStream::connect(addr).unwrap();
    let mut slow = TcpStream::connect(addr).unwrap();
    slow.write_all(b"GET /health HTTP/1.1\r\nHost: x\r\n")
        .unwrap();
    let mut dripping = slow.try_clone().unwrap();
    let dripper = std::thread::spawn(move || {
        while dripping.write_all(b"X: y\r\n").is_ok() {
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    assert!(ends_after(&silent) < Duration::from_secs(10));
    assert!(ends_after(&slow) < Duration::from_secs(10));
    dripper.join().unwrap();

    // Nor by asking again and again for what is public.
    let mut keen = TcpStream::connect(addr).unwrap();
    let started = Instant::now();
    while keen
        .write_all(b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n")
        .is_ok()
    {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(keen);

    // Whoever has credentials can stay, but has to send a body in time.
    let mut trusted = TcpStream::connect(addr).unwrap();
    for _ in 0..6 {
        let request = format!("GET /see HTTP/1.1\r\nHost: x\r\n{CONTROL}\r\n");
        trusted.write_all(request.as_bytes()).unwrap();
        let mut answer = [0; 1024];
        let n = trusted.read(&mut answer).unwrap();
        assert!(answer[..n].starts_with(b"HTTP/1.1 200"));
        std::thread::sleep(patience / 4);
    }
    let late = exchange(
        addr,
        &format!("POST /do HTTP/1.1\r\nHost: x\r\n{CONTROL}{JSON}Content-Length: 5\r\n\r\n"),
    );
    assert!(late.contains(" 408 "), "{late}");
}

/// Send this on an open connection. Returns the answer, if there is one.
fn ask(mut stream: impl Read + Write, request: &str) -> Option<String> {
    stream.write_all(request.as_bytes()).ok()?;
    let mut answer = [0; 1024];
    let n = stream.read(&mut answer).ok().filter(|n| *n > 0)?;
    Some(String::from_utf8_lossy(&answer[..n]).into())
}

/// A service with only a few places for connections.
fn small_service(access: Access) -> SocketAddr {
    start(api(access), |s| {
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
fn connections_without_credentials_do_not_keep_others_out() {
    let addr = small_service(protected());
    let see = format!("GET /see HTTP/1.1\r\nHost: x\r\n{CONTROL}\r\n");
    let trusted = TcpStream::connect(addr).unwrap();
    assert!(ask(&trusted, &see).unwrap().contains(" 200 "));
    let others: Vec<_> = (0..200)
        .map(|_| TcpStream::connect(addr).unwrap())
        .collect();
    assert_eq!(status(addr, "GET /see", CONTROL, ""), 200);
    assert!(ask(&trusted, &see).unwrap().contains(" 200 "));

    // Another one took the place of an eighth for a moment.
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

#[test]
fn whoever_finds_no_place_is_told_so() {
    let addr = small_service(protected());
    let see = |token: &str| format!("GET /metrics HTTP/1.1\r\nHost: x\r\n{token}\r\n");
    let connect = || TcpStream::connect(addr).unwrap();
    let (metrics, first, second) = (connect(), connect(), connect());
    for (stream, token) in [(&metrics, METRICS), (&first, CONTROL)] {
        assert!(ask(stream, &see(token)).unwrap().contains(" 200 "));
    }
    let answer = ask(connect(), &see(METRICS)).unwrap();
    assert!(answer.contains(" 503 "), "{answer}");
    // To control the service is more important than to read its metrics.
    assert!(ask(&second, &see(CONTROL)).unwrap().contains(" 200 "));
    assert!(ask(&metrics, &see(METRICS)).is_none());
    assert_eq!(status(addr, "GET /see", CONTROL, ""), 503);
    // This needs no place of that kind.
    assert_eq!(status(addr, "GET /health", "", ""), 200);
    drop(first);
    let started = Instant::now();
    while status(addr, "GET /see", CONTROL, "") != 200 {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Server and client that trust the same CA.
fn certificates() -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
    use rustls::pki_types::PrivatePkcs8KeyDer;
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca = rcgen::CertificateParams::new(vec![]).unwrap();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca = ca.self_signed(&ca_key).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca.der().clone()).unwrap();
    let roots = Arc::new(roots);
    let signed = |name: &str| {
        let key = rcgen::KeyPair::generate().unwrap();
        let params = rcgen::CertificateParams::new(vec![name.into()]).unwrap();
        let cert = params.signed_by(&key, &ca, &ca_key).unwrap();
        let key = PrivatePkcs8KeyDer::from(key.serialize_der());
        (vec![cert.der().clone()], key.into())
    };
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        roots.clone(),
        provider.clone(),
    );
    let (cert, key) = signed("localhost");
    let server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(verifier.build().unwrap())
        .with_single_cert(cert, key);
    let (cert, key) = signed("leader.example");
    let client = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_client_auth_cert(cert, key);
    (Arc::new(server.unwrap()), Arc::new(client.unwrap()))
}

/// It is told so before its request is complete, so that nothing has to be kept.
#[test]
fn a_client_without_tls_is_told_that_it_needs_it() {
    let addr = service(Access {
        tls: Some(certificates().0),
        ..Default::default()
    });
    let long = format!("GET / HTTP/1.1\r\nX: {}", "y".repeat(500_000));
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
    }
}

#[test]
fn a_head_cannot_be_longer_than_the_buffer() {
    let addr = service(protected());
    let head = |length| {
        format!(
            "GET /health HTTP/1.1\r\nHost: x\r\nX: {}",
            "y".repeat(length)
        )
    };
    let answer = exchange(
        addr,
        &format!("{}\r\nConnection: close\r\n\r\n", head(12_000)),
    );
    assert!(answer.contains(" 200 "), "{answer}");
    // It gets no time to go on.
    let started = Instant::now();
    let answer = exchange(addr, &head(20_000));
    assert!(answer.is_empty() || answer.contains(" 431 "), "{answer}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// The same while a TLS handshake goes on. A client with an accepted certificate
/// can stay before it has asked for anything.
#[test]
fn unfinished_handshakes_do_not_keep_others_out() {
    let (server, client) = certificates();
    let access = |trusted: &str| Access {
        tls: Some(server.clone()),
        trusted_sans: vec![trusted.into()],
        ..Default::default()
    };
    let see = "GET /see HTTP/1.1\r\nHost: x\r\n\r\n";
    for (trusted, stays) in [("leader.example", true), ("somebody.example", false)] {
        let addr = small_service(access(trusted));
        let connect = || {
            let name = "localhost".try_into().unwrap();
            let mut tls = rustls::ClientConnection::new(client.clone(), name).unwrap();
            let mut stream = TcpStream::connect(addr).unwrap();
            while tls.is_handshaking() {
                tls.complete_io(&mut stream).unwrap();
            }
            rustls::StreamOwned::new(tls, stream)
        };
        let mut first = connect();
        // The service has seen its certificate when it knows the next one.
        let answer = ask(connect(), see).unwrap();
        assert_eq!(answer.contains(" 200 "), stays, "{answer}");
        // A ClientHello that says it is longer.
        let _others: Vec<_> = (0..200)
            .map(|_| {
                let mut stream = TcpStream::connect(addr).unwrap();
                stream.write_all(&[22, 3, 1, 2, 0, 1]).unwrap();
                stream
            })
            .collect();
        assert!(ask(connect(), see).is_some());
        assert_eq!(ask(&mut first, see).is_some(), stays);
    }
}

#[test]
fn methods_of_a_path_can_need_different_permissions() {
    let addr = service(protected());
    let put = |token: &str| status(addr, "PUT /metrics", &format!("{token}{JSON}"), "{}");
    assert_eq!(status(addr, "GET /metrics", METRICS, ""), 200);
    assert_eq!((put(METRICS), put(CONTROL)), (403, 200));
}

/// The same credentials stand for somebody else there.
#[test]
fn control_of_an_agent_is_not_control_of_an_api() {
    for (port, see, drive) in [(Port::Api, 200, 403), (Port::Agent, 403, 200)] {
        let service = Service::bind(port, "127.0.0.1:0", protected()).unwrap();
        let addr = start(service, |_| ());
        for (request, expected) in [
            ("GET /see", see),
            ("POST /do", see),
            ("POST /drive", drive),
            ("GET /metrics", 200),
        ] {
            let status = status(addr, request, CONTROL, "");
            assert_eq!(status, expected, "{port:?}: {request}");
        }
        assert_eq!(status(addr, "GET /see", METRICS, ""), 403);
        assert_eq!(status(addr, "POST /drive", METRICS, ""), 403);
    }
}

/// Even on a service that everybody may control.
#[test]
fn a_request_that_nobody_has_identified_is_refused() {
    let guard = Guard::new(Port::Api, Access::default(), Limits::default());
    let needed = (Arc::new(guard), Permission::ReadMetrics);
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
        .map(|r| (r.method.as_str(), r.path, r.permission))
        .collect();
    use Permission::*;
    let expected = [
        ("GET", "/health", None),
        ("GET", "/docs", None),
        ("GET", "/metrics", Some(ReadMetrics)),
        ("GET", "/metrics/long", Some(ReadMetrics)),
        ("GET", "/see", Some(ReadTests)),
        ("POST", "/do", Some(SubmitTest)),
        ("PUT", "/metrics", Some(ControlAnyTest)),
        ("POST", "/drive", Some(DriveAgent)),
    ];
    assert_eq!(list, expected);
}

#[test]
#[should_panic(expected = "GET /see exists")]
fn a_route_can_only_be_added_once() {
    routes().add(Permission::DriveAgent, Method::GET, "/see", || async {});
}

/// Whoever may only look must not find a route that does something.
#[test]
#[should_panic(expected = "ReadTests is not enough for POST /stop")]
fn looking_changes_nothing() {
    routes().add(Permission::ReadTests, Method::POST, "/stop", || async {});
}
