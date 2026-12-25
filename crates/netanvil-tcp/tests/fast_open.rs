//! Connections opened with TCP Fast Open. The kernel only hands out cookies in a
//! network that allows it, so every test has its own.

use std::io::Read;
use std::net::{SocketAddr, TcpListener};
use std::time::{Duration, Instant};

use compio::buf::BufResult;
use netanvil_net::{connect, fast_open_outcome, Message};
use netanvil_tcp::{
    ConnectOptions, TcpConfig, TcpExecutor, TcpFraming, TcpRequestSpec, TcpTestMode,
};
use netanvil_test_servers::{network, recording, tcp};
use netanvil_types::{
    ConnectionPolicy, ExecutionError, ExecutionResult, FastOpen, RequestContext, RequestExecutor,
};

/// For clients and servers, whether the servers ask for it or not.
const EVERYWHERE: (&str, &str) = ("tcp_fastopen", "1027");
const CLIENTS_ONLY: &str = "1";

fn in_network(test: impl AsyncFnOnce() + Send) {
    network::private(&[EVERYWHERE], || {
        let runtime = compio::runtime::RuntimeBuilder::new().build().unwrap();
        runtime.block_on(async {
            let limit = Duration::from_secs(30);
            let result = compio::time::timeout(limit, test()).await;
            result.expect("the test hangs")
        })
    });
}

fn executor(policy: ConnectionPolicy) -> TcpExecutor {
    TcpExecutor::with_config(TcpConfig {
        request_timeout: Duration::from_secs(5),
        policy,
        connect: ConnectOptions {
            fast_open: true,
            ..Default::default()
        },
        ..Default::default()
    })
}

fn echo(target: SocketAddr, size: usize) -> TcpRequestSpec {
    TcpRequestSpec {
        target,
        payload: vec![b'x'; size].into(),
        framing: TcpFraming::Raw,
        expect_response: true,
        response_max_bytes: 0,
        mode: TcpTestMode::Echo,
        request_size: 0,
        response_size: 0,
        latency_us: None,
        error_rate: None,
    }
}

async fn send(executor: &TcpExecutor, spec: &TcpRequestSpec) -> ExecutionResult {
    let now = Instant::now();
    let context = RequestContext {
        request_id: 0,
        intended_time: now,
        sent_time: now,
        actual_time: now,
        dispatch_time: now,
        core_id: 0,
        is_sampled: false,
        session_id: None,
    };
    executor.execute(spec, &context).await
}

/// Send, and expect a reply.
async fn outcome(executor: &TcpExecutor, spec: &TcpRequestSpec) -> Option<FastOpen> {
    let result = send(executor, spec).await;
    assert!(result.error.is_none(), "{:?}", result.error);
    result.timing.fast_open
}

#[test]
fn the_first_request_leaves_with_the_syn() {
    in_network(async || {
        let server = tcp::start_tcp_echo();
        let modes = [
            echo(server.addr, 5),
            // Written and read at the same time, and too large for the SYN.
            echo(server.addr, 200_000),
            TcpRequestSpec {
                mode: TcpTestMode::RR,
                request_size: 100,
                response_size: 200,
                ..echo(server.addr, 0)
            },
            TcpRequestSpec {
                mode: TcpTestMode::CRR,
                request_size: 100,
                response_size: 200,
                ..echo(server.addr, 0)
            },
            TcpRequestSpec {
                mode: TcpTestMode::Source,
                response_size: 200,
                ..echo(server.addr, 0)
            },
        ];
        let executor = executor(ConnectionPolicy::AlwaysNew);
        // The server has to hand out a cookie first.
        let first = outcome(&executor, &modes[0]).await;
        assert_eq!(first, Some(FastOpen::NoCookie));
        for spec in modes {
            for _ in 0..3 {
                let outcome = outcome(&executor, &spec).await;
                assert_eq!(outcome, Some(FastOpen::Accepted), "{}", spec.mode);
            }
        }
    });
}

#[test]
fn every_connection_counts_once() {
    in_network(async || {
        let server = recording::tcp_echo();
        let executor = executor(ConnectionPolicy::KeepAlive);
        let spec = echo(server.addr, 5);
        assert_eq!(outcome(&executor, &spec).await, Some(FastOpen::NoCookie));
        for _ in 0..3 {
            assert_eq!(outcome(&executor, &spec).await, None);
        }
        assert_eq!(server.connections(), 1);
    });
}

/// It looks as it does without Fast Open, although the kernel took the request.
#[test]
fn a_refused_connection_is_no_broken_exchange() {
    in_network(async || {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = server.local_addr().unwrap();
        let executor = executor(ConnectionPolicy::AlwaysNew);
        // Get a cookie.
        let accept = std::thread::spawn(move || drop(server.accept()));
        send(&executor, &echo(target, 5)).await;
        accept.join().unwrap();

        for size in [5, 200_000] {
            for _ in 0..20 {
                match send(&executor, &echo(target, size)).await.error {
                    Some(ExecutionError::Connect(_)) => {}
                    other => panic!("{size}: {other:?}"),
                }
            }
        }
    });
}

/// Nobody would notice if such a request were refused.
#[test]
fn a_request_without_a_reply_opens_its_connection_first() {
    in_network(async || {
        let server = tcp::start_tcp_echo();
        let executor = executor(ConnectionPolicy::AlwaysNew);
        outcome(&executor, &echo(server.addr, 5)).await;
        for (mode, response_size) in [
            (TcpTestMode::Echo, 0),
            (TcpTestMode::RR, 0),
            (TcpTestMode::Sink, 0),
            (TcpTestMode::Bidir, 9),
        ] {
            let spec = TcpRequestSpec {
                mode,
                expect_response: false,
                request_size: 5,
                response_size,
                ..echo(server.addr, 5)
            };
            assert_eq!(outcome(&executor, &spec).await, None, "{mode}");
        }
    });
}

#[test]
fn a_server_that_ignores_the_data_gets_it_again() {
    in_network(async || {
        let server = recording::tcp_echo();
        let executor = executor(ConnectionPolicy::AlwaysNew);
        let spec = echo(server.addr, 5);
        outcome(&executor, &spec).await;
        network::set(EVERYWHERE.0, CLIENTS_ONLY).unwrap();
        for _ in 0..2 {
            assert_eq!(outcome(&executor, &spec).await, Some(FastOpen::Ignored));
        }
        assert_eq!(server.requests(), [b"xxxxx"; 3]);
    });
}

/// Whether there is one is decided when connecting, but it is used later.
#[test]
fn a_cookie_can_be_lost_before_the_first_write() {
    for padding in [100, 100_000] {
        in_network(async || {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let target = listener.local_addr().unwrap();
            // Data may be sent without a cookie, and then not anymore.
            network::set(EVERYWHERE.0, "7").unwrap();
            let options = ConnectOptions {
                fast_open: true,
                ..Default::default()
            };
            let mut socket = options.tcp_socket(target).unwrap();
            connect(&socket, target).await.unwrap();
            network::set(EVERYWHERE.0, EVERYWHERE.1).unwrap();

            let mut message = Message::default();
            message.copy(b"head");
            message.pad(padding);
            let mut received = vec![0; message.len()];
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream.read_exact(&mut received).unwrap();
                received
            });
            let BufResult(result, _) = message.write_to(&mut socket).await;
            result.unwrap();
            assert!(server.join().unwrap().starts_with(b"head\0"));
            assert_eq!(fast_open_outcome(&socket), Some(FastOpen::NoCookie));
        });
    }
}
