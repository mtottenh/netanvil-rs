//! The HTTP client against HTTP/2 servers with few streams, short lives or
//! nothing to say.

mod common;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use futures_util::future::join_all;
use h2::server::{Builder, SendResponse};
use h2::Reason;
use http::{Method, Request, Response};
use hyper::body::Bytes;
use netanvil_http::{HttpConfig, HttpExecutor};
use netanvil_types::{ExecutionError, ExecutionResult, HttpRequestSpec, HttpVersion};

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

/// The first requests are sent before the server's limit is known, so it
/// refuses most of them. Later, others wait while the connection ends.
#[test]
fn requests_wait_for_streams_across_connections() {
    let answer = |_, reply| async {
        tokio::time::sleep(Duration::from_millis(2)).await;
        ok(reply).await
    };
    for (method, body) in [(Method::GET, None), (Method::POST, Some(vec![1; 5000]))] {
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

#[test]
fn a_server_that_always_declines_is_an_error_that_says_so() {
    let server = Server::new(10, usize::MAX, |_, mut reply| async move {
        reply.send_reset(Reason::REFUSED_STREAM);
    });
    block_on(async {
        let result = send(&executor(20_000), get(server.url())).await;
        match result.error {
            Some(ExecutionError::Http(e)) => {
                assert!(e.contains("declined the request 33 times"), "{e}");
                assert!(e.contains("refused"), "{e}");
            }
            other => panic!("{other:?}"),
        }
    });
    assert_eq!(server.accepted(), 1);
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
        if COUNT.fetch_add(1, Ordering::SeqCst) % 3 == 0 {
            ok(reply).await;
        } else {
            std::mem::forget(reply);
        }
    });
    block_on(async {
        let executor = executor(50);
        for number in 0..12 {
            let result = send(&executor, get(server.url())).await;
            assert_eq!(result.error.is_none(), number % 3 == 0);
        }
    });
    assert_eq!(server.accepted(), 1);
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
