//! Runs the real binary: what its arguments put on the wire, compared with an
//! agent that gets the same test as a configuration, and how it reports a
//! distributed test.

mod common;

use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use common::OutputInTime;
use netanvil_agent::AgentServer;
use netanvil_test_servers::recording::{self, Recording};
use netanvil_types::{
    ConnectionConfig, ConnectionPolicy, HttpVersion, ProtocolConfig, RateConfig, TestConfig,
    UdpMatching, UdpProtocolConfig,
};

/// Every test has a spinning timer thread at real-time priority. If there are few
/// CPUs, tests that ran at the same time would starve each other.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

fn start_agent() -> String {
    let server = AgentServer::new("127.0.0.1:0", 1, None, Default::default()).unwrap();
    let addr = server.local_addr().unwrap().to_string();
    std::thread::spawn(move || server.run());
    addr
}

/// The exit code if no request was answered.
const NOT_PASSED: Option<i32> = Some(3);

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_netanvil-cli"))
        .args(args)
        .env_remove("RUST_LOG")
        .env_remove("NETANVIL_REDIS_PASSWORD")
        .output_in_time()
        .unwrap()
}

/// Run a test on an agent and wait until it is over.
fn run_on_agent(agent: &str, config: &TestConfig) {
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap();
    let reply = client
        .post(format!("http://{agent}/test/start"))
        .json(config)
        .send()
        .unwrap();
    assert!(reply.status().is_success(), "{}", reply.text().unwrap());
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let info = client.get(format!("http://{agent}/info")).send().unwrap();
        let info: serde_json::Value = info.json().unwrap();
        if info["state"].as_str().unwrap().eq_ignore_ascii_case("idle") {
            return;
        }
        assert!(Instant::now() < deadline, "the agent does not finish");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// What a server can tell about the options of a test.
#[derive(Debug, PartialEq)]
struct Observed {
    requests: Vec<String>,
    /// Requests share connections.
    reuses_connections: bool,
}

fn observe(server: &Recording) -> Observed {
    let requests = server.requests().len();
    assert!(requests > 10, "only {requests} requests");
    Observed {
        requests: server.distinct(),
        reuses_connections: server.connections() * 2 < requests,
    }
}

/// A server can only see the schedule in its timing, which depends on the
/// machine, so this looks at what the test was prepared with.
#[test]
fn the_scheduler_argument_reaches_the_test() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    for (scheduler, expected) in [("constant", "ConstantRate"), ("poisson", "Poisson")] {
        let output = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"))
            .args(["test", "--url", &url, "--duration", "100ms", "--cores", "1"])
            .args(["--scheduler", scheduler])
            .env("RUST_LOG", "netanvil_runner=debug")
            .env("NO_COLOR", "1")
            .output_in_time()
            .unwrap();
        assert!(output.status.success());
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(log.contains(&format!("scheduler={expected}")), "{log}");
    }
}

#[test]
fn a_silent_udp_server_shows_in_the_summary_and_in_json() {
    let _alone = alone();
    let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let url = format!("udp://{}", server.local_addr().unwrap());
    let args = "--payload ping --rps 100 --duration 500ms --drain-timeout 300ms --cores 1";
    let run_as = |command: &[&str], output| {
        let mut all = command.to_vec();
        all.extend(["--url", &url, "--output", output]);
        all.extend(args.split(' '));
        let output = cli(&all);
        assert_eq!(output.status.code(), NOT_PASSED, "{output:?}");
        output
    };
    let run = |output| run_as(&["test"], output);
    let summary = String::from_utf8(run("text").stdout).unwrap();
    for expected in [
        "Abandoned:             50",
        "Packet loss:         100.00% (50 of 50 datagrams got no reply)",
    ] {
        assert!(summary.contains(expected), "no {expected:?} in {summary}");
    }
    let json: serde_json::Value = serde_json::from_slice(&run("json").stdout).unwrap();
    assert_eq!(json["packets_lost"], 50);
    assert_eq!(json["packets_received"], 0);
    assert_eq!(json["abandoned_requests"], 50);

    let agent = start_agent();
    let leader = run_as(&["leader", "--workers", &agent], "text");
    let summary = String::from_utf8(leader.stdout).unwrap();
    let expected = "Packet loss:    100.00% (50 of 50 datagrams got no reply)";
    assert!(summary.contains(expected), "no {expected:?} in {summary}");
}

/// The datagrams a server received, by sender.
type Datagrams = Mutex<HashMap<SocketAddr, Vec<Vec<u8>>>>;

fn silent_udp_server() -> (String, Arc<Datagrams>) {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap().to_string();
    let seen = Arc::new(Datagrams::default());
    let log = seen.clone();
    std::thread::spawn(move || {
        let mut buf = [0; 2048];
        while let Ok((n, peer)) = socket.recv_from(&mut buf) {
            let mut log = log.lock().unwrap();
            log.entry(peer).or_default().push(buf[..n].to_vec());
        }
    });
    (addr, seen)
}

/// A quarter of the replies get lost. In the last case, sending would stop after
/// 8 seconds if all of these requests stayed in flight until they time out. With
/// the default timeout they never reach the limit, so the other cases only show
/// that such losses are counted, in both ways of matching.
#[test]
fn moderate_loss_does_not_stop_a_udp_test() {
    let _alone = alone();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let url = format!("udp://{}", socket.local_addr().unwrap());
    let answered = Arc::new(AtomicUsize::new(0));
    let count = answered.clone();
    std::thread::spawn(move || {
        let mut buf = [0; 2048];
        for index in 1.. {
            let (n, peer) = socket.recv_from(&mut buf).unwrap();
            if index % 4 != 0 {
                socket.send_to(&buf[..n], peer).unwrap();
                count.fetch_add(1, SeqCst);
            }
        }
    });
    let raw: &[&str] = &[];
    let sequenced: &[&str] = &["--udp-matching", "sequenced"];
    // Only the last case has requests that give up early.
    let long: &[&str] = &["--timeout", "60s", "--max-in-flight", "2000"];
    for (args, exact) in [(raw, true), (sequenced, true), (long, false)] {
        answered.store(0, SeqCst);
        let mut all = vec!["test", "--url", &url, "--payload", "ping", "--cores", "1"];
        all.extend(["--rps", "1000", "--duration", "15s", "--output", "json"]);
        all.extend(args);
        let output = cli(&all);
        assert!(output.status.success(), "{output:?}");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let saturation = &json["saturation"];
        assert_eq!(saturation["in_flight_drops"], 0, "{args:?}: {json}");
        // On a busy machine, the client may be too slow to send everything. That
        // has nothing to do with lost replies, and is counted separately.
        let too_slow = saturation["backpressure_drops"].as_u64().unwrap();
        let sent = json["packets_sent"].as_u64().unwrap();
        assert_eq!(sent + too_slow, 15_000, "{args:?}: {json}");
        // Some may have been lost on the way to the server, and it knows. On the
        // way back, it does not.
        let lost = 1.0 - answered.load(SeqCst) as f64 / sent as f64;
        let (min, max) = (&json["packet_loss"]["min"], &json["packet_loss"]["max"]);
        let (min, max) = (min.as_f64().unwrap(), max.as_f64().unwrap());
        assert!(
            min <= lost + 0.01 && lost <= max + 1e-9,
            "{args:?}: {lost}, {json}"
        );
        assert_eq!(min == max, exact, "{args:?}: {json}");
        assert_eq!(json["packets_given_up"] == 0, exact, "{args:?}: {json}");
    }
}

#[test]
fn udp_options_reach_the_executor_directly_and_on_agents() {
    let _alone = alone();
    let agent = start_agent();
    let options = |matching, max_sockets| UdpProtocolConfig {
        payload: b"ping".to_vec(),
        matching,
        max_sockets,
        ..Default::default()
    };
    let raw: &[&str] = &["--udp-max-sockets", "3", "--udp-loss-timeout", "300ms"];
    let sequenced: &[&str] = &["--udp-matching", "sequenced"];
    for (args, options, sockets, prefix) in [
        // Plus those that one socket is given up for every 300 ms to see
        // whether the server is still silent: three or four in one second.
        (
            raw,
            UdpProtocolConfig {
                loss_timeout: Duration::from_millis(300),
                ..options(UdpMatching::Raw, Some(3))
            },
            5..=7,
            0,
        ),
        (sequenced, options(UdpMatching::Sequenced, None), 1..=1, 8),
    ] {
        let check = |seen: &Datagrams| {
            let seen = seen.lock().unwrap();
            assert!(sockets.contains(&seen.len()), "{args:?}: {}", seen.len());
            for datagram in seen.values().flatten() {
                assert_eq!(&datagram[prefix..], b"ping", "{args:?}");
            }
        };
        for command in [&["test"][..], &["leader", "--workers", &agent]] {
            let (addr, seen) = silent_udp_server();
            let url = format!("udp://{addr}");
            let mut all = command.to_vec();
            all.extend(["--url", &url, "--payload", "ping", "--rps", "100"]);
            all.extend(["--duration", "1s", "--drain-timeout", "0s", "--cores", "1"]);
            all.extend(args);
            let output = cli(&all);
            assert_eq!(output.status.code(), NOT_PASSED, "{output:?}");
            check(&seen);
        }

        let (addr, seen) = silent_udp_server();
        run_on_agent(
            &agent,
            &TestConfig {
                targets: vec![addr],
                rate: RateConfig::Static { rps: 100.0 },
                duration: Duration::from_secs(1),
                drain_timeout: Some(Duration::ZERO),
                num_cores: 1,
                protocol: Some(ProtocolConfig::Udp(options)),
                ..Default::default()
            },
        );
        check(&seen);
    }
}

/// Accepts connections and never answers. Counts the connections.
fn silent_tcp_servers(count: usize) -> (Vec<String>, Arc<AtomicUsize>) {
    let accepted = Arc::new(AtomicUsize::new(0));
    let urls = (0..count).map(|_| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("tcp://{}", listener.local_addr().unwrap());
        let accepted = accepted.clone();
        std::thread::spawn(move || {
            let mut open = Vec::new();
            for stream in listener.incoming() {
                open.push(stream.unwrap());
                accepted.fetch_add(1, SeqCst);
            }
        });
        url
    });
    (urls.collect(), accepted)
}

/// Run a test after `ulimit`, against a server that does not answer.
fn cli_with_limit(ulimit: &str, args: &[&str]) {
    let output = Command::new("sh")
        .args(["-c", &format!("ulimit {ulimit} && exec \"$0\" \"$@\"")])
        .arg(env!("CARGO_BIN_EXE_netanvil-cli"))
        .args(args)
        .env("RUST_LOG", "off")
        .output_in_time()
        .unwrap();
    assert_eq!(output.status.code(), NOT_PASSED, "{output:?}");
}

#[test]
fn connections_are_limited_to_a_share_of_the_open_files() {
    let _alone = alone();
    let load = "--payload ping --rps 1000 --duration 900ms --drain-timeout 200ms";

    // Half of 256 for two cores together, however many targets there are.
    let (urls, accepted) = silent_tcp_servers(20);
    let mut args = vec!["test", "--cores", "2"];
    args.extend(load.split(' '));
    for url in &urls {
        args.extend(["--url", url]);
    }
    cli_with_limit("-n 256", &args);
    assert_eq!(accepted.load(SeqCst), 128);

    let (addr, seen) = silent_udp_server();
    let url = format!("udp://{addr}");
    let mut args = vec!["test", "--cores", "2", "--url", &url];
    args.extend(load.split(' '));
    cli_with_limit("-n 256", &args);
    assert_eq!(seen.lock().unwrap().len(), 128);
}

#[test]
fn the_soft_limit_on_open_files_is_raised() {
    let _alone = alone();
    let (urls, accepted) = silent_tcp_servers(1);
    let mut args = vec!["test", "--cores", "1", "--url", &urls[0]];
    let load = "--payload ping --rps 1000 --duration 500ms --drain-timeout 200ms";
    args.extend(load.split(' '));
    cli_with_limit("-S -n 100", &args);
    // The limit per target, not the 50 that half of the soft limit allows.
    assert_eq!(accepted.load(SeqCst), 100);
}

/// Every case gives the arguments, the same thing as a configuration, and the
/// difference it must make.
#[test]
fn arguments_mean_the_same_as_the_configuration_of_an_agent() {
    let _alone = alone();
    let agent = start_agent();
    let plain = || Observed {
        requests: vec!["GET /p HTTP/1.1\ncontent-length: 0".into()],
        reuses_connections: true,
    };
    let one_request_per_connection = || Observed {
        requests: vec!["GET /p HTTP/1.1\nconnection: close\ncontent-length: 0".into()],
        reuses_connections: false,
    };
    let with_policy = |connection_policy| TestConfig {
        connections: ConnectionConfig {
            connection_policy,
            ..Default::default()
        },
        ..Default::default()
    };
    let cases: Vec<(&[&str], TestConfig, Observed)> = vec![
        (&[], TestConfig::default(), plain()),
        (
            &["--method", "PUT", "-H", "X-One: 1", "-H", "X-Two: a: b"],
            TestConfig {
                method: "PUT".into(),
                headers: vec![
                    ("X-One".into(), "1".into()),
                    ("X-Two".into(), "a: b".into()),
                ],
                ..Default::default()
            },
            Observed {
                requests: vec!["PUT /p HTTP/1.1\ncontent-length: 0\nx-one: 1\nx-two: a: b".into()],
                ..plain()
            },
        ),
        (
            &["--connection-policy", "always-new"],
            with_policy(ConnectionPolicy::AlwaysNew),
            one_request_per_connection(),
        ),
        (
            &["--connection-policy", "mixed", "--persistent-ratio", "0"],
            with_policy(ConnectionPolicy::Mixed {
                persistent_ratio: 0.0,
                connection_lifetime: None,
            }),
            one_request_per_connection(),
        ),
        (
            &["--connection-policy", "no-reuse"],
            with_policy(ConnectionPolicy::NoReuse),
            Observed {
                reuses_connections: false,
                ..plain()
            },
        ),
        (
            &["--http-version", "2c"],
            TestConfig {
                http_version: HttpVersion::Http2c,
                ..Default::default()
            },
            Observed {
                // The connection preface, which an HTTP/1.1 server reads as
                // two requests.
                requests: vec!["PRI * HTTP/2.0".into(), "SM".into()],
                reuses_connections: false,
            },
        ),
    ];
    for (extra, config, expected) in cases {
        let by_cli = recording::http_with_headers();
        let url = format!("http://{}/p", by_cli.addr);
        let mut args = vec!["test", "--url", &url, "--rps", "20", "--duration", "2s"];
        args.extend(["--cores", "1"]);
        args.extend(extra);
        let output = cli(&args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        // The server does not speak HTTP/2, so no request succeeds.
        let code = if extra.contains(&"2c") { 3 } else { 0 };
        assert_eq!(output.status.code(), Some(code), "{extra:?}: {stderr}");
        let by_cli = observe(&by_cli);

        let by_agent = recording::http_with_headers();
        let config = TestConfig {
            targets: vec![format!("http://{}/p", by_agent.addr)],
            rate: RateConfig::Static { rps: 20.0 },
            duration: Duration::from_secs(2),
            num_cores: 1,
            ..config
        };
        run_on_agent(&agent, &config);

        assert_eq!(by_cli, expected, "{extra:?}");
        assert_eq!(observe(&by_agent), by_cli, "{extra:?}");
    }
}

#[test]
fn a_distributed_test_can_begin_with_a_pause() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let workers = format!("{},{}", start_agent(), start_agent());
    let mut args = vec!["leader", "--workers", &workers, "--url", &url];
    args.extend(["--rate-mode", "step", "--steps", "0s:0,2s:40"]);
    args.extend(["--duration", "7s", "--cores", "1", "--output", "json"]);
    let output = cli(&args);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(result["total_requests"].as_u64().unwrap() > 0, "{result}");
    assert!(!server.requests().is_empty());
}

/// It is there for the outside world, and agents are not.
#[test]
fn the_leader_does_not_look_for_agents_behind_a_proxy() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let worker = start_agent();
    let output = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"))
        .args(["leader", "--workers", &worker, "--url", &url])
        .args(["--rps", "20", "--duration", "1s", "--cores", "1"])
        .env("http_proxy", "http://127.0.0.1:1")
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env_remove("no_proxy")
        .env_remove("NO_PROXY")
        .output_in_time()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!server.requests().is_empty());
}

#[test]
fn a_distributed_test_that_agents_reject_fails_the_command() {
    let _alone = alone();
    let workers = format!("{},{}", start_agent(), start_agent());
    let mut args = vec!["leader", "--workers", &workers, "--duration", "5s"];
    args.extend(["--url", "tcp://no-such-host.invalid:80", "--payload", "x"]);
    let output = cli(&args);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("2 of 2 agents"), "{stderr}");
    assert!(stderr.contains("no-such-host.invalid"), "{stderr}");
}

/// The same options work for all kinds of plugins, here and on agents.
#[test]
fn plugin_limits_come_from_the_command_line() {
    let _alone = alone();
    let server = recording::http();
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, script: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, script).unwrap();
        path.to_str().unwrap().to_string()
    };
    let endless = file("endless.lua", "while true do end");
    let memory = file("memory.lua", "s = string.rep('x', 20 * 2^20)");
    let rhai = file("endless.rhai", "fn generate(ctx) {} loop {}");
    let url = format!("http://{}/", server.addr);
    let agent = start_agent();

    let fails = |args: &[&str], expected: &str| {
        let output = cli(args);
        assert!(!output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
    };
    let limit = ["--plugin-load-timeout", "150ms"];
    let on_agent = ["leader", "--workers", &agent, "--url", &url];
    let base = ["test", "--url", &url, "--cores", "1"];
    fails(
        &[&base[..], &limit, &["--plugin", &endless]].concat(),
        "150ms",
    );
    let hybrid = ["--plugin", &endless, "--plugin-type", "hybrid"];
    fails(&[&base[..], &limit, &hybrid].concat(), "150ms");
    fails(
        &[&on_agent[..], &limit, &["--plugin", &endless]].concat(),
        "150ms",
    );
    // Recognized by the name.
    fails(&[&base[..], &limit, &["--plugin", &rhai]].concat(), "150ms");
    fails(
        &[&on_agent[..], &limit, &["--plugin", &rhai]].concat(),
        "150ms",
    );
    let small = ["--plugin", &memory, "--plugin-memory", "16"];
    fails(&[&base[..], &small].concat(), "not enough memory");
    let invalid = ["--plugin", &memory, "--plugin-memory", "1"];
    fails(&[&base[..], &invalid].concat(), "memory_mb");

    // Without --url, the plugin has to know where to send its requests.
    let script = format!(
        "local s, n = string.rep('x', 20 * 2^20), 0
        function generate()
            n = n + 1
            while n % 2 == 0 do end
            return {{ method = 'GET', url = '{url}' }}
        end"
    );
    let generator = file("generator.lua", &script);
    let mut args = vec!["test", "--plugin", &generator, "--plugin-call-timeout"];
    args.extend(["20ms", "--rps", "10", "--duration", "1s", "--cores", "1"]);
    args.extend(["--output", "json"]);
    let output = cli(&args);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let count = |name: &str| result[name].as_u64().unwrap();
    assert!(count("generator_errors") >= 3, "{result}");
    assert_eq!(count("total_requests"), server.requests().len() as u64);
    assert!(count("total_requests") >= 3, "{result}");
}

/// Kills the process when the test is over, however it ends.
struct Child(std::process::Child);

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_agent_command_sets_the_largest_limits_for_plugins() {
    let _alone = alone();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let agent = port.local_addr().unwrap().to_string();
    drop(port);
    let command = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"))
        .args(["agent", "--listen", &agent, "--cores", "1"])
        .args(["--max-plugin-memory", "50"])
        .args(["--max-plugin-load-timeout", "3s"])
        .args(["--max-plugin-call-timeout", "300ms"])
        .env("RUST_LOG", "off")
        .spawn();
    let _child = Child(command.unwrap());
    let deadline = Instant::now() + Duration::from_secs(60);
    while std::net::TcpStream::connect(&agent).is_err() {
        assert!(Instant::now() < deadline, "the agent does not start");
        std::thread::sleep(Duration::from_millis(20));
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.lua");
    let server = netanvil_test_servers::recording::http();
    let url = format!("http://{}/", server.addr);
    let script = format!("function generate() return {{ url = '{url}' }} end");
    std::fs::write(&path, script).unwrap();
    let plugin = ["--plugin", path.to_str().unwrap()];
    let base = ["leader", "--workers", &agent, "--url", &url];
    let within = [
        ["--plugin-memory", "50"],
        ["--plugin-load-timeout", "3s"],
        ["--plugin-call-timeout", "300ms"],
    ];
    for (changed, value, expected) in [
        (0, "51", "50 MiB"),
        (1, "4s", "3000 ms"),
        (2, "301ms", "300 ms"),
    ] {
        let mut limits = within;
        limits[changed][1] = value;
        let output = cli(&[&base[..], &plugin, limits.as_flattened()].concat());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(stderr.contains(expected), "{stderr}");
    }
    let short = ["--duration", "1s"];
    let output = cli(&[&base[..], &plugin, within.as_flattened(), &short].concat());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
}

/// Nothing arrives at the target, but the agents know why.
#[test]
fn a_distributed_test_that_fails_on_the_agents_prints_its_result_and_fails() {
    let _alone = alone();
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("broken.lua");
    std::fs::write(&plugin, "function generate(ctx) error('no idea') end").unwrap();
    let server = recording::http();
    let (url, worker) = (format!("http://{}/", server.addr), start_agent());
    let mut args = vec!["leader", "--workers", &worker, "--url", &url];
    args.extend(["--plugin", plugin.to_str().unwrap(), "--duration", "2s"]);
    args.extend(["--cores", "1", "--output", "json"]);
    let output = cli(&args);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no request was sent"), "{stderr}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        result["generator_errors"].as_u64().unwrap() > 50,
        "{result}"
    );
    assert_eq!(result["nodes"][0]["status"], "failed");
}

/// A target that never answers shows both limits.
#[test]
fn drain_and_in_flight_limits_reach_the_agents() {
    let _alone = alone();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || listener.incoming().collect::<Vec<_>>());
    let worker = start_agent();
    let mut args = vec!["leader", "--workers", &worker, "--url", &url];
    args.extend(["--duration", "2s", "--cores", "1", "--output", "json"]);
    args.extend(["--max-in-flight", "7", "--drain-timeout", "1s"]);
    let started = Instant::now();
    let output = cli(&args);
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "drained too long"
    );
    // No request succeeded.
    assert_eq!(output.status.code(), Some(3));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["abandoned_requests"], 7);
    assert!(result["in_flight_drops"].as_u64().unwrap() > 50, "{result}");

    args.pop();
    args.push("1e300s");
    let output = cli(&args);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("'--drain-timeout"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn a_private_key_is_only_sent_unencrypted_on_request() {
    let _alone = alone();
    let dir = tempfile::tempdir().unwrap();
    let pem = |name: &str| {
        let path = dir.path().join(name);
        let text = format!("-----BEGIN {name}-----\nc2VjcmV0\n-----END {name}-----\n");
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let (cert, key) = (pem("CERTIFICATE"), pem("PRIVATE KEY"));
    let run = |worker: &str, more: &[&str]| {
        let mut args = vec!["leader", "--workers", worker, "--duration", "1s"];
        args.extend(["--url", "https://127.0.0.1:9/"]);
        args.extend(["--target-cert", &cert, "--target-key", &key]);
        args.extend(more);
        let output = cli(&args);
        assert!(!output.status.success());
        String::from_utf8_lossy(&output.stderr).into_owned()
    };

    let agent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    agent.set_nonblocking(true).unwrap();
    let addr = agent.local_addr().unwrap().to_string();
    // A token does not encrypt anything.
    let token = dir.path().join("token");
    std::fs::write(&token, "example-for-agents").unwrap();
    let token = ["--agent-token-file", token.to_str().unwrap()];
    for more in [&[][..], &token] {
        let stderr = run(&addr, more);
        for expected in ["unencrypted", "--tls-key", "--allow-unencrypted-target-key"] {
            assert!(stderr.contains(expected), "{stderr}");
        }
        assert!(agent.accept().is_err(), "the agent was contacted");
    }
    // Not all that encryption needs.
    let stderr = run(&addr, &["--tls-ca", &cert]);
    assert!(stderr.contains("--tls-key"), "{stderr}");
    assert!(agent.accept().is_err(), "the agent was contacted");

    // The agent gets it and finds that it is no real key.
    let stderr = run(&start_agent(), &["--allow-unencrypted-target-key"]);
    assert!(stderr.contains("TLS settings for the target"), "{stderr}");
    assert!(!stderr.contains("c2VjcmV0"), "{stderr}");
}
