//! The executor against a small in-process RESP server.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::join_all;
use netanvil_redis::{
    encode_command, RedisConfig, RedisExecutor, RedisRequestSpec, SimpleRedisGenerator,
};
use netanvil_types::target::Targets;
use netanvil_types::{
    ClientError, ConnectionPolicy, ExecutionError, ExecutionResult, Protocol, RequestContext,
    RequestExecutor, RequestGenerator, ValueDistribution,
};

const TIMEOUT: Duration = Duration::from_secs(5);

struct Server {
    addr: SocketAddr,
    /// Commands received, in order, by connection.
    log: Arc<Mutex<Vec<Vec<Vec<String>>>>>,
}

impl Server {
    fn connections(&self) -> usize {
        self.log.lock().unwrap().len()
    }

    fn commands(&self) -> usize {
        self.log.lock().unwrap().iter().map(Vec::len).sum()
    }
}

/// Read a line such as `$5` and return its number.
fn read_header(reader: &mut impl BufRead, prefix: char) -> Option<usize> {
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    line.strip_prefix(prefix)?.trim_end().parse().ok()
}

fn read_command(reader: &mut impl BufRead) -> Option<Vec<String>> {
    let count = read_header(reader, '*')?;
    let mut parts = Vec::new();
    for _ in 0..count {
        let len = read_header(reader, '$')?;
        let mut data = vec![0; len + 2];
        reader.read_exact(&mut data).ok()?;
        assert_eq!(data.split_off(len), b"\r\n");
        parts.push(String::from_utf8(data).unwrap());
    }
    Some(parts)
}

fn start() -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let shared = log.clone();
    std::thread::spawn(move || {
        for (index, stream) in listener.incoming().enumerate() {
            shared.lock().unwrap().push(Vec::new());
            let log = shared.clone();
            std::thread::spawn(move || {
                handle(stream.unwrap(), |command| {
                    log.lock().unwrap()[index].push(command.to_vec());
                })
            });
        }
    });
    Server { addr, log }
}

fn handle(mut stream: TcpStream, log: impl Fn(&[String])) {
    stream.set_nodelay(true).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut store = HashMap::new();
    while let Some(command) = read_command(&mut reader) {
        log(&command);
        let parts: Vec<&str> = command.iter().map(String::as_str).collect();
        let reply = match parts[..] {
            ["PING"] => "+PONG\r\n".into(),
            ["AUTH", "secret"] | ["SELECT", "3"] => "+OK\r\n".into(),
            ["AUTH", "slow"] => {
                std::thread::sleep(Duration::from_millis(50));
                "+OK\r\n".into()
            }
            ["AUTH", _] => "-WRONGPASS invalid password\r\n".into(),
            ["SET", key, value] => {
                store.insert(key.to_owned(), value.to_owned());
                "+OK\r\n".into()
            }
            ["GET", key] => match store.get(key) {
                Some(value) => format!("${}\r\n{value}\r\n", value.len()),
                None => "$-1\r\n".into(),
            },
            ["EXEC"] => "*2\r\n+OK\r\n-WRONGTYPE bad value\r\n".into(),
            ["BLPOP", ..] => "*-1\r\n".into(),
            ["LARGE", size] => {
                let size = size.parse().unwrap();
                format!("${size}\r\n{}\r\n", "x".repeat(size))
            }
            ["RAW", reply] => reply.to_owned(),
            ["SLEEP", ms] => {
                std::thread::sleep(Duration::from_millis(ms.parse().unwrap()));
                "+OK\r\n".into()
            }
            // One byte at a time.
            ["SPLIT"] => {
                for byte in b"*2\r\n$5\r\nhello\r\n:42\r\n" {
                    stream.write_all(&[*byte]).unwrap();
                    std::thread::sleep(Duration::from_micros(200));
                }
                continue;
            }
            // A second reply that no command asked for, some time later.
            ["LATE"] => {
                stream.write_all(b"+OK\r\n").unwrap();
                std::thread::sleep(Duration::from_millis(5));
                "-ERR surplus\r\n".into()
            }
            ["HANG"] => continue,
            ["CLOSE"] => return,
            // It repeats the start of what it has got, as Redis does.
            _ => format!("-ERR unknown command '{:.128}'\r\n", parts.join("' '")),
        };
        if stream.write_all(reply.as_bytes()).is_err() {
            return;
        }
    }
}

fn context() -> RequestContext {
    let now = Instant::now();
    RequestContext {
        request_id: 0,
        intended_time: now,
        sent_time: now,
        actual_time: now,
        dispatch_time: now,
        core_id: 0,
        is_sampled: false,
        session_id: None,
    }
}

fn args(command: &[&str]) -> Vec<bytes::Bytes> {
    command[1..].iter().map(|s| s.to_string().into()).collect()
}

async fn run(executor: &RedisExecutor, server: &Server, command: &[&str]) -> ExecutionResult {
    let spec = RedisRequestSpec {
        target: server.addr,
        command: command[0].into(),
        args: args(command),
    };
    executor.execute(&spec, &context()).await
}

#[compio::test]
async fn replies_map_to_status_and_error() {
    let server = start();
    let executor = RedisExecutor::new(TIMEOUT);
    let cases: [(&[&str], u16, Option<&str>); 9] = [
        (&["PING"], 0, None),
        (&["SET", "k", "a\r\nb"], 0, None),
        (&["GET", "k"], 0, None),
        (&["GET", "missing"], 1, None),
        (&["BLPOP", "k", "1"], 1, None),
        (&["SPLIT"], 0, None),
        (&["LARGE", "3000000"], 0, None),
        (&["NONSENSE", "token"], 2, Some("ERR unknown command '…'")),
        (&["EXEC"], 2, Some("WRONGTYPE bad value")),
    ];
    for (command, status, error) in cases {
        let r = run(&executor, &server, command).await;
        assert_eq!(r.status, Some(status), "{command:?}: {:?}", r.error);
        match (&r.error, error) {
            (None, None) => {}
            (Some(ExecutionError::Other(message)), Some(expected)) => {
                assert_eq!(message, expected)
            }
            other => panic!("{command:?}: {other:?}"),
        }
        let request = encode_command(command[0], &args(command));
        assert_eq!(r.bytes_sent, request.len() as u64);
    }
    // Error replies do not cost the connection.
    assert_eq!(server.connections(), 1);
}

/// Large arguments take another way to the socket than small ones.
#[compio::test]
async fn arguments_of_any_size_arrive_unchanged() {
    let server = start();
    let executor = RedisExecutor::new(TIMEOUT);
    let large: String = ('a'..='z').cycle().take(100_000).collect();
    let commands: [&[&str]; 4] = [
        &["SET", "k", &large],
        &["SET", &large, "v"],
        &["RPUSH", &large, "", "b", &large, &large[..20_000], "end"],
        &["PING"],
    ];
    for command in commands {
        run(&executor, &server, command).await;
    }
    assert!(server.log.lock().unwrap()[0] == commands);
}

#[compio::test]
async fn response_size_is_the_whole_reply() {
    let server = start();
    let r = run(&RedisExecutor::new(TIMEOUT), &server, &["LARGE", "1000"]).await;
    assert_eq!(r.response_size, 1000 + "$1000\r\n\r\n".len() as u64);
}

#[compio::test]
async fn failed_requests_count_what_was_written_and_read() {
    let server = start();
    let executor = RedisExecutor::new(Duration::from_secs(1));
    for reply in ["$9\r\npart", "garbage\r\n", "*2\r\n+OK\r\n"] {
        let command = ["RAW", reply];
        let r = run(&executor, &server, &command).await;
        assert!(r.error.is_some());
        assert_eq!(r.response_size, reply.len() as u64, "{reply:?}");
        let request = encode_command(command[0], &args(&command));
        assert_eq!(r.bytes_sent, request.len() as u64);
    }
}

#[compio::test]
async fn new_connections_authenticate_and_select() {
    let server = start();
    let executor = RedisExecutor::with_auth(TIMEOUT, Some("secret".into()), Some(3));
    for _ in 0..2 {
        assert!(run(&executor, &server, &["PING"]).await.error.is_none());
    }
    let expected = [
        &["AUTH", "secret"][..],
        &["SELECT", "3"],
        &["PING"],
        &["PING"],
    ];
    assert_eq!(*server.log.lock().unwrap(), [expected]);
}

#[compio::test]
async fn failed_authentication_is_a_connect_error() {
    let server = start();
    let executor = RedisExecutor::with_auth(TIMEOUT, Some("wrong".into()), None);
    for _ in 0..2 {
        let r = run(&executor, &server, &["PING"]).await;
        assert!(
            matches!(&r.error, Some(ExecutionError::Connect(m)) if m.contains("WRONGPASS")),
            "{:?}",
            r.error
        );
        assert_eq!(r.bytes_sent, 0);
    }
    // The command must not run on an unauthenticated connection.
    assert_eq!(server.commands(), 2);
}

#[compio::test]
async fn closed_and_confused_connections_are_not_reused() {
    let server = start();
    let executor = RedisExecutor::new(TIMEOUT);
    for (i, command) in [
        &["CLOSE"][..],
        &["RAW", "garbage\r\n"],
        &["RAW", "$3\r\nabcde\r\n"],
    ]
    .iter()
    .enumerate()
    {
        let r = run(&executor, &server, command).await;
        assert!(matches!(r.error, Some(ExecutionError::Protocol(_))));
        assert_eq!(server.connections(), i + 1);
    }
    // One reply too many would answer the next command.
    let r = run(&executor, &server, &["RAW", "+OK\r\n-ERR surplus\r\n"]).await;
    assert!(r.error.is_none());
    assert!(run(&executor, &server, &["PING"]).await.error.is_none());
    assert_eq!(server.connections(), 5);
}

#[compio::test]
async fn surplus_reply_that_arrives_late_does_not_answer_the_next_command() {
    let server = start();
    let executor = RedisExecutor::new(TIMEOUT);
    assert!(run(&executor, &server, &["LATE"]).await.error.is_none());
    compio::time::sleep(Duration::from_millis(500)).await;
    assert!(run(&executor, &server, &["PING"]).await.error.is_none());
    assert_eq!(server.connections(), 2);
}

#[compio::test]
async fn idle_timeout_reaches_the_pool() {
    for (idle_timeout, connections) in [(Duration::ZERO, 3), (TIMEOUT, 1)] {
        let server = start();
        let executor = RedisExecutor::with_config(RedisConfig {
            idle_timeout: Some(idle_timeout),
            ..Default::default()
        });
        for _ in 0..3 {
            assert!(run(&executor, &server, &["PING"]).await.error.is_none());
        }
        assert_eq!(server.connections(), connections);
    }
}

#[compio::test]
async fn connection_policy_decides_about_reuse() {
    let mixed = |persistent_ratio, lifetime: Option<u32>| ConnectionPolicy::Mixed {
        persistent_ratio,
        connection_lifetime: lifetime.map(ValueDistribution::Fixed),
    };
    for (policy, connections) in [
        (ConnectionPolicy::KeepAlive, 1),
        (ConnectionPolicy::AlwaysNew, 6),
        (mixed(1.0, Some(3)), 2),
        (mixed(0.0, None), 6),
    ] {
        let server = start();
        let executor = RedisExecutor::with_config(RedisConfig {
            policy: policy.clone(),
            ..Default::default()
        });
        for _ in 0..6 {
            assert!(run(&executor, &server, &["PING"]).await.error.is_none());
        }
        assert_eq!(server.connections(), connections, "{policy:?}");
    }
}

#[compio::test]
async fn timed_out_connection_is_not_reused() {
    let server = start();
    let executor = RedisExecutor::with_config(RedisConfig {
        // Long enough for the PING even on a busy machine.
        request_timeout: Duration::from_millis(500),
        max_connections: 1,
        ..Default::default()
    });
    let r = run(&executor, &server, &["HANG"]).await;
    assert!(matches!(r.error, Some(ExecutionError::Timeout)));
    assert!(run(&executor, &server, &["PING"]).await.error.is_none());
    assert_eq!(server.connections(), 2);
}

#[compio::test]
async fn connection_limit_is_respected() {
    let server = start();
    let limited = |timeout| {
        RedisExecutor::with_config(RedisConfig {
            request_timeout: timeout,
            max_connections: 2,
            ..Default::default()
        })
    };
    let executor = limited(TIMEOUT);
    let requests = (0..6).map(|_| run(&executor, &server, &["SLEEP", "20"]));
    let start = Instant::now();
    let results = join_all(requests).await;
    assert!(results.iter().all(|r| r.error.is_none()));
    assert!(start.elapsed() >= Duration::from_millis(60));
    assert!(results
        .iter()
        .any(|r| r.timing.total >= Duration::from_millis(60)));
    assert_eq!(server.connections(), 2);

    let executor = limited(Duration::from_millis(50));
    let requests = (0..3).map(|_| run(&executor, &server, &["SLEEP", "200"]));
    let results = join_all(requests).await;
    let error = &results[2].error;
    let exhausted = ClientError::PoolExhausted { limit: 2 };
    assert!(
        matches!(error, Some(ExecutionError::Client(e)) if *e == exhausted),
        "{error:?}"
    );
}

/// Requests that waited too long for a connection must not take it from those
/// that can still be answered.
#[compio::test]
async fn overload_does_not_reduce_what_the_connections_carry() {
    let server = start();
    let executor = RedisExecutor::with_config(RedisConfig {
        request_timeout: Duration::from_millis(400),
        max_connections: 4,
        ..Default::default()
    });
    // In 2 s, 4 connections can carry 160 of these 640.
    let start = Instant::now();
    let results = join_all((0..640).map(|i| {
        let (executor, server) = (&executor, &server);
        async move {
            compio::time::sleep_until(start + i * Duration::from_micros(3125)).await;
            run(executor, server, &["SLEEP", "50"]).await
        }
    }))
    .await;
    let ok = results.iter().filter(|r| r.error.is_none()).count();
    assert!(ok >= 100, "{ok}");
    // Without a timeout, no connection has to be replaced.
    assert!(server.connections() <= 10, "{}", server.connections());
}

#[compio::test]
async fn oversized_reply_is_an_error() {
    let server = start();
    let executor = RedisExecutor::with_config(RedisConfig {
        max_response_bytes: 1000,
        ..Default::default()
    });
    let r = run(&executor, &server, &["LARGE", "1000"]).await;
    assert!(r.error.unwrap().to_string().contains("exceeds 1000 bytes"));
}

#[compio::test]
async fn each_target_gets_its_own_commands() {
    let servers = [start(), start()];
    let targets = servers.iter().map(|s| s.addr).collect();
    let mut generator = SimpleRedisGenerator::new(targets, "PING".into(), vec![]);
    let executor = RedisExecutor::new(TIMEOUT);
    for _ in 0..10 {
        let spec = generator.generate(&context()).unwrap();
        let r = executor.execute(&spec, &context()).await;
        assert!(r.error.is_none());
    }
    for server in &servers {
        assert_eq!((server.connections(), server.commands()), (1, 5));
    }
}

#[compio::test]
async fn connections_to_removed_targets_are_not_reused() {
    let (removed, kept) = (start(), start());
    let executor = RedisExecutor::new(TIMEOUT);
    for server in [&removed, &kept] {
        assert!(run(&executor, server, &["PING"]).await.error.is_none());
    }
    let targets = Targets::resolve(vec![kept.addr.to_string()], Protocol::Redis).unwrap();
    executor.update_targets(&targets);
    for server in [&removed, &kept] {
        assert!(run(&executor, server, &["PING"]).await.error.is_none());
    }
    assert_eq!((removed.connections(), kept.connections()), (2, 1));
}

#[compio::test]
async fn bodies_are_replies_as_they_are_on_the_wire() {
    let server = start();
    let keeping = RedisExecutor::with_config(RedisConfig {
        // Their replies belong to no request.
        password: Some("secret".into()),
        db: Some(3),
        keep_response_bodies: true,
        ..Default::default()
    });
    let long = format!("$100000\r\n{}\r\n", "x".repeat(100_000));
    for (command, args, reply, status) in [
        ("PING", vec![], "+PONG\r\n", 0),
        ("GET", vec!["none"], "$-1\r\n", 1),
        ("BLPOP", vec!["list", "1"], "*-1\r\n", 1),
        ("LARGE", vec!["100000"], &long, 0),
        ("SPLIT", vec![], "*2\r\n$5\r\nhello\r\n:42\r\n", 0),
        // Errors are replies as well.
        ("WHAT", vec![], "-ERR unknown command 'WHAT'\r\n", 2),
        ("EXEC", vec![], "*2\r\n+OK\r\n-WRONGTYPE bad value\r\n", 2),
    ] {
        let spec = RedisRequestSpec {
            target: server.addr,
            command: command.into(),
            args: args.into_iter().map(Into::into).collect(),
        };
        let r = keeping.execute(&spec, &context()).await;
        assert!(
            r.response_body.as_deref() == Some(reply.as_bytes()),
            "{command}"
        );
        assert_eq!(r.status, Some(status));
        assert_eq!(r.error.is_some(), status == 2);
        let r = RedisExecutor::new(TIMEOUT).execute(&spec, &context()).await;
        assert!(r.response_body.is_none());
    }
}

/// The worker is held up until all time is over. Then the connection is there, but
/// nobody would wait for the reply. A request that starts at that moment waits for the
/// connection, as there can only be one.
#[compio::test]
async fn a_connection_that_is_ready_too_late_is_left_to_the_next_command() {
    let timeout = Duration::from_millis(400);
    let ping: &[&str] = &["PING"];
    let (auth, slow, select): (&[_], &[_], &[_]) =
        (&["AUTH", "secret"], &["AUTH", "slow"], &["SELECT", "3"]);
    for (password, db, policy, held_up_in_auth, expected) in [
        (
            None,
            None,
            ConnectionPolicy::KeepAlive,
            false,
            vec![vec![ping]],
        ),
        (
            None,
            None,
            ConnectionPolicy::AlwaysNew,
            false,
            vec![vec![], vec![ping]],
        ),
        // It is prepared by the one that uses it.
        (
            Some("secret"),
            Some(3),
            ConnectionPolicy::KeepAlive,
            false,
            vec![vec![auth, select, ping]],
        ),
        // Once is enough.
        (
            Some("slow"),
            None,
            ConnectionPolicy::KeepAlive,
            true,
            vec![vec![slow, ping]],
        ),
        // The database was not selected, so it is not ready.
        (
            Some("slow"),
            Some(3),
            ConnectionPolicy::KeepAlive,
            true,
            vec![vec![slow, slow, select, ping]],
        ),
    ] {
        let server = start();
        let executor = RedisExecutor::with_config(RedisConfig {
            request_timeout: timeout,
            password: password.map(Into::into),
            db,
            max_connections: 1,
            policy,
            ..Default::default()
        });
        // It runs first whenever anything happens, and lets the kernel connect.
        let next = async {
            netanvil_net::take_turn().await;
            while held_up_in_auth && server.commands() == 0 {
                compio::time::sleep(Duration::from_millis(1)).await;
            }
            std::thread::sleep(timeout + Duration::from_millis(100));
            run(&executor, &server, ping).await
        };
        let (next, late) = futures::join!(next, run(&executor, &server, ping));
        let error = &late.error;
        assert!(
            matches!(error, Some(ExecutionError::Timeout)),
            "{expected:?}: {error:?}"
        );
        assert_eq!(late.bytes_sent, 0, "{expected:?}");
        assert!(next.error.is_none(), "{expected:?}: {:?}", next.error);
        assert_eq!(*server.log.lock().unwrap(), expected);
    }
}
