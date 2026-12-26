//! The HTTP client against servers that do unusual things.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener};
use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use futures_util::future::join_all;
use http::{Method, Response};
use http_body_util::BodyExt;
use netanvil_http::{Capture, CaptureHeaders, HttpConfig, HttpExecutor, HttpExecutorFactory};
use netanvil_http::{HeaderTransformer, ObserveConfig};
use netanvil_metrics::{CpuAffinityCounters, HealthCounters, TcpHealthCounters};
use netanvil_topology::{affinity, pin_current_thread, Thread};
use netanvil_types::target::Targets;
use netanvil_types::{
    ClientError, ConnectionPolicy, DnsMode, ExecutionError, ExecutionResult, FastOpenCounts,
    HttpRequestSpec, HttpVersion, Protocol, RequestExecutor, RequestTransformer,
};

fn capture_all(config: HttpConfig) -> HttpConfig {
    HttpConfig {
        capture: Capture {
            headers: CaptureHeaders::All,
            body: true,
        },
        ..config
    }
}

fn timeout(ms: u64) -> HttpConfig {
    HttpConfig {
        request_timeout: Duration::from_millis(ms),
        ..Default::default()
    }
}

fn version(http_version: HttpVersion) -> HttpConfig {
    HttpConfig {
        http_version,
        ..Default::default()
    }
}

/// Answer every request on a connection with `response`.
fn canned(response: &'static [u8]) -> RawServer {
    raw_server(move |_, mut stream| {
        while read_request(&stream).is_some() {
            if stream.write_all(response).is_err() {
                return;
            }
        }
    })
}

// --- Responses ---

#[test]
fn responses_of_every_shape_leave_the_connection_usable() {
    let cases: [(&str, &[u8], u16, Option<&str>); 7] = [
        ("GET", b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello", 200, Some("hello")),
        ("GET", b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n", 200, Some("")),
        (
            "GET",
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n3\r\nhel\r\n2\r\nlo\r\n0\r\n\r\n",
            200,
            Some("hello"),
        ),
        (
            "GET",
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n",
            200,
            Some(""),
        ),
        // These have no body, whatever the headers say.
        ("HEAD", b"HTTP/1.1 200 OK\r\ncontent-length: 1000\r\n\r\n", 200, None),
        ("GET", b"HTTP/1.1 204 No Content\r\n\r\n", 204, None),
        ("GET", b"HTTP/1.1 304 Not Modified\r\ncontent-length: 9\r\n\r\n", 304, None),
    ];
    for (method, response, status, body) in cases {
        let server = canned(response);
        block_on(async {
            let executor = HttpExecutor::with_config(capture_all(timeout(2000)));
            for _ in 0..3 {
                let mut spec = get(server.url());
                spec.method = method.parse().unwrap();
                let result = send(&executor, spec).await;
                let case = String::from_utf8_lossy(response);
                assert!(result.error.is_none(), "{case}: {:?}", result.error);
                assert_eq!(result.status, Some(status), "{case}");
                assert_eq!(result.response_body.as_deref(), body.map(str::as_bytes));
                let size = body.map_or(0, str::len) as u64;
                assert_eq!(result.response_size, size, "{case}");
                // The head, the framing of the body and trailers as well.
                assert_eq!(result.bytes_received, response.len() as u64, "{case}");
            }
        });
        assert_eq!(server.accepted(), 1);
    }
}

#[test]
fn large_bodies_arrive_complete_in_both_directions() {
    let certs = Certs::new();
    for (tls, alpn) in [(None, HttpVersion::Http1), (None, HttpVersion::Http2c)]
        .into_iter()
        .chain([HttpVersion::Http1, HttpVersion::Http2].map(|v| {
            let tls = certs.server(&["h2", "http/1.1"]);
            (Some(tls), v)
        }))
    {
        let scheme = if tls.is_some() { "https" } else { "http" };
        let server = hyper_server(tls, |request| async {
            let body = request.into_body().collect().await.unwrap().to_bytes();
            Response::new(full(body))
        });
        let body: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        block_on(async {
            let executor = HttpExecutor::with_config(HttpConfig {
                tls: certs.client(),
                ..capture_all(version(alpn))
            });
            let result = send(
                &executor,
                HttpRequestSpec {
                    method: Method::POST,
                    body: Some(body.clone().into()),
                    ..get(server.url(scheme))
                },
            )
            .await;
            assert_ok(&result);
            assert!(result.response_body.unwrap() == body, "body differs");
            assert_eq!(result.response_size, body.len() as u64);
            let overhead = result.bytes_sent - body.len() as u64;
            assert!((30..20_000).contains(&overhead), "{overhead}");
            let overhead = result.bytes_received - body.len() as u64;
            assert!((30..20_000).contains(&overhead), "{overhead}");
        });
    }
}

/// On connections that are used again and shared, every byte counts once, and
/// what TLS adds does not.
#[test]
fn the_bytes_of_all_requests_are_those_that_the_server_counted() {
    compare_bytes(false);
    // The first request of a connection then takes another way to the server.
    netanvil_test_servers::network::private(&[("tcp_fastopen", "1027")], || {
        assert!(compare_bytes(true).accepted >= 3);
    });
}

#[track_caller]
fn compare_bytes(tcp_fast_open: bool) -> FastOpenCounts {
    let mut opened = FastOpenCounts::default();
    let certs = Certs::new();
    for (is_tls, http_version) in [
        (false, HttpVersion::Http1),
        (false, HttpVersion::Http2c),
        (true, HttpVersion::Http1),
        (true, HttpVersion::Http2),
    ] {
        let case = format!("{is_tls} {http_version:?} {tcp_fast_open}");
        let tls = is_tls.then(|| certs.server(&["h2", "http/1.1"]));
        let server = hyper_server(tls, |request| async move {
            let size = request.uri().path().len() * 1000;
            Response::new(full(vec![b'x'; size]))
        });
        let config = HttpConfig {
            tls: certs.client(),
            tcp_fast_open,
            ..version(http_version)
        };
        let results = block_on(async {
            let executor = HttpExecutor::with_config(config);
            let url = server.url(if is_tls { "https" } else { "http" });
            let mut results = Vec::new();
            for n in 0..5 {
                let spec = get(format!("{url}{}", "a".repeat(n)));
                results.push(send(&executor, spec).await);
                let some = (0..n).map(|_| send(&executor, get(&url)));
                results.extend(join_all(some).await);
            }
            results
        });
        results.iter().for_each(assert_ok);
        let sum = |of: fn(&ExecutionResult) -> u64| results.iter().map(of).sum::<u64>();
        let seen = || {
            let [written, read] = [&server.seen.written, &server.seen.read];
            (written.load(Ordering::SeqCst), read.load(Ordering::SeqCst))
        };
        let counted = (sum(|r| r.bytes_received), sum(|r| r.bytes_sent));
        // The server counts what it wrote after the client may have got it.
        let start = Instant::now();
        while seen() != counted && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(counted, seen(), "{case}");
        assert!(sum(|r| r.response_size) < counted.0, "{case}");
        let outcomes = results.iter().filter_map(|r| r.timing.fast_open);
        outcomes.for_each(|outcome| opened.add(outcome));
    }
    opened
}

#[test]
fn only_the_named_headers_are_captured() {
    let server = canned(
        b"HTTP/1.1 200 OK\r\nX-Load: 7\r\nX-Other: 1\r\nx-load: 8\r\nX-Name: J\xf6rg\r\ncontent-length: 1\r\n\r\nx",
    );
    let run = |capture| {
        block_on(async {
            let executor = HttpExecutor::with_config(HttpConfig {
                capture,
                ..Default::default()
            });
            send(&executor, get(server.url())).await
        })
    };
    let result = run(Capture::default());
    assert_eq!(
        (result.response_headers, result.response_body),
        (None, None)
    );

    let names = ["x-load", "x-name", "x-absent"].map(http::HeaderName::from_static);
    let result = run(Capture {
        headers: CaptureHeaders::Named(names.to_vec()),
        body: false,
    });
    let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
    assert_eq!(
        result.response_headers.unwrap(),
        [
            pair("x-load", "7"),
            pair("x-load", "8"),
            pair("x-name", "J\u{fffd}rg")
        ]
    );
    assert_eq!(result.response_body, None);
    // The body counts whether it is kept or not.
    assert_eq!(result.response_size, 1);
}

/// Plugins get them in this order, or only the last value of each name.
#[test]
fn values_of_a_header_are_captured_together() {
    let server = canned(
        b"HTTP/1.1 200 OK\r\nSet-Cookie: a\r\nVia: 1\r\nset-cookie: b\r\nVia: 2\r\ncontent-length: 0\r\n\r\n",
    );
    let result = block_on(async {
        let executor = HttpExecutor::with_config(capture_all(HttpConfig::default()));
        send(&executor, get(server.url())).await
    });
    let headers = result.response_headers.unwrap();
    let captured: Vec<_> = headers.iter().map(|(k, v)| format!("{k}: {v}")).collect();
    assert_eq!(
        captured,
        [
            "set-cookie: a",
            "set-cookie: b",
            "via: 1",
            "via: 2",
            "content-length: 0"
        ]
    );
}

// --- Requests ---

#[test]
fn requests_are_written_as_specified() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    let server = raw_server(move |_, mut stream| {
        while let Some(head) = read_request(&stream) {
            log.lock().unwrap().push(head.to_ascii_lowercase());
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
        }
    });
    block_on(async {
        let executor = HttpExecutor::new();
        let url = format!("{}a/b?q=1&r=%20#fragment", server.url());
        let sent = send(&executor, with_header(get(url), "X-Id", "9")).await;
        assert_ok(&sent);
        let host = with_header(get(server.url()), "Host", "example.com");
        assert_ok(&send(&executor, host).await);
        let spec = HttpRequestSpec {
            method: Method::POST,
            body: Some(b"12345"[..].into()),
            ..get(server.url())
        };
        let post = send(&executor, spec).await;
        assert_ok(&post);

        let seen = seen.lock().unwrap();
        assert!(seen[0].starts_with("get /a/b?q=1&r=%20 http/1.1\r\n"));
        assert!(seen[0].contains(&format!("host: {}\r\n", server.addr)));
        assert!(seen[0].contains("x-id: 9\r\n"));
        assert!(seen[1].contains("host: example.com\r\n"));
        assert_eq!(seen[1].matches("host:").count(), 1);
        // Everything that was written counts, not only the body.
        assert_eq!(sent.bytes_sent, seen[0].len() as u64 + 2);
        assert_eq!(post.bytes_sent, seen[2].len() as u64 + 2 + 5);
    });
}

/// As curl and browsers do. Some servers refuse a POST that does not say how
/// long it is, and a GET has no use for it.
#[test]
fn an_empty_body_is_announced_only_where_one_belongs() {
    let (seen_tx, seen) = channel();
    let server = raw_server(move |_, mut stream| {
        while let Some(head) = read_request(&stream) {
            seen_tx.send(head.to_ascii_lowercase()).unwrap();
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
        }
    });
    block_on(async {
        let executor = HttpExecutor::new();
        for (method, announced) in [
            (Method::GET, false),
            (Method::HEAD, false),
            (Method::DELETE, false),
            (Method::OPTIONS, false),
            (Method::POST, true),
            (Method::PUT, true),
            (Method::PATCH, true),
        ] {
            let spec = HttpRequestSpec {
                method: method.clone(),
                ..get(server.url())
            };
            assert_ok(&send(&executor, spec).await);
            let head = seen.recv().unwrap();
            assert_eq!(head.contains("content-length: 0\r\n"), announced, "{head}");
        }
    });
}

/// The same whether they are valid, and parsed only once, or not.
#[test]
fn configured_headers_follow_those_of_the_request() {
    let (seen_tx, seen) = channel();
    let server = raw_server(move |_, mut stream| {
        while let Some(head) = read_request(&stream) {
            seen_tx.send(head.to_ascii_lowercase()).unwrap();
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nx-c: 1\r\ncontent-length: 0\r\n\r\n");
        }
    });
    let headers = |list: &[(&str, &str)]| -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    block_on(async {
        let executor = HttpExecutor::new();
        let configured = headers(&[("X-A", "2"), ("Host", "example.com"), ("X-A", "3")]);
        let transformer = HeaderTransformer::new(configured);
        let request =
            || transformer.transform(with_header(get(server.url()), "x-a", "1"), &context());
        for _ in 0..2 {
            assert_ok(&send(&executor, request()).await);
            let head = seen.recv().unwrap();
            let lines = head
                .lines()
                .filter(|l| l.starts_with("x-a") || l.starts_with("host"));
            let lines: Vec<_> = lines.collect();
            assert_eq!(lines, ["x-a: 1", "x-a: 2", "x-a: 3", "host: example.com"]);
        }

        transformer.update_metadata(headers(&[("X-B", "1"), ("bad name", "x")]));
        let error = send(&executor, request()).await.error.unwrap().to_string();
        assert!(
            error.contains("invalid request: header 'bad name'"),
            "{error}"
        );
        transformer.update_metadata(vec![("x".into(), "y".into()); 100_000]);
        let error = send(&executor, request()).await.error.unwrap();
        assert!(error.to_string().contains("too many headers"), "{error}");
        transformer.update_metadata(headers(&[]));
        assert_ok(&send(&executor, request()).await);
        // Nothing is left of earlier requests and responses.
        let head = seen.recv().unwrap();
        assert!(!head.contains("x-b") && !head.contains("x-c"), "{head}");
    });
}

#[test]
fn unusable_requests_fail_without_connecting() {
    let server = canned(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
    let url = server.url();
    block_on(async {
        let executor = HttpExecutor::new();
        for (spec, expected) in [
            (get("no url"), "URL"),
            (get("ftp://localhost/"), "expected http://"),
            (get("http://localhost:99999/"), "port"),
            (
                get(url.replace("http://", "http://user:pw@")),
                "Authorization",
            ),
            (with_header(get(&url), "bad name", "x"), "header 'bad name'"),
            (with_header(get(&url), "x", "a\r\nb: c"), "header 'x'"),
        ] {
            let what = format!("{spec:?}");
            let result = send(&executor, spec).await;
            let error = result.error.expect(&what).to_string();
            assert!(error.contains("invalid request"), "{error}");
            assert!(error.contains(expected), "{error}");
            assert_eq!(result.bytes_sent, 0);
        }
    });
    assert_eq!(server.accepted(), 0);
}

#[test]
fn urls_are_encoded_only_where_necessary() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    let server = raw_server(move |_, mut stream| {
        while let Some(head) = read_request(&stream) {
            let line = head.lines().next().unwrap();
            log.lock().unwrap().push(line.to_owned());
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
        }
    });
    let base = format!("http://{}", server.addr);
    block_on(async {
        let executor = HttpExecutor::new();
        for path in ["", "?a", "/a b", "/a%2fb", "/caf\u{e9}?q=\u{fc}"] {
            assert_ok(&send(&executor, get(format!("{base}{path}"))).await);
        }
    });
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "GET / HTTP/1.1",
            "GET /?a HTTP/1.1",
            "GET /a%20b HTTP/1.1",
            "GET /a%2fb HTTP/1.1",
            "GET /caf%C3%A9?q=%C3%BC HTTP/1.1"
        ]
    );
}

// --- Connection reuse ---

#[test]
fn a_connection_closed_while_idle_is_replaced_without_an_error() {
    // Closes after every response, without announcing it.
    let (tx, rx) = channel();
    let server = raw_server(move |_, mut stream| {
        read_request(&stream);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
        drop(stream);
        let _ = tx.send(());
    });
    block_on(async {
        let executor = HttpExecutor::new();
        for _ in 0..50 {
            assert_ok(&send(&executor, get(server.url())).await);
            // A request that crosses the news on the way fails, since the
            // server may have acted on it. So let the client notice first.
            rx.recv().unwrap();
            sleep_ms(1).await;
        }
    });
}

/// The connection is only free once the rest of the request is sent.
#[test]
fn an_early_response_does_not_cost_the_connection() {
    let server = raw_server(|_, stream| {
        let mut reader = BufReader::new(&stream);
        loop {
            let mut line = String::new();
            while line != "\r\n" {
                line.clear();
                if reader.read_line(&mut line).unwrap() == 0 {
                    return;
                }
            }
            let response = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
            (&stream).write_all(response).unwrap();
            std::thread::sleep(Duration::from_millis(30));
            reader.read_exact(&mut vec![0; UPLOAD]).unwrap();
        }
    });
    const UPLOAD: usize = 10 << 20;
    block_on(async {
        let executor = HttpExecutor::new();
        for _ in 0..3 {
            let spec = HttpRequestSpec {
                method: Method::POST,
                body: Some(vec![1; UPLOAD].into()),
                ..get(server.url())
            };
            assert_ok(&send(&executor, spec).await);
            sleep_ms(200).await;
        }
    });
    assert_eq!(server.accepted(), 1);
}

/// Answers with `response` once it has read `some` bytes of a body, and then
/// does not read on. Closes the connection if `closes`.
fn server_that_stops_reading(some: usize, response: &'static [u8], closes: bool) -> RawServer {
    raw_server(move |_, mut stream| {
        let mut reader = BufReader::with_capacity(1000, &stream);
        let mut line = String::new();
        while line != "\r\n" {
            line.clear();
            reader.read_line(&mut line).unwrap();
        }
        reader.read_exact(&mut vec![0; some]).unwrap();
        stream.write_all(response).unwrap();
        stream.flush().unwrap();
        if closes {
            // Closing with unread data also resets the connection, which can
            // overtake the response.
            let _ = stream.shutdown(Shutdown::Write);
            let _ = std::io::copy(&mut stream, &mut std::io::sink());
        } else {
            std::mem::forget(stream);
        }
    })
}

/// More than all the buffers on the way take.
fn endless_upload(url: String) -> HttpRequestSpec {
    HttpRequestSpec {
        method: Method::POST,
        body: Some(vec![1; 20 << 20].into()),
        ..get(url)
    }
}

#[test]
fn a_response_in_the_middle_of_the_body_counts_even_if_the_server_closes() {
    let response = b"HTTP/1.1 413 Too Large\r\ncontent-length: 3\r\n\r\nbig";
    let server = server_that_stops_reading(100_000, response, true);
    block_on(async {
        let executor = HttpExecutor::with_config(timeout(5000));
        for _ in 0..3 {
            let result = send(&executor, endless_upload(server.url())).await;
            assert!(result.error.is_none(), "{:?}", result.error);
            assert_eq!((result.status, result.response_size), (Some(413), 3));
            assert_eq!(result.bytes_received, response.len() as u64);
        }
    });
    assert_eq!(server.accepted(), 3);
}

#[test]
fn a_server_that_closes_in_the_middle_of_the_body_is_an_error() {
    // With unread data, so that the connection is reset.
    let server = raw_server(|_, mut stream| {
        stream.read_exact(&mut [0; 100_000]).unwrap();
    });
    block_on(async {
        let executor = HttpExecutor::with_config(timeout(5000));
        for _ in 0..3 {
            let result = send(&executor, endless_upload(server.url())).await;
            let error = result.error.unwrap();
            assert!(matches!(&error, ExecutionError::Http(_)), "{error:?}");
            assert_eq!(result.status, None);
            assert!((100_000..20 << 20).contains(&result.bytes_sent));
        }
    });
    assert_eq!(server.accepted(), 3);
}

#[test]
fn a_timeout_in_the_middle_of_sending_reports_what_was_sent() {
    let server = server_that_stops_reading(100_000, b"", false);
    block_on(async {
        let executor = HttpExecutor::with_config(timeout(300));
        for _ in 0..2 {
            let result = send(&executor, endless_upload(server.url())).await;
            assert!(matches!(result.error, Some(ExecutionError::Timeout)));
            assert_eq!(result.status, None);
            // Not the whole body, although it is in memory.
            let sent = result.bytes_sent;
            assert!((100_000..20 << 20).contains(&sent), "{sent}");
        }
    });
    assert_eq!(server.accepted(), 2);
}

/// A connection given to a waiting request that is cancelled before it could
/// use it goes to the next one.
#[test]
fn a_connection_survives_the_cancellation_of_its_waiter() {
    let server = hello_server(None);
    let url = server.url("http");
    block_on(async {
        let executor = HttpExecutor::with_config(HttpConfig {
            max_connections: 1,
            ..Default::default()
        });
        let mut first = Box::pin(send(&executor, get(&url)));
        let mut second = Box::pin(send(&executor, get(&url)));
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut second).is_pending());
        // Nobody polls the second one when the first hands it the connection.
        assert_ok(&first.await);
        sleep_ms(50).await;
        drop(second);
        assert_ok(&send(&executor, get(&url)).await);
    });
    assert_eq!(server.accepted(), 1);
}

/// The rest of it will never be sent, so waiting for that would only keep the
/// connection's place under the limit.
#[test]
fn the_connection_of_a_request_that_timed_out_while_it_was_sent_is_closed_at_once() {
    let server = raw_server(|number, mut stream| {
        if number % 2 == 0 {
            stream.read_exact(&mut [0; 100_000]).unwrap();
            std::thread::sleep(Duration::from_secs(5));
            return;
        }
        read_request(&stream);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
    });
    block_on(async {
        let mut waits = Vec::new();
        // The machine may be busy, but not every time.
        for _ in 0..5 {
            let executor = HttpExecutor::with_config(HttpConfig {
                max_connections: 1,
                ..timeout(300)
            });
            let result = send(&executor, endless_upload(server.url())).await;
            assert!(matches!(result.error, Some(ExecutionError::Timeout)));
            let start = Instant::now();
            let _ = send(&executor, get(server.url())).await;
            waits.push(start.elapsed());
        }
        // Connections that end in order may take 250 ms.
        let shortest = waits.iter().min().unwrap();
        assert!(*shortest < Duration::from_millis(125), "{waits:?}");
    });
}

/// As documented in netanvil-protocols(7).
#[test]
fn heads_of_responses_are_limited() {
    // A header of 16 bytes for each `count`, and one that makes the head `size` bytes long.
    let head = |count: usize, size: usize| {
        let start = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n";
        let more = "x-header: abcd\r\n".repeat(count - 2);
        let used = start.len() + more.len() + "x: \r\n\r\n".len();
        let long = "a".repeat(size.saturating_sub(used));
        format!("{start}{more}x: {long}\r\n\r\n")
    };
    for (count, size, is_ok) in [
        (100, 0, true),
        (101, 0, false),
        (3, 400_000, true),
        (3, 417_792, true),
        (3, 500_000, false),
    ] {
        let response = head(count, size);
        let sent = response.clone();
        let server = raw_server(move |_, mut stream| {
            read_request(&stream);
            let _ = stream.write_all(sent.as_bytes());
            let _ = stream.read(&mut [0]);
        });
        let result = block_on(async {
            let executor = HttpExecutor::with_config(timeout(5000));
            send(&executor, get(server.url())).await
        });
        let case = format!(
            "{count} headers, {} bytes: {:?}",
            response.len(),
            result.error
        );
        assert_eq!(result.error.is_none(), is_ok, "{case}");
        if !is_ok {
            assert!(
                matches!(result.error, Some(ExecutionError::Http(_))),
                "{case}"
            );
        }
    }
}

/// The names, the values and 32 bytes for each header count.
#[test]
fn http2_headers_of_responses_are_limited() {
    for (count, length, is_ok) in [(1, 15_000, true), (200, 1, true), (1, 17_000, false)] {
        let server = hyper_server(None, move |_| async move {
            let mut response = Response::new(full(""));
            for n in 0..count {
                let name = http::HeaderName::from_bytes(format!("x-{n}").as_bytes()).unwrap();
                let value = "a".repeat(length).parse().unwrap();
                response.headers_mut().insert(name, value);
            }
            response
        });
        let result = block_on(async {
            let executor = HttpExecutor::with_config(version(HttpVersion::Http2c));
            send(&executor, get(server.url("http"))).await
        });
        let case = format!("{count} of {length}: {:?}", result.error);
        assert_eq!(result.error.is_none(), is_ok, "{case}");
    }
}

#[test]
fn an_unfinished_response_is_an_error_and_its_connection_is_not_reused() {
    let response = b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nhello";
    let server = raw_server(|_, mut stream| {
        read_request(&stream);
        let _ = stream.write_all(response);
    });
    block_on(async {
        let executor = HttpExecutor::new();
        for _ in 0..2 {
            let result = send(&executor, get(server.url())).await;
            let error = result.error.unwrap();
            assert!(matches!(&error, ExecutionError::Http(_)), "{error:?}");
            assert_eq!((result.status, result.response_size), (Some(200), 5));
            assert_eq!(result.bytes_received, response.len() as u64);
        }
    });
    assert_eq!(server.accepted(), 2);
}

#[test]
fn garbage_is_an_error_with_a_reason() {
    let server = canned(b"SSH-2.0-OpenSSH\r\n");
    block_on(async {
        let executor = HttpExecutor::new();
        let result = send(&executor, get(server.url())).await;
        match result.error {
            Some(ExecutionError::Http(e)) => assert!(e.contains("invalid HTTP version"), "{e}"),
            other => panic!("{other:?}"),
        }
    });
}

#[test]
fn a_timeout_in_the_middle_of_a_body_reports_what_arrived() {
    let response = b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nhello";
    let server = raw_server(|_, mut stream| {
        while read_request(&stream).is_some() {
            let _ = stream.write_all(response);
        }
    });
    block_on(async {
        let executor = HttpExecutor::with_config(timeout(300));
        for _ in 0..2 {
            let result = send(&executor, get(server.url())).await;
            assert!(matches!(result.error, Some(ExecutionError::Timeout)));
            assert_eq!((result.status, result.response_size), (Some(200), 5));
            assert_eq!(result.bytes_received, response.len() as u64);
            assert!(result.bytes_sent > 0);
            let timing = &result.timing;
            assert!(timing.tcp_connect > Duration::ZERO);
            assert!(timing.time_to_first_byte > Duration::ZERO);
            assert!(timing.content_transfer > Duration::from_millis(200));
            assert!(timing.total >= Duration::from_millis(300));
        }
        sleep_ms(50).await;
    });
    // The second request cannot use a connection that is still busy.
    assert_eq!(server.accepted(), 2);
}

#[test]
fn connection_limit_queues_requests() {
    let server = hyper_server(None, |_| async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        Response::new(full("hello"))
    });
    let run = |max_connections| {
        block_on(async {
            let executor = HttpExecutor::with_config(HttpConfig {
                max_connections,
                ..Default::default()
            });
            let url = server.url("http");
            let start = Instant::now();
            let results = join_all((0..6).map(|_| send(&executor, get(&url)))).await;
            results.iter().for_each(assert_ok);
            // The wait is part of the service time.
            let longest = results.iter().map(|r| r.timing.total).max().unwrap();
            (
                server.seen.accepted.swap(0, Ordering::SeqCst),
                longest,
                start.elapsed(),
            )
        })
    };
    let (connections, longest, elapsed) = run(2);
    assert_eq!(connections, 2);
    assert!(longest >= Duration::from_millis(300), "{longest:?}");
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    assert_eq!(run(0).0, 6);
}

/// Slots come back however a connection ends.
#[test]
fn connection_limit_survives_failures() {
    let mode = Arc::new(AtomicUsize::new(0));
    let shared = mode.clone();
    let server = raw_server(move |_, mut stream| {
        read_request(&stream);
        match shared.load(Ordering::SeqCst) {
            // Hang up.
            0 => {}
            // Never answer.
            1 => while read_request(&stream).is_some() {},
            // Announce the end.
            2 => {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 0\r\n\r\n",
                );
            }
            // Behave.
            _ => loop {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
                if read_request(&stream).is_none() {
                    break;
                }
            },
        }
    });
    block_on(async {
        let executor = HttpExecutor::with_config(HttpConfig {
            max_connections: 2,
            ..timeout(400)
        });
        let url = server.url();
        for (kind, is_ok) in [(0, false), (1, false), (2, true), (3, true)] {
            mode.store(kind, Ordering::SeqCst);
            for _ in 0..3 {
                let results = join_all((0..4).map(|_| send(&executor, get(&url)))).await;
                if is_ok {
                    results.iter().for_each(assert_ok);
                } else {
                    assert!(results.iter().all(|r| r.error.is_some()));
                }
                // Let connections end while nobody waits for their place.
                sleep_ms(30).await;
            }
        }
        // A request that asks for the connection to close frees it as well.
        for _ in 0..6 {
            assert_ok(&send(&executor, with_header(get(&url), "connection", "close")).await);
        }
        let results = join_all((0..4).map(|_| send(&executor, get(&url)))).await;
        results.iter().for_each(assert_ok);
    });
}

/// The second request gets the connection when it has a fifth of its time left,
/// and all before needed far more.
#[test]
fn waiting_in_vain_for_a_connection_is_not_blamed_on_the_target() {
    let server = slow_server(Arc::new(AtomicUsize::new(800)));
    block_on(async {
        let executor = HttpExecutor::with_config(HttpConfig {
            max_connections: 1,
            ..timeout(1000)
        });
        // It takes a few replies to know that they are slow.
        for _ in 0..3 {
            assert_ok(&send(&executor, get(server.url())).await);
        }
        let results = join_all((0..2).map(|_| send(&executor, get(server.url())))).await;
        assert_ok(&results[0]);
        assert!(matches!(
            results[1].error,
            Some(ExecutionError::Client(ClientError::PoolExhausted {
                limit: 1
            }))
        ));
        assert_eq!(results[1].bytes_sent, 0);
        // It gave up at once and left the connection to others.
        assert!(results[1].timing.total < Duration::from_millis(950));
        assert_ok(&send(&executor, get(server.url())).await);
    });
    assert_eq!(server.accepted(), 1);
}

#[test]
fn a_silent_server_is_only_to_blame_for_the_request_that_had_a_connection() {
    let server = hyper_server(None, |_| async {
        std::future::pending::<()>().await;
        unreachable!()
    });
    block_on(async {
        let executor = HttpExecutor::with_config(HttpConfig {
            max_connections: 1,
            ..timeout(300)
        });
        let url = server.url("http");
        let results = join_all((0..2).map(|_| send(&executor, get(&url)))).await;
        assert!(matches!(results[0].error, Some(ExecutionError::Timeout)));
        // The other may get the connection in its last moment.
        assert!(matches!(
            results[1].error,
            Some(ExecutionError::Client(ClientError::PoolExhausted {
                limit: 1
            }))
        ));
    });
}

/// Takes so many milliseconds for each answer.
fn slow_server(delay: Arc<AtomicUsize>) -> RawServer {
    raw_server(move |_, mut stream| {
        while read_request(&stream).is_some() {
            let delay = delay.load(Ordering::SeqCst) as u64;
            std::thread::sleep(Duration::from_millis(delay));
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
        }
    })
}

/// Everybody has waited, and the answers so far were fast. Still, it has to be
/// noticed that the server needs more time now, and to be its fault if that is
/// more than the timeout.
#[test]
fn a_server_that_becomes_slow_is_noticed_under_overload() {
    let delay = Arc::new(AtomicUsize::new(20));
    let server = slow_server(delay.clone());
    block_on(async {
        let executor = HttpExecutor::with_config(HttpConfig {
            max_connections: 4,
            ..timeout(400)
        });
        // 250 per second, for 8 seconds.
        let requests = (0..2000).map(|i| {
            let (executor, server) = (&executor, &server);
            async move {
                sleep_ms(i * 4).await;
                send(executor, get(server.url())).await
            }
        });
        // Up to 200 per second are possible, then 20, and then none.
        let changes = async {
            for (after, next) in [(2000, 200), (3000, 1000)] {
                sleep_ms(after).await;
                delay.store(next, Ordering::SeqCst);
            }
        };
        let (results, ()) = futures_util::future::join(join_all(requests), changes).await;
        // It may take some time to notice.
        let answered = |from: usize, to: usize| {
            let some = &results[250 * from..250 * to];
            some.iter().filter(|r| r.error.is_none()).count()
        };
        let ok = [answered(0, 2), answered(4, 5), answered(6, 8)];
        assert!(ok[0] >= 200 && ok[1] >= 10 && ok[2] == 0, "{ok:?}");
        let last = results[1500..].iter();
        let is_blamed = |r: &&ExecutionResult| r.error.as_ref().unwrap().is_timeout();
        let blamed = last.filter(is_blamed).count();
        // If all of them had the full time, 4 connections could carry 20.
        assert!(blamed >= 10, "{blamed}");
    });
}

/// More requests arrive than one connection can carry, so all of them have to
/// wait. One that gets it too late for a reply must not use it up.
#[test]
fn a_connection_limit_that_is_too_low_leaves_the_connection_busy_with_answers() {
    const REPLY_MS: u64 = 40;
    const REQUESTS: u64 = 200;
    let server = slow_server(Arc::new(AtomicUsize::new(REPLY_MS as usize)));
    block_on(async {
        let executor = HttpExecutor::with_config(HttpConfig {
            max_connections: 1,
            ..timeout(500)
        });
        let start = Instant::now();
        let requests = (0..REQUESTS).map(|i| {
            let (executor, server) = (&executor, &server);
            async move {
                sleep_ms(i * REPLY_MS / 2).await;
                send(executor, get(server.url())).await
            }
        });
        let results = join_all(requests).await;
        let possible = start.elapsed().as_millis() as u64 / REPLY_MS;
        let answered = results.iter().filter(|r| r.error.is_none()).count() as u64;
        println!(
            "{answered} of {possible}, {} connections",
            server.accepted()
        );
        assert!(
            answered > possible * 3 / 4,
            "{answered} of {possible} possible replies"
        );
        // None of the others is blamed on the server, except for those that try
        // whether it became slower.
        let late = results.iter().filter(|r| {
            let error = r.error.as_ref();
            error.is_some_and(|e| !matches!(e, ExecutionError::Client(_)))
        });
        assert!(late.count() < 10);
        assert!(server.accepted() < 10, "{}", server.accepted());
    });
}

#[test]
fn abandoned_connections_stay_open_until_the_end() {
    for http_version in [HttpVersion::Http1, HttpVersion::Http2c] {
        let server = hello_server(None);
        block_on(async {
            let executor = HttpExecutor::with_config(HttpConfig {
                connection_policy: ConnectionPolicy::NoReuse,
                ..version(http_version)
            });
            for _ in 0..10 {
                assert_ok(&send(&executor, get(server.url("http"))).await);
            }
            sleep_ms(100).await;
            assert_eq!((server.accepted(), server.open()), (10, 10));
            drop(executor);
            sleep_ms(200).await;
            assert_eq!(server.open(), 0);
        });
    }
}

// --- HTTP/2 ---

#[test]
fn http2_requests_share_one_connection_from_the_start() {
    let certs = Certs::new();
    for (scheme, http_version) in [
        ("http", HttpVersion::Http2c),
        ("https", HttpVersion::Http2),
        ("https", HttpVersion::Auto),
    ] {
        let tls = (scheme == "https").then(|| certs.server(&["h2", "http/1.1"]));
        let server = hyper_server(tls, |request| async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Response::new(full(format!("{:?}", request.version())))
        });
        block_on(async {
            let executor = HttpExecutor::with_config(capture_all(HttpConfig {
                tls: certs.client(),
                ..version(http_version)
            }));
            let url = server.url(scheme);
            let mut opened = 0;
            for _ in 0..3 {
                let results = join_all((0..20).map(|_| send(&executor, get(&url)))).await;
                for result in &results {
                    assert_ok(result);
                    assert_eq!(result.response_body.as_deref(), Some(&b"HTTP/2.0"[..]));
                    assert!(result.timing.time_to_first_byte >= Duration::from_millis(50));
                }
                // Until the first answer, "auto" does not know that it can share.
                if opened == 0 {
                    opened = server.accepted();
                }
            }
            if http_version != HttpVersion::Auto {
                assert_eq!(opened, 1);
            }
            assert_eq!(server.accepted(), opened);
        });
    }
}

#[test]
fn http2_reports_the_failure_to_connect_to_everyone_who_waits() {
    let addr = unused_addr();
    block_on(async {
        let executor = HttpExecutor::with_config(version(HttpVersion::Http2c));
        let url = format!("http://{addr}/");
        let results = join_all((0..5).map(|_| send(&executor, get(&url)))).await;
        for result in results {
            let error = result.error.unwrap();
            assert!(matches!(&error, ExecutionError::Connect(e) if e.contains("refused")));
        }
    });
}

/// The request that opens the connection goes away; the others must not wait
/// for it forever.
#[test]
fn http2_another_request_takes_over_when_the_first_is_cancelled() {
    let server = hello_server(None);
    block_on(async {
        let executor = Rc::new(HttpExecutor::with_config(version(HttpVersion::Http2c)));
        let url = server.url("http");
        let first = Box::pin(send(&executor, get(&url)));
        // One poll is enough to make it the one that connects.
        let first = match futures_util::future::select(first, std::future::ready(())).await {
            futures_util::future::Either::Right(((), first)) => first,
            futures_util::future::Either::Left(_) => panic!("cannot be done yet"),
        };
        let second = send(&executor, get(&url));
        let third = send(&executor, get(&url));
        let cancel = async move { drop(first) };
        let (second, third, ()) = futures_util::join!(second, third, cancel);
        assert_ok(&second);
        assert_ok(&third);
    });
}

/// The worker is held up until all time is over. Then the connection is there, but nobody
/// would wait for the replies. With HTTP/2, the second request waits for the connection
/// that the first opens.
#[test]
fn a_connection_that_opens_too_late_is_left_to_the_next_request() {
    for http_version in [HttpVersion::Http1, HttpVersion::Http2c] {
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let server = hyper_server(None, move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            async { Response::new(full("hello")) }
        });
        block_on(async {
            let executor = HttpExecutor::with_config(HttpConfig {
                http_version,
                ..timeout(300)
            });
            let url = server.url("http");
            // It runs first whenever anything happens, and lets the kernel connect.
            let hold_up = async {
                netanvil_net::take_turn().await;
                std::thread::sleep(Duration::from_millis(400));
            };
            let ((), first, second) = futures_util::join!(
                hold_up,
                send(&executor, get(&url)),
                send(&executor, get(&url)),
            );
            for result in [first, second] {
                let error = result.error;
                assert!(matches!(error, Some(ExecutionError::Timeout)), "{error:?}");
                assert_eq!(result.bytes_sent, 0, "{http_version:?}");
            }
            sleep_ms(100).await;
            assert_eq!(requests.load(Ordering::SeqCst), 0, "{http_version:?}");
            let opened = server.accepted();
            assert!(opened > 0, "{http_version:?}");
            assert_ok(&send(&executor, get(&url)).await);
            assert_eq!(server.accepted(), opened, "{http_version:?}");
        });
    }
}

#[test]
fn http2_connection_that_ends_is_replaced() {
    let server = hello_server(None);
    block_on(async {
        let executor = HttpExecutor::with_config(version(HttpVersion::Http2c));
        let url = server.url("http");
        assert_ok(&send(&executor, get(&url)).await);
        // Ours is closed after this one, and not used by those that follow.
        let last = with_header(get(&url), "Connection", "close");
        assert_ok(&send(&executor, last).await);
        sleep_ms(100).await;
        assert_eq!((server.accepted(), server.open()), (1, 0));
        assert_ok(&send(&executor, get(&url)).await);
        assert_eq!(server.accepted(), 2);
    });
}

// --- Connecting ---

/// An address where nothing listens.
fn unused_addr() -> std::net::SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

#[test]
fn timing_covers_every_phase_of_a_new_connection_and_none_of_a_reused_one() {
    let certs = Certs::new();
    let server = hyper_server(Some(certs.server(&["http/1.1"])), |_| async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        Response::new(full("hello"))
    });
    block_on(async {
        let executor = HttpExecutor::with_config(HttpConfig {
            tls: certs.client(),
            ..Default::default()
        });
        let first = send(&executor, get(server.url("https"))).await;
        assert_ok(&first);
        let t = &first.timing;
        for phase in [t.dns_lookup, t.tcp_connect, t.tls_handshake] {
            assert!(phase > Duration::ZERO, "{t:?}");
        }
        assert!(t.time_to_first_byte >= Duration::from_millis(30), "{t:?}");
        let sum = t.dns_lookup
            + t.tcp_connect
            + t.tls_handshake
            + t.time_to_first_byte
            + t.content_transfer;
        assert!(sum <= t.total, "{t:?}");
        // The rest is overhead of this process.
        assert!(t.total - sum < Duration::from_millis(500), "{t:?}");

        let second = send(&executor, get(server.url("https"))).await;
        assert_ok(&second);
        let t = &second.timing;
        assert_eq!(
            t.dns_lookup + t.tcp_connect + t.tls_handshake,
            Duration::ZERO
        );
    });
}

/// compio's driver can miss that one of its threads has finished, and then sleeps
/// although a request could go on. So nothing a request does may need them. Here
/// there are none, and compio panics when it wants one.
#[test]
fn nothing_needs_the_threads_of_compio() {
    let certs = Certs::new();
    let plain = hello_server(None);
    let tls = hello_server(Some(certs.server(&["http/1.1"])));
    let mut options = compio::driver::ProactorBuilder::new();
    options.thread_pool_limit(0);
    let runtime = compio::runtime::RuntimeBuilder::new()
        .with_proactor(options)
        .build()
        .unwrap();
    runtime.block_on(async {
        for policy in [ConnectionPolicy::KeepAlive, ConnectionPolicy::AlwaysNew] {
            let executor = HttpExecutor::with_config(HttpConfig {
                connection_policy: policy,
                tls: certs.client(),
                ..Default::default()
            });
            for (scheme, server) in [("http", &plain), ("https", &tls)] {
                let url = format!("{scheme}://localhost:{}/", server.addr.port());
                for _ in 0..3 {
                    assert_ok(&send(&executor, get(&url)).await);
                }
            }
        }
    });
}

#[test]
fn failures_to_connect_say_what_failed() {
    let certs = Certs::new();
    let wrong_name = Certs::for_names(&["example.com"]);
    let tls = |certs: &Certs| hello_server(Some(certs.server(&["http/1.1"]))).url("https");
    let plain = canned(b"HTTP/1.1 400 Bad Request\r\n\r\n");
    let hangs_up = raw_server(|_, stream| drop(stream));
    let (connect, handshake) = ("Connect", "Tls");
    let cases = [
        (
            format!("http://{}/", unused_addr()),
            &certs,
            connect,
            "refused",
        ),
        (
            "http://does-not-exist.invalid/".into(),
            &certs,
            connect,
            "cannot resolve host 'does-not-exist.invalid'",
        ),
        // Issued by a CA that the client does not know.
        (tls(&certs), &wrong_name, handshake, "UnknownIssuer"),
        (
            tls(&wrong_name),
            &wrong_name,
            handshake,
            "not valid for name",
        ),
        (format!("https://{}/", plain.addr), &certs, handshake, ""),
        (
            format!("https://{}/", hangs_up.addr),
            &certs,
            handshake,
            "during the handshake",
        ),
    ];
    for (url, trusted, kind, expected) in cases {
        block_on(async {
            let executor = HttpExecutor::with_config(HttpConfig {
                tls: trusted.client(),
                ..timeout(10_000)
            });
            let result = send(&executor, get(&url)).await;
            let error = format!("{:?}", result.error.unwrap());
            assert!(error.starts_with(kind), "{url}: {error}");
            assert!(error.contains(expected), "{url}: {error}");
            assert_eq!(result.bytes_sent, 0);
        });
    }
}

#[test]
fn connect_timeout_applies_to_tcp() {
    // With the queue of the listener full, the kernel ignores new connections.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // SAFETY: plain system call on a descriptor that is open.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
    let addr = listener.local_addr().unwrap();
    let fill = |_| std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(100));
    let _queued: Vec<_> = (0..4).map(fill).collect();
    check_connect_timeout(&format!("http://{addr}/"), "TCP connect not finished");
}

#[test]
fn connect_timeout_applies_to_the_tls_handshake() {
    let server = raw_server(|_, mut stream| {
        let _ = std::io::copy(&mut stream, &mut std::io::sink());
    });
    let url = format!("https://{}/", server.addr);
    check_connect_timeout(&url, "TLS handshake not finished");
}

/// The request has waited, so it must not look like one that was refused.
fn check_connect_timeout(url: &str, expected: &str) {
    block_on(async {
        let config = HttpConfig {
            connect_timeout: Duration::from_millis(300),
            tls: Certs::new().client(),
            ..timeout(10_000)
        };
        let result = send(&HttpExecutor::with_config(config), get(url)).await;
        let error = result.error.unwrap();
        assert!(error.is_timeout(), "{error:?}");
        assert!(error.to_string().contains(expected), "{error}");
        let total = result.timing.total;
        assert!(
            (Duration::from_millis(300)..Duration::from_secs(5)).contains(&total),
            "{total:?}"
        );
        // Not lost, although the phase never ended.
        let timing = &result.timing;
        assert!(timing.tcp_connect + timing.tls_handshake > Duration::from_millis(250));
    });
}

/// A slow response is not a slow connection.
#[test]
fn connect_timeout_does_not_apply_to_the_response() {
    let server = hyper_server(None, |_| async {
        tokio::time::sleep(Duration::from_millis(600)).await;
        Response::new(full("hello"))
    });
    block_on(async {
        let executor = HttpExecutor::with_config(HttpConfig {
            connect_timeout: Duration::from_millis(200),
            ..Default::default()
        });
        assert_ok(&send(&executor, get(server.url("http"))).await);
    });
}

#[test]
fn dns_mode_restricts_the_addresses() {
    let server = hello_server(None);
    let v4 = server.addr;
    let run = |dns_mode| {
        block_on(async {
            let executor = HttpExecutor::with_config(HttpConfig {
                dns_mode: Some(dns_mode),
                ..Default::default()
            });
            send(&executor, get(format!("http://{v4}/"))).await
        })
    };
    assert_ok(&run(DnsMode::V4));
    assert_ok(&run(DnsMode::PreferV6));
    match run(DnsMode::V6).error {
        Some(ExecutionError::Connect(e)) => assert!(e.contains("no IPv6 address"), "{e}"),
        other => panic!("{other:?}"),
    }
}

// --- Health sampling ---

#[test]
fn sampling_observes_every_socket_without_disturbing_it() {
    let certs = Certs::new();
    for bandwidth_bps in [None, Some(100_000_000)] {
        let server = hello_server(Some(certs.server(&["http/1.1"])));
        block_on(async {
            let counters = HealthCounters {
                affinity: Rc::new(CpuAffinityCounters::new()),
                tcp_health: Rc::new(TcpHealthCounters::new()),
            };
            let factory = HttpExecutorFactory::new(HttpConfig {
                bandwidth_bps,
                tls: certs.client(),
                ..Default::default()
            });
            let executor = factory.executor(Some(ObserveConfig {
                sample_rate: 1.0,
                counters: counters.clone(),
            }));
            for _ in 0..50 {
                assert_ok(&send(&executor, get(server.url("https"))).await);
            }
            let (hits, misses, _) = counters.affinity.drain();
            assert!(hits + misses >= 50, "{hits} + {misses}");
            let health = counters.tcp_health.drain();
            assert!(health.rtt_count >= 50, "{health:?}");
        });
    }
}

/// Whichever CPU the worker runs on, it is the one to compare with.
#[test]
fn sampling_compares_with_the_cpu_of_the_worker() {
    // The highest CPU we may use. Only a machine with one has to be CPU 0.
    let usable = affinity(Thread::Current).unwrap();
    let cpu = usable.iter().last().unwrap();
    let pin = move || pin_current_thread(cpu).unwrap();
    // Data on loopback arrives on the CPU it was sent from.
    let server = raw_server(move |_, mut stream| {
        pin();
        while read_request(&stream).is_some() {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
        }
    });
    let url = server.url();
    let client = std::thread::spawn(move || {
        pin();
        block_on(async {
            let counters = HealthCounters {
                affinity: Rc::new(CpuAffinityCounters::new()),
                tcp_health: Rc::new(TcpHealthCounters::new()),
            };
            let observe = ObserveConfig {
                sample_rate: 1.0,
                counters: counters.clone(),
            };
            let executor = HttpExecutorFactory::new(HttpConfig::default()).executor(Some(observe));
            for _ in 0..50 {
                assert_ok(&send(&executor, get(&url)).await);
            }
            counters.affinity.drain()
        })
    });
    let (hits, misses, _) = client.join().unwrap();
    assert!(hits > misses, "CPU {cpu}: {hits} hits, {misses} misses");
}

#[test]
fn half_closed_server_still_delivers_the_response() {
    let (tx, rx) = channel();
    let server = raw_server(move |_, mut stream| {
        read_request(&stream);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello");
        let _ = stream.shutdown(Shutdown::Write);
        let _ = tx.send(());
        assert!(read_request(&stream).is_none());
    });
    block_on(async {
        let executor = HttpExecutor::new();
        for _ in 0..5 {
            assert_ok(&send(&executor, get(server.url())).await);
            rx.recv().unwrap();
            sleep_ms(1).await;
        }
    });
}

#[test]
fn connections_to_removed_targets_are_closed() {
    let (removed, kept) = (hello_server(None), hello_server(None));
    block_on(async {
        let executor = HttpExecutor::with_config(HttpConfig::default());
        for server in [&removed, &kept] {
            assert_ok(&send(&executor, get(server.url("http"))).await);
        }
        assert_eq!((removed.open(), kept.open()), (1, 1));
        // The same server under another path is still the same origin.
        let targets = vec![format!("{}other", kept.url("http"))];
        executor.update_targets(&Targets::resolve(targets, Protocol::Http).unwrap());
        while removed.open() > 0 {
            compio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(kept.open(), 1);
        // A target that comes back works as before.
        for _ in 0..2 {
            for server in [&removed, &kept] {
                assert_ok(&send(&executor, get(server.url("http"))).await);
            }
        }
        assert_eq!((removed.accepted(), kept.accepted()), (2, 1));
    });
}
