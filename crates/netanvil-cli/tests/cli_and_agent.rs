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

#[test]
fn a_silent_udp_server_shows_in_the_summary_and_in_json() {
    let _alone = alone();
    let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let url = format!("udp://{}", server.local_addr().unwrap());
    let args = "--payload ping --rps 100 --duration 500ms --drain-timeout 300ms --cores 1";
    let run = |output| {
        let mut all = vec!["test", "--url", &url, "--output", output];
        all.extend(args.split(' '));
        let output = cli(&all);
        assert!(output.status.success(), "{output:?}");
        output
    };
    let summary = String::from_utf8(run("text").stderr).unwrap();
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
    args.extend(["--duration", "12s", "--cores", "1", "--output", "json"]);
    let output = cli(&args);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(result["total_requests"].as_u64().unwrap() > 0, "{result}");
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
