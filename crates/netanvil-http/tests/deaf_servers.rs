//! Servers that stop reading must not keep the client's sockets, nor their
//! places under the connection limit.
//!
//! In a binary of its own because it counts the open files of the process.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use futures_util::future::{FutureExt, LocalBoxFuture};
use http::Method;
use netanvil_http::{HttpConfig, HttpExecutor};
use netanvil_types::{ExecutionError, HttpRequestSpec, HttpVersion};

static TURN: Mutex<()> = Mutex::new(());

const REQUESTS: usize = 10;

fn open_files() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

/// More than any socket buffers take.
fn upload(url: &str) -> HttpRequestSpec {
    HttpRequestSpec {
        method: Method::POST,
        body: Some(vec![7; 20 << 20].into()),
        ..get(url)
    }
}

/// Gives every connection to `handle`, decrypted if `certs` are given, and
/// then keeps it open without reading.
fn deaf_server(
    certs: Option<&Certs>,
    handle: impl Fn(&mut dyn ReadWrite) + Send + Sync + 'static,
) -> RawServer {
    let tls = certs.map(|certs| Arc::new(certs.server(&["h2", "http/1.1"])));
    raw_server(move |_, mut tcp: TcpStream| {
        match &tls {
            None => handle(&mut tcp),
            Some(tls) => {
                let mut session = rustls::ServerConnection::new(tls.clone()).unwrap();
                session.complete_io(&mut tcp).unwrap();
                handle(&mut rustls::Stream::new(&mut session, &mut tcp));
            }
        }
        // As long as any test may count files.
        std::mem::forget(tcp);
    })
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

/// Read only the head of a request.
fn read_head(stream: &mut dyn ReadWrite) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
}

/// Run `requests` with room for two connections, for plain HTTP and TLS, and
/// check that only the sockets of the server stay open.
fn check(
    http_version: HttpVersion,
    timeout: u64,
    handle: impl Fn(&mut dyn ReadWrite) + Clone + Send + Sync + 'static,
    requests: impl for<'a> Fn(&'a HttpExecutor, &'a str) -> LocalBoxFuture<'a, ()>,
) {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let certs = Certs::new();
    for certs in [None, Some(&certs)] {
        let server = deaf_server(certs, handle.clone());
        let url = match certs {
            None => server.url(),
            Some(_) => server.url().replace("http:", "https:"),
        };
        block_on(async {
            let executor = HttpExecutor::with_config(HttpConfig {
                request_timeout: Duration::from_millis(timeout),
                max_connections: 2,
                http_version,
                tls: certs.map(Certs::client).unwrap_or_default(),
                ..Default::default()
            });
            let before = open_files();
            requests(&executor, &url).await;
            sleep_ms(400).await;
            let expected = before + server.accepted();
            let open = open_files();
            assert!(
                open <= expected,
                "{url}: {} connections; {open} files are open, expected {expected}",
                server.accepted()
            );
        });
    }
}

#[test]
fn requests_that_time_out_while_sending() {
    check(
        HttpVersion::Http1,
        150,
        |_| {},
        |executor, url| {
            async move {
                for _ in 0..REQUESTS {
                    let result = send(executor, upload(url)).await;
                    assert!(
                        matches!(result.error, Some(ExecutionError::Timeout)),
                        "{:?}",
                        result.error
                    );
                }
            }
            .boxed_local()
        },
    );
}

/// The server allows the client to send everything, but does not read it. Even
/// the goodbye of the client cannot be sent then.
#[test]
fn http2_requests_that_time_out_while_sending() {
    check(
        HttpVersion::Http2,
        400,
        |stream| {
            // SETTINGS with an initial window of 2^31 - 1 bytes per stream,
            // and WINDOW_UPDATE for the connection up to the same size.
            let settings = [0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 4, 127, 255, 255, 255];
            let update = [0, 0, 4, 8, 0, 0, 0, 0, 0, 127, 255, 0, 0];
            stream.write_all(&settings).unwrap();
            stream.write_all(&update).unwrap();
            stream.flush().unwrap();
        },
        |executor, url| {
            async move {
                // Every third one gives up on a connection.
                for _ in 0..REQUESTS {
                    let result = send(executor, upload(url)).await;
                    assert!(
                        matches!(result.error, Some(ExecutionError::Timeout)),
                        "{:?}",
                        result.error
                    );
                }
                // The last connection is still in use.
                sleep_ms(400).await;
                let quit = with_header(upload(url), "connection", "close");
                for _ in 0..3 {
                    send(executor, quit.clone()).await;
                }
            }
            .boxed_local()
        },
    );
}

#[test]
fn early_responses() {
    for close in ["", "connection: close\r\n"] {
        let response = format!("HTTP/1.1 413 Too Large\r\n{close}content-length: 3\r\n\r\nbig");
        check(
            HttpVersion::Http1,
            3000,
            move |stream| {
                read_head(stream);
                stream.write_all(response.as_bytes()).unwrap();
                stream.flush().unwrap();
            },
            |executor, url| {
                async move {
                    let start = Instant::now();
                    for _ in 0..REQUESTS {
                        let result = send(executor, upload(url)).await;
                        assert!(result.error.is_none(), "{:?}", result.error);
                        assert_eq!(result.status, Some(413));
                    }
                    // Those over the limit wait only for a moment.
                    assert!(start.elapsed() < Duration::from_secs(3));
                }
                .boxed_local()
            },
        );
    }
}
