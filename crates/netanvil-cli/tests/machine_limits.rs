//! What users of the real binary learn about the limits of a machine, whether it
//! is their own or that of an agent. The limit on open files is one that a test
//! can choose for a process.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use netanvil_test_servers::recording;
use netanvil_types::{ConnectionConfig, ConnectionPolicy, RateConfig, TestConfig};
use serde_json::Value;

/// Every test has a spinning timer thread at real-time priority. If there are few
/// CPUs, tests that ran at the same time would starve each other.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// The binary, in a process that may only have this many open files. The shell
/// can redirect its output.
fn limited(files: u32, redirect: &str, log: &str, args: &[&str]) -> Command {
    let mut command = Command::new("sh");
    command
        .args(["-c", &format!("ulimit -n $0 && exec \"$@\" {redirect}")])
        .arg(files.to_string())
        .arg(env!("CARGO_BIN_EXE_netanvil-cli"))
        .args(args)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", log)
        .stdin(Stdio::null());
    command
}

/// Whether it succeeds, and all that it says in this order.
fn run(files: u32, log: &str, args: &[&str]) -> (bool, String) {
    let output = limited(files, "2>&1", log, args).output().unwrap();
    let said = String::from_utf8(output.stdout).unwrap();
    (output.status.success(), said)
}

/// The result for another program to read.
fn json(files: u32, args: &[&str]) -> Value {
    let args = [args, &["--output", "json"]].concat();
    let output = limited(files, "", "off", &args).output().unwrap();
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"))
}

struct Agent {
    process: Child,
    addr: String,
}

impl Agent {
    /// With one core, unless a test asks for more.
    fn start(files: u32) -> Self {
        let args = ["agent", "--listen", "127.0.0.1:0", "--cores", "1"];
        let mut command = limited(files, "2>&1", "info", &args);
        let mut process = command.stdout(Stdio::piped()).spawn().unwrap();
        let log = BufReader::new(process.stdout.take().unwrap());
        let mut lines = log.lines().map_while(Result::ok);
        let line = lines.find(|line| line.contains("agent listening"));
        let line = line.expect("the agent does not listen");
        let addr = line.split("addr=").nth(1).unwrap();
        let addr = addr.split_whitespace().next().unwrap().to_owned();
        std::thread::spawn(move || lines.for_each(drop));
        Self { process, addr }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// 200 connections that all stay open.
const ABANDON: &str = "--connection-policy no-reuse --rps 200 --duration 1s --drain-timeout 1s";
const ABOUT_ABANDONED: &str = "the policy no-reuse keeps the connection of every request open";

#[test]
fn a_test_without_files_for_connections_is_refused() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let args = |cores| {
        let load = ["--rps", "20", "--duration", "500ms"];
        [&["test", "--url", &url, "--cores", cores][..], &load].concat()
    };
    let (succeeded, said) = run(16, "off", &args("8"));
    assert!(!succeeded);
    for part in [
        "may have 16 open files",
        "8 workers need 2 each",
        "LimitNOFILE",
    ] {
        assert!(said.contains(part), "{said}");
    }
    assert_eq!(server.connections(), 0);
    // One of the remedies.
    assert!(said.contains("fewer workers (--cores)"), "{said}");
    let (succeeded, said) = run(16, "off", &args("1"));
    assert!(succeeded, "{said}");
    assert!(server.connections() > 0);
}

#[test]
fn a_warning_is_part_of_the_result() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let mut args = vec!["test", "--url", &url, "--cores", "1"];
    args.extend(ABANDON.split(' '));

    let (_, said) = run(100, "off", &args);
    let in_the_result = format!("Warning: {ABOUT_ABANDONED}");
    assert_eq!(said.matches(ABOUT_ABANDONED).count(), 1, "{said}");
    assert!(said.contains(&in_the_result), "{said}");
    // And before the test, in the log.
    let (_, said) = run(100, "warn", &args);
    assert_eq!(said.matches(ABOUT_ABANDONED).count(), 2, "{said}");
    let logged = said.find(ABOUT_ABANDONED).unwrap();
    assert!(logged < said.find(&in_the_result).unwrap(), "{said}");

    let result = json(100, &args);
    let warnings = result["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{result}");
    assert!(warnings[0].as_str().unwrap().contains(ABOUT_ABANDONED));
    // Nothing to say: no field.
    assert_eq!(json(2_000, &args).get("warnings"), None);
}

#[test]
fn a_leader_passes_on_what_an_agent_says_about_its_machine() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    // Ten per second for up to 30 s each. The rate is not in the configuration
    // that the agent gets.
    let load = ["--rps", "10", "--duration", "1s", "--max-connections"];
    let args = |workers| {
        let test = ["leader", "--workers", workers, "--url", &url];
        [&test[..], &load, &["5000"]].concat()
    };
    let agent = Agent::start(100);
    let expected = "the test may have 300 connections";
    let result = json(2_000, &args(&agent.addr));
    let warnings = result["nodes"][0]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{result}");
    assert!(warnings[0].as_str().unwrap().contains(expected), "{result}");

    let (succeeded, said) = run(2_000, "warn", &args(&agent.addr));
    assert!(succeeded, "{said}");
    assert_eq!(said.matches(expected).count(), 2, "{said}");
    assert!(said.contains(&format!("warning: {expected}")), "{said}");

    // Half of it each, which is still too much for one of them.
    let other = Agent::start(2_000);
    let result = json(2_000, &args(&format!("{},{}", agent.addr, other.addr)));
    let nodes = result["nodes"].as_array().unwrap().iter();
    let warnings: Vec<_> = nodes.filter_map(|n| n["warnings"][0].as_str()).collect();
    assert_eq!(warnings.len(), 1, "{result}");
    assert!(warnings[0].contains("may have 150 connections"), "{result}");
}

#[test]
fn a_leader_says_why_an_agent_refuses_a_test() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let agent = Agent::start(40);
    let mut args = vec!["leader", "--workers", &agent.addr, "--url", &url];
    args.extend(["--rps", "20", "--duration", "1s"]);
    let (succeeded, said) = run(2_000, "off", &args);
    assert!(succeeded, "{said}");
    let served = server.connections();
    args.extend(["--cores", "20"]);
    let (succeeded, said) = run(2_000, "off", &args);
    assert!(!succeeded);
    for part in ["1 of 1 agents", &agent.addr, "may have 40 open files"] {
        assert!(said.contains(part), "{said}");
    }
    assert_eq!(server.connections(), served);
}

#[test]
fn an_agent_tells_whoever_starts_a_test_by_hand() {
    let _alone = alone();
    let server = recording::http();
    let agent = Agent::start(100);
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap();
    let start = |workers| {
        let config = TestConfig {
            targets: vec![format!("http://{}/", server.addr)],
            duration: Duration::from_secs(1),
            drain_timeout: Some(Duration::from_secs(1)),
            rate: RateConfig::Static { rps: 200.0 },
            num_cores: workers,
            connections: ConnectionConfig {
                connection_policy: ConnectionPolicy::NoReuse,
                ..Default::default()
            },
            ..Default::default()
        };
        let url = format!("http://{}/test/start", agent.addr);
        let answer = client.post(url).json(&config).send().unwrap();
        (answer.status().as_u16(), answer.text().unwrap())
    };
    let (status, answer) = start(50);
    assert_eq!(status, 400, "{answer}");
    assert!(answer.contains("may have 100 open files"), "{answer}");

    let (status, answer) = start(1);
    assert_eq!(status, 200, "{answer}");
    let deadline = Instant::now() + Duration::from_secs(60);
    let result: Value = loop {
        let url = format!("http://{}/test/result", agent.addr);
        let answer = client.get(url).send().unwrap();
        if answer.status().is_success() {
            break answer.json().unwrap();
        }
        assert!(Instant::now() < deadline, "the test does not end");
        std::thread::sleep(Duration::from_millis(50));
    };
    let warning = result["warnings"][0].as_str().unwrap();
    assert!(warning.contains(ABOUT_ABANDONED), "{result}");
}
