//! Closed connections must not stay behind, neither while the client runs nor
//! after its runtime is gone.
//!
//! The tests count the file descriptors of this process, so they take turns.
//! The servers run here too: once the client has closed a socket, the server
//! closes its end, and once the client leaks one, both ends stay.

mod common;

use std::io::Write;
use std::net::Shutdown;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use common::*;
use http::{HeaderValue, Response};
use netanvil_http::{HttpConfig, HttpExecutor};
use netanvil_types::{HttpVersion, TlsClientConfig};

static TURN: Mutex<()> = Mutex::new(());

fn turn() -> MutexGuard<'static, ()> {
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}

fn open_files() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

/// Wait until at most `expected` files are open; returns how many are.
fn settle(expected: usize) -> usize {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let open = open_files();
        if open <= expected || Instant::now() > deadline {
            return open;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

const REQUESTS: usize = 40;

/// Send requests one after the other, each on a connection of its own, and
/// check the number of open files during and after that.
fn check(config: HttpConfig, url: &str, close: bool) {
    // Threads and other things created on first use.
    let request = |executor: HttpExecutor| async move {
        let spec = match close {
            true => with_header(get(url), "Connection", "close"),
            false => get(url),
        };
        assert_ok(&send(&executor, spec).await);
        executor
    };
    block_on(async { drop(request(HttpExecutor::with_config(config.clone())).await) });
    std::thread::sleep(Duration::from_millis(200));
    let before = open_files();

    block_on(async {
        let mut executor = HttpExecutor::with_config(config.clone());
        executor = request(executor).await;
        sleep_ms(100).await;
        let first = open_files();
        for _ in 0..REQUESTS {
            executor = request(executor).await;
        }
        sleep_ms(300).await;
        let during = open_files();
        assert!(
            during <= first + 4,
            "{during} files are open after {REQUESTS} connections, {first} after the first"
        );
    });

    // Neither sockets nor the rings and event files of the runtimes.
    for _ in 0..3 {
        block_on(async { drop(request(HttpExecutor::with_config(config.clone())).await) });
    }
    let after = settle(before);
    assert!(after <= before, "{before} files before, {after} after");
}

fn tls(certs: &Certs) -> HttpConfig {
    HttpConfig {
        tls: certs.client(),
        ..Default::default()
    }
}

/// `Connection: close` in every response.
async fn closing(_: http::Request<hyper::body::Incoming>) -> Response<Body> {
    let mut response = Response::new(full("hello"));
    let close = HeaderValue::from_static("close");
    response.headers_mut().insert("connection", close);
    response
}

#[test]
fn server_closes_plain_connections() {
    let _turn = turn();
    let server = hyper_server(None, closing);
    check(HttpConfig::default(), &server.url("http"), false);
    assert!(server.accepted() > REQUESTS);
}

#[test]
fn server_closes_tls_connections() {
    let _turn = turn();
    let certs = Certs::new();
    let server = hyper_server(Some(certs.server(&["http/1.1"])), closing);
    check(tls(&certs), &server.url("https"), false);
    assert!(server.accepted() > REQUESTS);
}

#[test]
fn server_closes_throttled_connections() {
    let _turn = turn();
    let certs = Certs::new();
    let server = hyper_server(Some(certs.server(&["http/1.1"])), closing);
    let config = HttpConfig {
        bandwidth_bps: Some(50_000_000),
        ..tls(&certs)
    };
    check(config, &server.url("https"), false);
}

#[test]
fn client_closes_connections() {
    let _turn = turn();
    let certs = Certs::new();
    let plain = hello_server(None);
    check(HttpConfig::default(), &plain.url("http"), true);
    let encrypted = hello_server(Some(certs.server(&["http/1.1"])));
    check(tls(&certs), &encrypted.url("https"), true);
}

#[test]
fn client_closes_http2_connections() {
    let _turn = turn();
    let certs = Certs::new();
    let server = hello_server(Some(certs.server(&["h2"])));
    let config = HttpConfig {
        http_version: HttpVersion::Http2,
        ..tls(&certs)
    };
    check(config, &server.url("https"), true);
    assert!(server.accepted() > REQUESTS);
}

/// The response ends with the connection, without a word about it before.
#[test]
fn server_that_just_hangs_up() {
    let _turn = turn();
    let server = raw_server(|_, mut stream| {
        read_request(&stream);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nhello");
    });
    check(HttpConfig::default(), &server.url(), false);
}

/// The client must not wait for the server to finish closing.
#[test]
fn server_that_never_closes_its_side() {
    let _turn = turn();
    let server = raw_server(|_, mut stream| {
        read_request(&stream);
        let response = b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nhello";
        let _ = stream.write_all(response);
        // Notices a closed client socket only by reading the end.
        assert!(read_request(&stream).is_none());
        let _ = stream.shutdown(Shutdown::Both);
    });
    check(HttpConfig::default(), &server.url(), false);
}

/// The test ends while a request is in progress and a connection idle. The
/// request is cancelled first, as the engine does.
#[test]
fn abandoned_requests_and_idle_connections() {
    let _turn = turn();
    let certs = Certs::new();
    let quick = hello_server(Some(certs.server(&["h2", "http/1.1"])));
    let stuck = hyper_server(None, |_| async {
        std::future::pending::<()>().await;
        unreachable!()
    });
    let run = |version| {
        block_on(async {
            let executor = std::rc::Rc::new(HttpExecutor::with_config(HttpConfig {
                http_version: version,
                tls: TlsClientConfig {
                    verify_server: false,
                    ..Default::default()
                },
                ..Default::default()
            }));
            assert_ok(&send(&executor, get(quick.url("https"))).await);
            let url = stuck.url("http");
            let waiting = executor.clone();
            let task = compio::runtime::spawn(async move { send(&waiting, get(url)).await });
            sleep_ms(50).await;
            drop(task);
            sleep_ms(10).await;
        });
    };
    run(HttpVersion::Http1);
    std::thread::sleep(Duration::from_millis(200));
    let before = open_files();
    for version in [HttpVersion::Http1, HttpVersion::Http2, HttpVersion::Auto] {
        run(version);
        let after = settle(before);
        assert!(after <= before, "{before} files before, {after} after");
    }
}
