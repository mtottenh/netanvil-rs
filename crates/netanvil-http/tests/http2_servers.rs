//! The HTTP client against HTTP/2 servers with few streams, short lives or
//! nothing to say.

mod common;

use std::future::Future;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use futures_util::future::join_all;
use h2::server::{Builder, SendResponse};
use h2::Reason;
use http::{Method, Request, Response};
use hyper::body::Bytes;
use netanvil_http::{HttpConfig, HttpExecutor};
use netanvil_types::{
    check_headers, ExecutionError, ExecutionResult, HttpRequestSpec, HttpVersion, Protocol,
    MAX_HEADERS,
};

type Reply = SendResponse<Bytes>;

/// A server that leaves every request to `answer`, which also gets the number
/// of the connection. A connection ends in order after `requests` of them.
struct Server {
    addr: SocketAddr,
    accepted: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<Request<()>>>>,
}

impl Server {
    fn new<F>(
        streams: u32,
        requests: usize,
        answer: impl Fn(usize, Reply) -> F + Copy + Send + 'static,
    ) -> Self
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = Self {
            addr: listener.local_addr().unwrap(),
            accepted: Arc::default(),
            seen: Arc::default(),
        };
        let (accepted, seen) = (server.accepted.clone(), server.seen.clone());
        let serve = async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                // Like real servers. Otherwise answers can wait 40 ms for an ACK.
                tcp.set_nodelay(true).unwrap();
                let number = accepted.fetch_add(1, Ordering::SeqCst);
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut builder = Builder::new();
                    builder.max_concurrent_streams(streams);
                    let mut connection = builder.handshake::<_, Bytes>(tcp).await.unwrap();
                    let mut count = 0;
                    while let Some(Ok((request, reply))) = connection.accept().await {
                        count += 1;
                        if count == requests {
                            connection.graceful_shutdown();
                        }
                        seen.lock().unwrap().push(request.map(drop));
                        tokio::spawn(answer(number, reply));
                    }
                });
            }
        };
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(serve);
        });
        server
    }

    fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

async fn ok(mut reply: Reply) {
    let _ = reply.send_response(Response::new(()), true);
}

fn executor(timeout: u64) -> HttpExecutor {
    HttpExecutor::with_config(HttpConfig {
        http_version: HttpVersion::Http2c,
        request_timeout: Duration::from_millis(timeout),
        ..Default::default()
    })
}

async fn burst(executor: &HttpExecutor, spec: &HttpRequestSpec, n: usize) -> Vec<ExecutionResult> {
    join_all((0..n).map(|_| send(executor, spec.clone()))).await
}

/// Most requests wait for a stream while the connection ends.
#[test]
fn requests_wait_for_streams_across_connections() {
    let answer = |_, reply| async {
        tokio::time::sleep(Duration::from_millis(2)).await;
        ok(reply).await
    };
    for (method, body) in [
        (Method::GET, None),
        (Method::POST, Some(vec![1; 5000].into())),
    ] {
        let server = Server::new(10, 50, answer);
        block_on(async {
            let executor = executor(20_000);
            let spec = HttpRequestSpec {
                method,
                body,
                ..get(server.url())
            };
            for _ in 0..2 {
                burst(&executor, &spec, 400)
                    .await
                    .iter()
                    .for_each(assert_ok);
            }
        });
        // None was processed twice.
        assert_eq!(server.seen.lock().unwrap().len(), 800);
        assert!(server.accepted() >= 16, "{}", server.accepted());
    }
}

/// A request that gives up leaves its stream to the next at once, and does not
/// cost the connection. So unlike the limit of connections, this one needs no
/// rule about requests that waited for long.
#[test]
fn a_stream_limit_that_is_too_low_leaves_the_streams_busy_with_answers() {
    const REPLY_MS: u64 = 40;
    let server = Server::new(1, usize::MAX, |_, reply| async {
        tokio::time::sleep(Duration::from_millis(REPLY_MS)).await;
        ok(reply).await
    });
    block_on(async {
        let executor = executor(500);
        let start = Instant::now();
        let requests = (0..200).map(|i| {
            let (executor, server) = (&executor, &server);
            async move {
                sleep_ms(i * REPLY_MS / 2).await;
                send(executor, get(server.url())).await
            }
        });
        let results = join_all(requests).await;
        let possible = start.elapsed().as_millis() as u64 / REPLY_MS;
        let answered = results.iter().filter(|r| r.error.is_none()).count() as u64;
        assert!(answered > possible / 2, "{answered} of {possible}");
    });
}

/// Sending again adds to the load of a server that has too much of it.
#[test]
fn a_server_that_always_refuses_gets_few_more_requests() {
    let server = Server::new(10, usize::MAX, |_, mut reply| async move {
        reply.send_reset(Reason::REFUSED_STREAM);
    });
    let start = std::time::Instant::now();
    block_on(async {
        for result in burst(&executor(20_000), &get(server.url()), 50).await {
            match result.error {
                Some(ExecutionError::Http(e)) => {
                    assert!(e.contains("declined the request repeatedly"), "{e}");
                    assert!(e.contains("refused"), "{e}");
                }
                other => panic!("{other:?}"),
            }
        }
    });
    assert_eq!(server.accepted(), 1);
    assert_eq!(server.seen.lock().unwrap().len(), 3 * 50);
    assert!(start.elapsed() >= Duration::from_millis(110));
}

/// Unknown until the server has said it, but then it was never exceeded.
#[test]
fn a_new_connection_does_not_exceed_the_stream_limit() {
    let server = Server::new(3, usize::MAX, |_, reply| async {
        tokio::time::sleep(Duration::from_millis(2)).await;
        ok(reply).await
    });
    block_on(async {
        let start = std::time::Instant::now();
        let results = burst(&executor(20_000), &get(server.url()), 90).await;
        results.iter().for_each(assert_ok);
        // One at a time would take longer than three.
        assert!(start.elapsed() < Duration::from_secs(5));
    });
    assert_eq!(server.seen.lock().unwrap().len(), 90);
}

/// Only the end of a healthy connection proves that a request was not
/// processed. One that reports an error may have ended all requests.
#[test]
fn requests_are_only_repeated_after_a_connection_without_errors() {
    const ENHANCE_YOUR_CALM: u8 = 11;
    for (code, is_repeated) in [(0, true), (ENHANCE_YOUR_CALM, false)] {
        let server = raw_server(move |_, mut stream| {
            let settings = [0, 0, 0, 4, 0, 0, 0, 0, 0];
            // GOAWAY; the last stream that was processed is 0, so none.
            let mut goaway = [0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            goaway[16] = code;
            let mut buf = [0; 4096];
            let mut received = Vec::new();
            stream.write_all(&settings).unwrap();
            // The frame that opens the first stream: HEADERS, END_STREAM and
            // END_HEADERS.
            while !received.windows(6).any(|w| w == [1, 5, 0, 0, 0, 1]) {
                match stream.read(&mut buf).unwrap() {
                    0 => return,
                    n => received.extend_from_slice(&buf[..n]),
                }
            }
            stream.write_all(&goaway).unwrap();
            while matches!(stream.read(&mut buf), Ok(n) if n > 0) {}
        });
        block_on(async {
            let result = send(&executor(5000), get(server.url())).await;
            // Both frames of every connection.
            let received = server.accepted() as u64 * (9 + 17);
            assert_eq!(result.bytes_received, received);
            let error = result.error.unwrap().to_string();
            assert_eq!(error.contains("repeatedly"), is_repeated, "{error}");
        });
        assert_eq!(server.accepted(), if is_repeated { 33 } else { 1 });
    }
}

/// Other resets may come after the server acted on the request.
#[test]
fn a_reset_request_is_not_repeated() {
    let server = Server::new(10, usize::MAX, |_, mut reply| async move {
        reply.send_reset(Reason::INTERNAL_ERROR);
    });
    block_on(async {
        let result = send(&executor(5000), get(server.url())).await;
        assert!(matches!(result.error, Some(ExecutionError::Http(_))));
    });
    assert_eq!(server.seen.lock().unwrap().len(), 1);
}

#[test]
fn a_silent_connection_is_replaced() {
    let server = Server::new(10, usize::MAX, |connection, reply| async move {
        if connection == 0 {
            // Forever, but without resetting the stream.
            std::mem::forget(reply);
        } else {
            ok(reply).await;
        }
    });
    block_on(async {
        // Its place is needed for the next one.
        let executor = HttpExecutor::with_config(HttpConfig {
            http_version: HttpVersion::Http2c,
            request_timeout: Duration::from_millis(500),
            max_connections: 1,
            ..Default::default()
        });
        for _ in 0..3 {
            let result = send(&executor, get(server.url())).await;
            assert!(matches!(result.error, Some(ExecutionError::Timeout)));
        }
        assert_ok(&send(&executor, get(server.url())).await);
    });
    assert_eq!(server.accepted(), 2);
}

#[test]
fn a_connection_that_answers_some_requests_is_kept() {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let server = Server::new(100, usize::MAX, |_, reply| async move {
        if COUNT.fetch_add(1, Ordering::SeqCst).is_multiple_of(3) {
            ok(reply).await;
        } else {
            std::mem::forget(reply);
        }
    });
    block_on(async {
        // Enough for an answer on a busy machine.
        let executor = executor(300);
        for number in 0..12 {
            let result = send(&executor, get(server.url())).await;
            let error = result.error;
            assert_eq!(error.is_none(), number % 3 == 0, "{number}: {error:?}");
        }
    });
    assert_eq!(server.accepted(), 1);
}

/// The most headers that the configuration accepts, among them a content-length
/// for the body, over both versions of the protocol.
#[test]
fn accepted_headers_can_be_sent() {
    let mut headers = vec![("content-length".to_string(), "3".to_string())];
    headers.extend((1..MAX_HEADERS).map(|i| (format!("x-{i}"), "1".to_string())));
    check_headers(Protocol::Http, &headers, Some(3)).unwrap();

    let h2 = Server::new(10, usize::MAX, |_, reply| ok(reply));
    let heads = Arc::new(Mutex::new(Vec::new()));
    let log = heads.clone();
    let h1 = raw_server(move |_, mut stream| {
        while let Some(head) = read_request(&stream) {
            log.lock().unwrap().push(head);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
        }
    });
    block_on(async {
        let h1_executor = HttpExecutor::with_timeout(Duration::from_secs(10));
        for (executor, url) in [(executor(10_000), h2.url()), (h1_executor, h1.url())] {
            let mut spec = get(url);
            spec.method = Method::POST;
            spec.body = Some(Bytes::from_static(b"abc"));
            spec.headers = headers.clone();
            assert_ok(&send(&executor, spec).await);
        }
    });
    let seen = h2.seen.lock().unwrap();
    assert_eq!(seen[0].headers().len(), MAX_HEADERS);
    // The request line, the host and the configured ones.
    let head = &heads.lock().unwrap()[0];
    assert_eq!(head.lines().count(), 2 + MAX_HEADERS);
}

#[test]
fn headers_of_the_connection_become_what_http2_has_for_them() {
    let server = Server::new(10, usize::MAX, |_, reply| ok(reply));
    block_on(async {
        let executor = executor(5000);
        let url = server.url();
        let spec = with_header(get(&url), "Host", "example.org:81");
        let spec = with_header(spec, "Connection", "keep-alive");
        assert_ok(&send(&executor, spec).await);
        assert_ok(&send(&executor, get(&url)).await);
        let result = send(&executor, with_header(get(&url), "Host", "a b")).await;
        assert!(result.error.unwrap().to_string().contains("Host header"));
    });
    let seen = server.seen.lock().unwrap();
    assert_eq!(seen[0].uri().authority().unwrap(), "example.org:81");
    assert!(seen[0].headers().is_empty(), "{:?}", seen[0].headers());
    let own = seen[1].uri().authority().unwrap().as_str();
    assert_eq!(own, server.addr.to_string());
}
