//! Whole services, reached over the network.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use axum::http::Method;

use crate::{Access, Role, Routes, Service, Token, MAX_BODY_BYTES};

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
    Routes::default()
        .add(Role::Nobody, Method::GET, "/health", ok)
        .page("/docs", "ok".into())
        .add(Role::Metrics, Method::GET, "/metrics", ok)
        .add(Role::Metrics, Method::GET, "/metrics/long", || async {
            "x".repeat(LONG)
        })
        .add(
            Role::Control,
            Method::POST,
            "/do",
            |body: String| async move { body.len().to_string() },
        )
        .add(Role::Control, Method::GET, "/see", ok)
        // The same path for others.
        .add(Role::Control, Method::PUT, "/metrics", ok)
        .fallback(|| async { "fallback" })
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

fn service(access: Access) -> SocketAddr {
    start(Service::bind("127.0.0.1:0", access).unwrap(), |_| ())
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
fn everything_needs_the_role_that_is_not_said_to_need_less() {
    let addr = service(protected());
    let wrong = "Authorization: Bearer example-for-nothing\r\n";
    let basic = "Authorization: Basic example-for-control\r\n";
    for (request, nobody, metrics) in [
        ("GET /health", 200, 200),
        ("GET /docs", 200, 200),
        ("GET /metrics", 401, 200),
        ("HEAD /metrics", 401, 200),
        ("GET /see", 401, 403),
        ("POST /do", 401, 403),
        ("GET /unknown", 401, 403),
        ("GET /metrics/", 401, 403),
        ("GET //metrics", 401, 403),
    ] {
        for header in ["", wrong, basic] {
            assert_eq!(
                status(addr, request, header, ""),
                nobody,
                "{request} {header}"
            );
        }
        assert_eq!(status(addr, request, METRICS, ""), metrics, "{request}");
        assert_eq!(status(addr, request, CONTROL, ""), 200, "{request}");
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
        let other = head(headers).replace("/metrics", "/other");
        assert!(exchange(addr, &other).contains(" 405 "));
        assert!(started.elapsed() < Duration::from_secs(10));
    }
    // The same for those who can only read metrics of another service.
    let addr = service(protected());
    let answer = exchange(addr, &head(METRICS));
    assert!(answer.contains(" 405 "), "{answer}");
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
    drop(writer);
}

#[test]
fn nobody_can_occupy_a_service_without_credentials() {
    let patience = Duration::from_millis(1000);
    let addr = start(Service::bind("127.0.0.1:0", protected()).unwrap(), |s| {
        s.guard.limits.unproven = patience;
        s.guard.limits.body = patience;
        s.guard.limits.connections = 2;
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
    let third = TcpStream::connect(addr).unwrap();
    assert!(ends_after(&third) < patience, "more than two");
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

#[test]
fn methods_of_a_path_can_need_different_roles() {
    let addr = service(protected());
    let put = |token: &str| status(addr, "PUT /metrics", &format!("{token}{JSON}"), "{}");
    assert_eq!(status(addr, "GET /metrics", METRICS, ""), 200);
    assert_eq!((put(METRICS), put(CONTROL)), (403, 200));
    assert_eq!(routes().list().len(), 7);
}
