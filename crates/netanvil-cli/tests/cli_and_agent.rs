//! Runs the real binary: what its arguments put on the wire, compared with an
//! agent that gets the same test as a configuration, and how it reports a
//! distributed test.

use std::process::{Command, Output};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_test_servers::recording::{self, Recording};
use netanvil_types::{ConnectionConfig, ConnectionPolicy, HttpVersion, RateConfig, TestConfig};

/// Every test pins its timer thread to the same CPU at real-time priority, so
/// tests that ran at the same time would starve each other.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

fn start_agent() -> String {
    let server = AgentServer::new("127.0.0.1:0", 1, None).unwrap();
    let addr = server.local_addr().unwrap().to_string();
    std::thread::spawn(move || server.run());
    addr
}

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_netanvil-cli"))
        .args(args)
        // The log goes to the same place as the results.
        .env("RUST_LOG", "off")
        .output()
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
            .output()
            .unwrap();
        assert!(output.status.success());
        let log = String::from_utf8_lossy(&output.stdout);
        assert!(log.contains(&format!("scheduler={expected}")), "{log}");
    }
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
        assert!(output.status.success(), "{extra:?}: {stderr}");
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
        .output()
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
    args.extend(["--url", "tcp://no-such-host.invalid:80"]);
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

#[test]
fn lua_plugins_are_compiled_only_with_plugin_jit() {
    let _alone = alone();
    let server = recording::http();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("compute.lua");
    let script = format!(
        "local function step(x) return bit.band(x + 7, 1023) end
        function generate()
            local start, x = os.clock(), 0
            for i = 1, 1e6 do x = step(x) end
            return {{ url = 'http://{}/' .. math.ceil((os.clock() - start) * 1e6) }}
        end",
        server.addr
    );
    std::fs::write(&path, script).unwrap();
    let base = ["test", "--plugin", path.to_str().unwrap(), "--cores", "1"];
    let load = ["--rps", "10", "--duration", "1s"];
    let fastest = |extra: &[&str]| {
        let earlier = server.requests().len();
        let output = cli(&[&base[..], &load, extra].concat());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        let requests = server.requests();
        let micros = requests[earlier..].iter().map(|r| {
            let line = String::from_utf8_lossy(r);
            let path = line.split_whitespace().nth(1).unwrap();
            path[1..].parse::<u64>().unwrap()
        });
        micros.min().unwrap()
    };
    let (interpreted, compiled) = (fastest(&[]), fastest(&["--plugin-jit"]));
    assert!(
        compiled * 3 < interpreted,
        "{compiled} us, {interpreted} us"
    );

    // Compiled loops cannot be interrupted, but the test ends.
    std::fs::write(&path, "function generate() while true do end end").unwrap();
    let limits = ["--plugin-load-timeout", "1s", "--drain-timeout", "0s"];
    let endless = ["--output", "json", "--plugin-jit"];
    let output = cli(&[&base[..], &load, &limits, &endless].concat());
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("the result is incomplete"), "{stderr}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["stuck_threads"], 1, "{result}");

    let hybrid = ["--plugin-jit", "--plugin-type", "hybrid"];
    let output = cli(&[&base[..], &hybrid].concat());
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--plugin-jit only works"), "{stderr}");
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
    let script = "function generate() return { url = 'http://127.0.0.1:9/' } end";
    std::fs::write(&path, script).unwrap();
    let plugin = ["--plugin", path.to_str().unwrap()];
    let base = ["leader", "--workers", &agent, "--url", "http://127.0.0.1:9"];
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
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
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
    assert!(output.status.success());
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["abandoned_requests"], 7);
    assert!(result["in_flight_drops"].as_u64().unwrap() > 50, "{result}");

    args.pop();
    args.push("1e300s");
    let output = cli(&args);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid --drain-timeout"), "{stderr}");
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
