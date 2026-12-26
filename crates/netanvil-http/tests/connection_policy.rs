//! How many requests the server gets on each connection.

mod common;

use std::io::Write;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use futures_util::future::join_all;
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use http::Response;
use netanvil_http::{HttpConfig, HttpExecutor};
use netanvil_types::target::Targets;
use netanvil_types::{
    ConnectionPolicy, ConnectionUse, CountDistribution, ExecutionError, ExecutionResult,
    HttpRequestSpec, HttpVersion, RequestExecutor,
};

fn mixed(persistent_ratio: f64, lifetime: Option<CountDistribution>) -> ConnectionPolicy {
    ConnectionPolicy::Mixed {
        persistent_ratio,
        connection_lifetime: lifetime,
    }
}

fn fixed(requests: u32) -> ConnectionPolicy {
    mixed(1.0, Some(CountDistribution::Fixed(requests)))
}

fn executor(connection_policy: ConnectionPolicy, max_connections: usize) -> HttpExecutor {
    HttpExecutor::with_config(HttpConfig {
        connection_policy,
        max_connections,
        request_timeout: Duration::from_secs(20),
        ..Default::default()
    })
}

/// The `Connection` headers of the requests on each connection.
type Log = Arc<Mutex<Vec<Vec<String>>>>;

/// Keeps connections open until the client closes them.
fn http1_server() -> (RawServer, Log) {
    let log = Log::default();
    let shared = log.clone();
    let server = raw_server(move |number, mut stream| {
        stream.set_nodelay(true).unwrap();
        while let Some(head) = read_request(&stream) {
            let head = head.to_ascii_lowercase();
            let options = head.lines().filter_map(|l| l.strip_prefix("connection: "));
            let options = options.collect::<Vec<_>>().join(",");
            let mut log = shared.lock().unwrap();
            if log.len() <= number {
                log.resize(number + 1, vec![]);
            }
            log[number].push(options);
            drop(log);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
        }
    });
    (server, log)
}

/// Requests per connection, after checking that the last one says so and no
/// other does.
fn counts(log: &Log, is_complete: impl Fn(usize) -> bool) -> Vec<usize> {
    let log = log.lock().unwrap();
    for connection in log.iter() {
        let (last, others) = connection.split_last().unwrap();
        assert!(others.iter().all(String::is_empty), "{connection:?}");
        let expected = ["", "close"][usize::from(is_complete(connection.len()))];
        assert_eq!(last, expected, "{connection:?}");
    }
    log.iter().map(Vec::len).collect()
}

/// `total` requests, `concurrency` at a time.
async fn run(executor: &HttpExecutor, spec: &HttpRequestSpec, total: usize, concurrency: usize) {
    join_all((0..concurrency).map(|_| async {
        for _ in 0..total / concurrency {
            assert_ok(&send(executor, spec.clone()).await);
        }
    }))
    .await;
}

#[test]
fn lifetime_counts_the_requests_of_each_connection() {
    for concurrency in [1, 5] {
        let (server, log) = http1_server();
        block_on(async {
            let executor = executor(fixed(10), 0);
            run(&executor, &get(server.url()), 200, concurrency).await;
        });
        let counts = counts(&log, |n| n == 10);
        assert_eq!(counts.iter().sum::<usize>(), 200);
        let unfinished = counts.iter().filter(|n| **n != 10).count();
        assert!(unfinished < concurrency, "{counts:?}");
        assert!(counts.iter().all(|n| *n <= 10), "{counts:?}");
    }
}

/// The lifetime is sampled for every connection.
#[test]
fn lifetimes_vary_as_configured() {
    let (server, log) = http1_server();
    block_on(async {
        let lifetime = CountDistribution::Uniform { min: 5, max: 15 };
        let executor = executor(mixed(1.0, Some(lifetime)), 0);
        run(&executor, &get(server.url()), 400, 1).await;
    });
    let mut counts: Vec<_> = log.lock().unwrap().iter().map(Vec::len).collect();
    counts.pop();
    assert!(counts.iter().all(|n| (5..=15).contains(n)), "{counts:?}");
    assert!(counts.iter().any(|n| *n != counts[0]), "{counts:?}");
}

/// Requests that wait use the connection they are given, also if they are the
/// last on it.
#[test]
fn waiting_requests_do_not_waste_connections() {
    let (server, log) = http1_server();
    block_on(async {
        let executor = executor(fixed(10), 9);
        run(&executor, &get(server.url()), 1000, 50).await;
    });
    let counts = counts(&log, |n| n == 10);
    assert!(counts.iter().all(|n| *n <= 10), "{counts:?}");
    let unfinished = counts.iter().filter(|n| **n < 10).count();
    assert!(unfinished <= 9, "{counts:?}");
}

#[test]
fn requests_that_ask_to_close_use_the_connection_they_waited_for() {
    let (server, _) = http1_server();
    block_on(async {
        let executor = executor(ConnectionPolicy::KeepAlive, 1);
        let spec = get(server.url());
        let last = with_header(spec.clone(), "Connection", "close");
        let requests = [spec.clone(), last, spec.clone(), spec].map(|s| send(&executor, s));
        join_all(requests).await.iter().for_each(assert_ok);
    });
    assert_eq!(server.accepted(), 2);
}

#[test]
fn ratio_decides_how_many_requests_are_the_last() {
    let connections = |policy| {
        let (server, log) = http1_server();
        block_on(async { run(&executor(policy, 0), &get(server.url()), 1000, 1).await });
        let counts = log.lock().unwrap().iter().map(Vec::len).collect::<Vec<_>>();
        assert_eq!(counts.iter().sum::<usize>(), 1000);
        counts.len()
    };
    assert_eq!(connections(ConnectionPolicy::KeepAlive), 1);
    assert_eq!(connections(ConnectionPolicy::AlwaysNew), 1000);
    assert_eq!(connections(mixed(0.0, None)), 1000);
    assert_eq!(connections(mixed(1.0, None)), 1);
    let half = connections(mixed(0.5, None));
    // 8 standard deviations.
    assert!((375..=625).contains(&half), "{half}");
}

#[test]
fn headers_of_plugins_and_the_policy_go_together() {
    let (server, log) = http1_server();
    block_on(async {
        let executor = executor(fixed(3), 0);
        let spec = get(server.url());
        // Asks for less than the policy allows.
        assert_ok(&send(&executor, spec.clone()).await);
        let last = with_header(spec.clone(), "Connection", "close");
        assert_ok(&send(&executor, last).await);
        // Asks for more.
        let keep = with_header(spec, "Connection", "keep-alive");
        for _ in 0..4 {
            assert_ok(&send(&executor, keep.clone()).await);
        }
    });
    let seen = log.lock().unwrap();
    let keep = "keep-alive";
    let expected: [&[&str]; 3] = [&["", "close"], &[keep, keep, "keep-alive,close"], &[keep]];
    assert_eq!(*seen, expected);
}

/// `NoReuse` leaves connections open, so it must not announce their end.
#[test]
fn abandoned_connections_look_kept_alive() {
    let (server, log) = http1_server();
    block_on(async {
        let executor = executor(ConnectionPolicy::NoReuse, 0);
        run(&executor, &get(server.url()), 5, 1).await;
    });
    assert_eq!(counts(&log, |_| false), [1; 5]);
}

/// A request that has to move to a new connection is no longer the last.
#[test]
fn a_repeated_request_is_counted_on_its_new_connection() {
    let log = Arc::new(Mutex::new(vec![]));
    let shared = log.clone();
    let has_closed = Arc::new(AtomicBool::new(false));
    let closed = has_closed.clone();
    let server = raw_server(move |number, mut stream| {
        while let Some(head) = read_request(&stream) {
            let is_last = head.to_ascii_lowercase().contains("connection: close");
            shared.lock().unwrap().push((number, is_last));
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
            if number == 0 {
                break;
            }
        }
        drop(stream);
        closed.store(true, Ordering::SeqCst);
    });
    block_on(async {
        let executor = executor(fixed(2), 0);
        assert_ok(&send(&executor, get(server.url())).await);
        // Blocks this thread, so that the client does not notice.
        while !has_closed.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(20));
        for _ in 0..2 {
            assert_ok(&send(&executor, get(server.url())).await);
        }
    });
    assert_eq!(*log.lock().unwrap(), [(0, false), (1, false), (1, true)]);
}

/// Forwards connections to `server`, until told to close them.
struct Relay {
    addr: SocketAddr,
    clients: Arc<Mutex<Vec<TcpStream>>>,
}

impl Relay {
    fn to(server: SocketAddr) -> Self {
        let clients = Arc::new(Mutex::new(vec![]));
        let list = clients.clone();
        let relay = raw_server(move |_, client| {
            list.lock().unwrap().push(client.try_clone().unwrap());
            let upstream = TcpStream::connect(server).unwrap();
            let copy = |mut from: TcpStream, mut to: TcpStream| {
                let _ = std::io::copy(&mut from, &mut to);
                let _ = to.shutdown(Shutdown::Both);
            };
            let (from, to) = (upstream.try_clone().unwrap(), client.try_clone().unwrap());
            std::thread::spawn(move || copy(from, to));
            copy(client, upstream);
        });
        Self {
            addr: relay.addr,
            clients,
        }
    }

    fn hang_up(&self) {
        for client in self.clients.lock().unwrap().drain(..) {
            client.shutdown(Shutdown::Both).unwrap();
        }
    }
}

/// A worker that was held up does not know yet that the server has closed an
/// idle connection. That must not cost a request.
#[test]
fn requests_do_not_fail_on_connections_closed_while_the_client_was_held_up() {
    let certs = Certs::new();
    for (https, version) in [
        (false, HttpVersion::Http1),
        (true, HttpVersion::Http1),
        (false, HttpVersion::Http2c),
        (true, HttpVersion::Http2),
    ] {
        let tls = https.then(|| certs.server(&["h2", "http/1.1"]));
        let server = hello_server(tls);
        let relay = Relay::to(server.addr);
        let scheme = if https { "https" } else { "http" };
        let spec = get(format!("{scheme}://localhost:{}/", relay.addr.port()));
        block_on(async {
            let executor = HttpExecutor::with_config(HttpConfig {
                http_version: version,
                tls: certs.client(),
                request_timeout: Duration::from_secs(10),
                ..Default::default()
            });
            for connections in 1..=5 {
                let result = send(&executor, spec.clone()).await;
                assert!(result.error.is_none(), "{scheme} {version:?}: {result:?}");
                assert_eq!(server.accepted(), connections, "{scheme} {version:?}");
                // Back to the pool.
                sleep_ms(20).await;
                relay.hang_up();
                std::thread::sleep(Duration::from_millis(5));
            }
        });
    }
}

/// The server closes each connection right after its answer. A busy worker sees
/// the answer when the connection is long closed, but not yet that it is.
#[test]
fn requests_do_not_fail_on_connections_closed_after_the_answer() {
    const TASKS: usize = 40;
    const REQUESTS: usize = 5;
    let server = raw_server(|_, mut client| {
        read_request(&client);
        // The answer leaves together with the end of the connection. If the
        // server were interrupted in between, a request could be on its way
        // when it closes, and that one has to fail.
        socket2::SockRef::from(&client).set_tcp_cork(true).unwrap();
        let _ = client.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    });
    let spec = get(server.url());
    let failures = block_on(async {
        let executor = Rc::new(HttpExecutor::new());
        let tasks: Vec<_> = (0..TASKS)
            .map(|_| {
                let (executor, spec) = (executor.clone(), spec.clone());
                compio::runtime::spawn(async move {
                    let mut failures = Vec::new();
                    for _ in 0..REQUESTS {
                        failures.extend(send(&executor, spec.clone()).await.error);
                    }
                    failures
                })
            })
            .collect();
        let busy = compio::runtime::spawn(async {
            loop {
                // Meanwhile, the server answers and closes.
                std::thread::sleep(Duration::from_millis(5));
                sleep_ms(1).await;
            }
        });
        let mut failures = Vec::new();
        for task in tasks {
            failures.extend(task.await.unwrap());
        }
        drop(busy);
        failures
    });
    assert!(
        failures.is_empty(),
        "{} of {} requests failed: {:?}",
        failures.len(),
        TASKS * REQUESTS,
        failures[0]
    );
    assert_eq!(server.accepted(), TASKS * REQUESTS);
}

// --- HTTP/2 ---

fn http2(connection_policy: ConnectionPolicy) -> HttpExecutor {
    HttpExecutor::with_config(HttpConfig {
        connection_policy,
        http_version: HttpVersion::Http2c,
        request_timeout: Duration::from_secs(10),
        ..Default::default()
    })
}

#[test]
fn http2_connections_have_a_lifetime_too() {
    let server = hello_server(None);
    let url = server.url("http");
    block_on(async {
        let executor = http2(fixed(10));
        run(&executor, &get(&url), 30, 1).await;
        sleep_ms(100).await;
        // Closed as soon as the last request is done.
        assert_eq!((server.accepted(), server.open()), (3, 0));
        // Also if all requests come before there is any connection, and if
        // several more are on a connection when the last one gets it.
        for expected in [13, 23] {
            let requests = (0..100).map(|_| send(&executor, get(&url)));
            join_all(requests).await.iter().for_each(assert_ok);
            assert_eq!(server.accepted(), expected);
        }
        sleep_ms(100).await;
        assert_eq!(server.open(), 0);
    });
}

/// Requests only wait for a connection that has a place for them.
#[test]
fn http2_connections_are_opened_at_the_same_time() {
    let certs = Certs::new();
    for (policy, connections) in [
        (ConnectionPolicy::AlwaysNew, 8),
        (fixed(4), 2),
        (ConnectionPolicy::KeepAlive, 1),
    ] {
        // Never answers the TLS handshake, so no connection is ever open.
        let server = raw_server(|_, stream| while read_request(&stream).is_some() {});
        block_on(async {
            let executor = HttpExecutor::with_config(HttpConfig {
                connection_policy: policy.clone(),
                http_version: HttpVersion::Http2,
                tls: certs.client(),
                request_timeout: Duration::from_millis(500),
                ..Default::default()
            });
            let url = server.url().replace("http:", "https:");
            let requests = join_all((0..8).map(|_| send(&executor, get(&url))));
            let (_, ()) = futures_util::join!(requests, async {
                sleep_ms(300).await;
                assert_eq!(server.accepted(), connections, "{policy:?}");
            });
        });
    }
}

#[test]
fn http2_requests_at_the_same_time_follow_the_policy() {
    let started = Arc::new(tokio::sync::Barrier::new(20));
    let server = hyper_server(None, move |_| {
        let started = started.clone();
        async move {
            started.wait().await;
            Response::new(full("hello"))
        }
    });
    for (policy, connections) in [
        (ConnectionPolicy::AlwaysNew, 20),
        (ConnectionPolicy::NoReuse, 20),
        (fixed(4), 5),
        (ConnectionPolicy::KeepAlive, 1),
    ] {
        let before = server.accepted();
        block_on(async {
            let executor = http2(policy.clone());
            run(&executor, &get(server.url("http")), 20, 20).await;
        });
        assert_eq!(server.accepted() - before, connections, "{policy:?}");
    }
}

/// If the first request, which opens the connection, is given up, the others
/// share the next one.
#[test]
fn http2_lifetime_survives_a_cancelled_request() {
    let server = hello_server(None);
    let url = server.url("http");
    block_on(async {
        let executor = http2(fixed(10));
        let first = compio::time::timeout(Duration::ZERO, send(&executor, get(&url)));
        let others = join_all((0..20).map(|_| send(&executor, get(&url))));
        let (_, others) = futures_util::join!(first, others);
        others.iter().for_each(assert_ok);
        assert!(
            (2..=4).contains(&server.accepted()),
            "{}",
            server.accepted()
        );
    });
}

/// Those that still wait for a connection to a target that is not used any more count as well.
#[test]
fn requests_that_wait_are_counted_over_all_targets() {
    // They never answer.
    let servers =
        [(), ()].map(|_| raw_server(|_, stream| while read_request(&stream).is_some() {}));
    block_on(async {
        let executor = executor(ConnectionPolicy::KeepAlive, 2);
        let urls = servers.each_ref().map(RawServer::url);
        let specs: Vec<_> = [3, 5]
            .iter()
            .zip(&urls)
            .flat_map(|(n, url)| vec![get(url); *n])
            .collect();
        let context = context();
        let mut requests: FuturesUnordered<_> = specs
            .iter()
            .map(|spec| executor.execute(spec, &context))
            .collect();
        let is_early = compio::time::timeout(Duration::from_millis(100), requests.next()).await;
        assert!(is_early.is_err());
        let expected = Some(ConnectionUse {
            open: 4,
            waiting: 1 + 3,
            ..Default::default()
        });
        assert_eq!(executor.connection_use(), expected);
        executor.update_targets(&Targets::from(urls[..1].to_vec()));
        assert_eq!(executor.connection_use(), expected);
        drop(requests);
        sleep_ms(50).await;
        assert_eq!(executor.connection_use(), Some(ConnectionUse::default()));
    });
}

/// Two of three requests on each connection wait for the one that opens it, and that one
/// waits for the limit.
#[test]
fn all_that_need_the_next_http2_connection_wait_for_the_limit() {
    let server = hyper_server(None, |_| async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        Response::new(full("hello"))
    });
    let executor = |request_timeout| {
        HttpExecutor::with_config(HttpConfig {
            connection_policy: fixed(3),
            http_version: HttpVersion::Http2c,
            max_connections: 1,
            request_timeout,
            ..Default::default()
        })
    };
    let (spec, context) = (get(server.url("http")), context());
    let run = |timeout, look: &dyn Fn(ConnectionUse)| {
        block_on(async {
            let executor = executor(timeout);
            let requests = (0..9).map(|_| executor.execute(&spec, &context));
            let requests: FuturesUnordered<_> = requests.collect();
            let results = requests.collect::<Vec<_>>();
            let mut results = std::pin::pin!(results);
            let early = compio::time::timeout(Duration::from_millis(100), results.as_mut());
            assert!(early.await.is_err());
            look(executor.connection_use().unwrap());
            let results = results.await;
            assert_eq!(executor.connection_use().unwrap().waiting, 0);
            results
        })
    };
    let results = run(Duration::from_secs(20), &|now| {
        assert_eq!((now.open, now.waiting), (1, 6));
    });
    results.iter().for_each(assert_ok);
    let waits = results.iter().map(|r| r.timing.connection_wait);
    let mut waits: Vec<_> = waits.collect();
    waits.sort();
    // The first three did not wait, and the others for one connection or for two.
    assert_eq!(waits[2], Duration::ZERO);
    assert!(waits[3] >= Duration::from_millis(150), "{waits:?}");
    assert!(waits[6] >= Duration::from_millis(350), "{waits:?}");

    // Those that never had one say nothing about the target.
    let results = run(Duration::from_millis(150), &|_| ());
    let gave_up = |r: &&ExecutionResult| matches!(r.error, Some(ExecutionError::Client(_)));
    assert_eq!(results.iter().filter(gave_up).count(), 6, "{results:?}");
}

/// It keeps all connections busy, so that others wait for one is its fault too.
#[test]
fn a_target_that_never_replies_is_to_blame_over_http2_too() {
    let silent = raw_server(|_, stream| while read_request(&stream).is_some() {});
    let timeout = Duration::from_millis(300);
    let gave_up = |connection_policy, http_version| {
        block_on(async {
            let executor = HttpExecutor::with_config(HttpConfig {
                connection_policy,
                http_version,
                max_connections: 1,
                request_timeout: timeout,
                ..Default::default()
            });
            let request = |i: u64| {
                let (executor, spec) = (&executor, get(silent.url()));
                async move {
                    sleep_ms(i * 10).await;
                    send(executor, spec).await
                }
            };
            let results = join_all((0..200).map(request)).await;
            let of_client =
                |r: &&ExecutionResult| matches!(r.error, Some(ExecutionError::Client(_)));
            assert!(results.iter().all(|r| r.error.is_some()));
            results.iter().filter(of_client).count()
        })
    };
    // That is certain only after a while: about 45 were sent until then.
    for policy in [fixed(10), fixed(100), ConnectionPolicy::KeepAlive] {
        let count = gave_up(policy.clone(), HttpVersion::Http2c);
        assert!(count < 100, "{count} of 200 with {policy:?}");
    }
}

/// Requests that got their connection too late for a reply would only keep it from others.
#[test]
fn requests_over_http2_are_not_sent_too_late() {
    let received = Arc::new(AtomicUsize::new(0));
    let also_received = received.clone();
    let server = hyper_server(None, move |_| {
        also_received.fetch_add(1, Ordering::SeqCst);
        async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            Response::new(full("hello"))
        }
    });
    // 10 requests in 150 ms are possible, and 30 arrive.
    let answered = || {
        block_on(async {
            let executor = HttpExecutor::with_config(HttpConfig {
                connection_policy: fixed(10),
                http_version: HttpVersion::Http2c,
                max_connections: 1,
                request_timeout: Duration::from_millis(400),
                ..Default::default()
            });
            let request = |i: u64| {
                let (executor, spec) = (&executor, get(server.url("http")));
                async move {
                    sleep_ms(i * 5).await;
                    send(executor, spec).await
                }
            };
            let results = join_all((0..600).map(request)).await;
            results.iter().filter(|r| r.error.is_none()).count()
        })
    };
    // If they were sent all the same, it would be 7 of 10. On a busy machine, replies can take
    // longer than expected, but not each time.
    let are_answered = (0..5).any(|_| {
        received.store(0, Ordering::SeqCst);
        let answered = answered();
        let received = received.load(Ordering::SeqCst);
        println!("{answered} of {received} were answered");
        answered * 100 >= received * 85
    });
    assert!(are_answered);
}

/// hyper lets requests wait for a stream, and does not say how many. With a connection for
/// each request, they wait for that.
#[test]
fn nobody_knows_how_many_wait_for_a_stream() {
    let server = hello_server(None);
    let url = server.url("http");
    block_on(async {
        let executor = http2(ConnectionPolicy::KeepAlive);
        assert_ok(&send(&executor, get(&url)).await);
        let one = ConnectionUse {
            open: 1,
            has_streams: true,
            ..Default::default()
        };
        assert_eq!(executor.connection_use(), Some(one));
    });
    let silent = raw_server(|_, stream| while read_request(&stream).is_some() {});
    block_on(async {
        let executor = HttpExecutor::with_config(HttpConfig {
            connection_policy: ConnectionPolicy::AlwaysNew,
            http_version: HttpVersion::Http2c,
            max_connections: 2,
            ..Default::default()
        });
        let (spec, context) = (get(silent.url()), context());
        let requests = (0..5).map(|_| executor.execute(&spec, &context));
        let mut requests: FuturesUnordered<_> = requests.collect();
        let is_early = compio::time::timeout(Duration::from_millis(100), requests.next()).await;
        assert!(is_early.is_err());
        let now = executor.connection_use().unwrap();
        assert_eq!((now.open, now.waiting), (2, 3));
    });
}
