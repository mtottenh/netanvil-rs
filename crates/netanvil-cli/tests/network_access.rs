//! Runs the real binary: where its services listen, and whom they let in.

mod common;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::OutputInTime;
use netanvil_proto::cluster::{PrepareRequest, TestRef, PROTOCOL_VERSION};
use netanvil_serve::Kind;
use netanvil_test_servers::recording;
use netanvil_types::config::TlsClientConfig;
use netanvil_types::{EventLogOutput, TestConfig, TlsConfig};
use serde_json::{json, Value};

const EXAMPLE: &str = "example-for-control-only";
const METRICS: &str = "example-for-metrics-only";

fn command(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"));
    command
        .args(args)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "debug,wasmtime=off,cranelift=off")
        .env_remove("NETANVIL_AGENT_TOKEN")
        .env_remove("NETANVIL_API_TOKEN")
        .env_remove("NETANVIL_METRICS_TOKEN");
    command
}

/// A process that is stopped at the end of the test.
struct Running {
    process: Child,
    log: Arc<Mutex<String>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Running {
    fn start(command: &mut Command) -> Self {
        let mut process = command
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        let (output, copy) = (process.stderr.take().unwrap(), log.clone());
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                *copy.lock().unwrap() += &(line + "\n");
            }
        });
        Self { process, log }
    }

    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    /// Where a service listens, once the log says so.
    fn addr(&self, service: &str) -> String {
        let started = Instant::now();
        loop {
            let log = self.log();
            let line = log
                .lines()
                .find(|l| l.contains(&format!("{service} listening")));
            if let Some(line) = line {
                let addr = line.split("addr=").nth(1).unwrap();
                return addr.split_whitespace().next().unwrap().into();
            }
            assert!(started.elapsed() < Duration::from_secs(30), "{log}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Run a command that has to fail, and return what it says.
fn failure(args: &[&str]) -> String {
    let mut process = command(args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The log goes there as well, and would fill the pipe.
    let mut stderr = process.stderr.take().unwrap();
    let said = std::thread::spawn(move || {
        let mut said = String::new();
        stderr.read_to_string(&mut said).unwrap();
        said
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = process.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > Duration::from_secs(30) {
            process.kill().unwrap();
            panic!("{args:?} keeps running");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success(), "{args:?} succeeded");
    said.join().unwrap()
}

fn client() -> reqwest::blocking::Client {
    let builder = reqwest::blocking::Client::builder().no_proxy();
    builder.timeout(Duration::from_secs(30)).build().unwrap()
}

/// The status of a GET, by way of loopback.
fn get(addr: &str, path: &str, token: Option<&str>) -> u16 {
    let port = addr.rsplit(':').next().unwrap();
    let mut request = client().get(format!("http://127.0.0.1:{port}{path}"));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    request.send().unwrap().status().as_u16()
}

fn post(addr: &str, path: &str, token: &str, body: &impl serde::Serialize) -> (u16, Value) {
    let url = format!("http://{}{path}", addr.replace("0.0.0.0", "127.0.0.1"));
    let request = client().post(url).bearer_auth(token).json(body);
    let answer = request.send().unwrap();
    (answer.status().as_u16(), answer.json().unwrap())
}

fn file(dir: &Path, name: &str, content: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    path.to_str().unwrap().into()
}

/// Arguments of a leader daemon that has no agents.
fn daemon<'a>(results: &'a str, listen: &'a str, more: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["leader-server", "--workers", "127.0.0.1:1"];
    args.extend(["--results-dir", results, "--listen", listen]);
    args.extend(more);
    args
}

fn submission() -> Value {
    json!({
        "targets": ["http://127.0.0.1:1/"],
        "duration": "1s",
        "rate": {"type": "Static", "rps": 1.0},
    })
}

#[test]
fn services_without_credentials_are_only_for_this_machine() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().to_str().unwrap();
    let agent = Running::start(&mut command(&["agent", "--listen", "0", "--cores", "1"]));
    let leader = Running::start(&mut command(&daemon(results, "0", &[])));
    let target = recording::http();
    let url = format!("http://{}/", target.addr);
    let args = [
        "test",
        "--url",
        &url,
        "--duration",
        "60s",
        "--rps",
        "1",
        "--cores",
        "1",
    ];
    let test = Running::start(command(&args).args(["--api-port", "0"]));
    for (service, name, path) in [
        (&agent, "agent", "/info"),
        (&leader, "leader API", "/tests"),
        (&test, "control API", "/status"),
    ] {
        let addr = service.addr(name);
        assert!(addr.starts_with("127.0.0.1:"), "{name}: {addr}");
        assert_eq!(get(&addr, path, None), 200, "{name}");
    }
    // Those who expected more are told.
    for (service, flag) in [
        (&agent, "--agent-token-file"),
        (&leader, "--api-token-file"),
    ] {
        let log = service.log();
        assert!(log.contains("WARN") && log.contains(flag), "{log}");
    }
}

/// The nice values of the threads of a process, by their names.
#[cfg(target_os = "linux")]
fn nice_values(process: &Running) -> BTreeMap<String, i32> {
    let tasks = std::fs::read_dir(format!("/proc/{}/task", process.process.id())).unwrap();
    let stats =
        tasks.filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("stat")).ok());
    let values = stats.map(|stat| {
        let (name, fields) = stat.rsplit_once(") ").unwrap();
        let name = name.split_once('(').unwrap().1.to_string();
        (name, fields.split(' ').nth(16).unwrap().parse().unwrap())
    });
    values.collect()
}

/// They have to answer and to stop a test however busy the machine is.
#[test]
#[cfg(target_os = "linux")]
fn threads_that_control_a_test_have_more_priority_than_workers() {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let rights = status.lines().find_map(|l| l.strip_prefix("CapEff:"));
    const CAP_SYS_NICE: u64 = 1 << 23;
    if u64::from_str_radix(rights.unwrap().trim(), 16).unwrap() & CAP_SYS_NICE == 0 {
        eprintln!("no right to raise the priority, not tested");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().to_str().unwrap();
    let agent = Running::start(&mut command(&["agent", "--listen", "0", "--cores", "1"]));
    let daemon = Running::start(&mut command(&daemon(results, "0", &[])));
    let target = recording::http();
    let url = format!("http://{}/", target.addr);
    let load = [
        "--url",
        &url,
        "--duration",
        "60s",
        "--rps",
        "1",
        "--cores",
        "1",
    ];
    let test = Running::start(command(&["test"]).args(load).args(["--api-port", "0"]));
    let workers = agent.addr("agent");
    let leader = Running::start(command(&["leader", "--workers", &workers]).args(load));

    let main = "netanvil-cli";
    for (process, controlling) in [
        (&daemon, vec![main]),
        (&leader, vec![main]),
        (&test, vec![main, "netanvil-api"]),
        // The kernel only keeps 15 characters.
        (&agent, vec![main, "netanvil-agent-"]),
    ] {
        let started = Instant::now();
        loop {
            let nice = nice_values(process);
            let is_done = |name: &&str| nice.get(*name).is_some_and(|&nice| nice < -10);
            let runs_test = controlling.len() < 2 || nice.get("netanvil-io-0") == Some(&-10);
            if runs_test && controlling.iter().all(is_done) {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "{nice:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The defaults are ports without an address, whose meaning is tested above.
#[test]
fn the_default_addresses_are_ports() {
    for (service, port) in [("agent", "9090"), ("leader-server", "8080")] {
        let help = command(&[service, "--help"])
            .output_in_time()
            .unwrap()
            .stdout;
        let help = String::from_utf8(help).unwrap();
        assert!(help.contains(&format!("[default: {port}]")), "{help}");
    }
}

#[test]
fn other_addresses_need_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let results = results.to_str().unwrap();
    let everywhere = "0.0.0.0:0";
    for (args, flag) in [
        (vec!["agent", "--listen", everywhere], "--agent-token-file"),
        (daemon(results, everywhere, &[]), "--api-token-file"),
    ] {
        let error = failure(&args);
        for needed in [
            flag,
            "openssl rand",
            "gen-certs.sh",
            "--allow-unauthenticated-remote-control",
        ] {
            assert!(error.contains(needed), "{needed} not in {error}");
        }
        // One for metrics does not protect anything else.
        let secret = file(dir.path(), "metrics", METRICS);
        let mut args = args.clone();
        args.extend(["--metrics-token-file", &secret]);
        assert!(failure(&args).contains(flag));
        args.push("--allow-unauthenticated-remote-control");
        let forced = Running::start(&mut command(&args));
        let name = match flag {
            "--agent-token-file" => "agent",
            _ => "leader API",
        };
        assert!(forced.addr(name).starts_with("0.0.0.0:"));
        let warned = || forced.log().contains("ANYBODY");
        let started = Instant::now();
        while !warned() && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(warned(), "{}", forced.log());
    }
}

#[test]
fn a_token_opens_a_service_to_those_who_know_it() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let results = results.to_str().unwrap();
    let secret = file(dir.path(), "token", &format!("{EXAMPLE}\n"));
    let metrics = file(dir.path(), "metrics", METRICS);
    let metrics = ["--metrics-token-file", metrics.as_str()];

    let agent = Running::start(
        command(&[
            "agent",
            "--listen",
            "0",
            "--cores",
            "1",
            "--agent-token-file",
            &secret,
        ])
        .args(metrics),
    );
    let leader = Running::start(
        command(&daemon(results, "0", &["--api-token-file", &secret])).args(metrics),
    );
    let from_env = Running::start(
        command(&["agent", "--listen", "0", "--cores", "1"])
            .args(metrics)
            .env("NETANVIL_AGENT_TOKEN", EXAMPLE),
    );
    for (service, name, path) in [
        (&agent, "agent", "/info"),
        (&leader, "leader API", "/tests"),
        (&from_env, "agent", "/info"),
    ] {
        let addr = service.addr(name);
        assert!(addr.starts_with("0.0.0.0:"), "{addr}");
        for (token, control, prometheus) in [
            (None, 401, 401),
            (Some("example-for-nothing"), 401, 401),
            (Some(METRICS), 403, 200),
            (Some(EXAMPLE), 200, 200),
        ] {
            assert_eq!(get(&addr, path, token), control, "{name} {token:?}");
            assert_eq!(get(&addr, "/metrics/prometheus", token), prometheus);
        }
        let log = service.log();
        assert!(log.contains("WITHOUT ENCRYPTION"), "{log}");
        assert!(!log.contains(EXAMPLE) && !log.contains(METRICS), "{log}");
    }
}

#[test]
fn the_api_of_a_test_can_have_a_token() {
    let target = recording::http();
    let url = format!("http://{}/", target.addr);
    let args = [
        "test",
        "--url",
        &url,
        "--duration",
        "60s",
        "--rps",
        "1",
        "--cores",
        "1",
    ];
    let test = Running::start(
        command(&args)
            .args(["--api-port", "0"])
            .env("NETANVIL_API_TOKEN", EXAMPLE),
    );
    let addr = test.addr("control API");
    assert!(addr.starts_with("0.0.0.0:"), "{addr}");
    assert_eq!(get(&addr, "/status", None), 401);
    assert_eq!(get(&addr, "/status", Some(EXAMPLE)), 200);
}

#[test]
fn unusable_tokens_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let empty = file(dir.path(), "empty", "\n");
    let short = file(dir.path(), "short", "example");
    for path in [missing.to_str().unwrap(), &empty, &short] {
        let error = failure(&["agent", "--listen", "0", "--agent-token-file", path]);
        assert!(error.contains(path) && error.contains("token"), "{error}");
    }
}

#[test]
fn a_part_of_the_certificates_is_an_error() {
    let leader = [
        "leader",
        "--workers",
        "127.0.0.1:1",
        "--url",
        "http://127.0.0.1:1/",
        "--duration",
        "1s",
    ];
    let dir = tempfile::tempdir().unwrap();
    let daemon = daemon(dir.path().to_str().unwrap(), "0", &[]);
    let agent = ["agent", "--listen", "0"];
    let tls = ["--tls-ca", "--tls-cert", "--tls-key"];
    let api = ["--api-tls-ca", "--api-tls-cert", "--api-tls-key"];
    for (args, flags) in [
        (agent.as_slice(), tls),
        (&leader, tls),
        (&daemon, tls),
        (&daemon, api),
    ] {
        for missing in flags {
            let mut args = args.to_vec();
            for flag in flags.iter().filter(|f| **f != missing) {
                args.extend([*flag, "x.pem"]);
            }
            let error = failure(&args);
            let expected = format!("Missing: {missing}\n");
            assert!(error.contains(&expected), "{args:?}: {error}");
        }
    }
    let error = failure(&["agent", "--listen", "0", "--trusted-san", "leader"]);
    assert!(error.contains("--tls-ca"), "{error}");
    let mut nobody = daemon.clone();
    for flag in api {
        nobody.extend([flag, "x.pem"]);
    }
    assert!(failure(&nobody).contains("--api-trusted-san"));
}

#[test]
fn a_leader_needs_the_token_of_its_agents() {
    let dir = tempfile::tempdir().unwrap();
    let secret = file(dir.path(), "token", EXAMPLE);
    let wrong = file(dir.path(), "wrong", "example-for-nothing");
    let agent = ["agent", "--listen", "127.0.0.1:0", "--cores", "1"];
    let agent = Running::start(command(&agent).args(["--agent-token-file", &secret]));
    let addr = agent.addr("agent");
    let target = recording::http();
    let url = format!("http://{}/", target.addr);
    let leader = [
        "leader",
        "--workers",
        &addr,
        "--url",
        &url,
        "--rps",
        "50",
        "--duration",
        "1s",
    ];
    for token in [None, Some(&wrong)] {
        let mut args = leader.to_vec();
        if let Some(path) = token {
            args.extend(["--agent-token-file", path]);
        }
        let error = failure(&args);
        assert!(error.contains("a valid token is required"), "{error}");
    }
    assert!(target.requests().is_empty());
    let output = command(&leader)
        .args(["--agent-token-file", &secret])
        .output_in_time()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}");
    assert!(!target.requests().is_empty());
    assert!(!said.contains(EXAMPLE), "{said}");
}

#[test]
fn a_metrics_port_only_has_metrics() {
    let dir = tempfile::tempdir().unwrap();
    let secret = file(dir.path(), "metrics", METRICS);
    let args = ["agent", "--listen", "127.0.0.1:0", "--cores", "1"];
    let metrics = ["--metrics-port", "0", "--metrics-token-file", &secret];
    let agent = Running::start(command(&args).args(metrics));
    let addr = agent.addr("metrics");
    assert_eq!(get(&addr, "/metrics/prometheus", None), 401);
    assert_eq!(get(&addr, "/metrics/prometheus", Some(METRICS)), 200);
    assert_eq!(get(&addr, "/info", Some(METRICS)), 404);
}

/// The others have no decisions to record in a control trace.
fn adaptive_rate() -> Value {
    json!({"Adaptive": {
        "bounds": {"min_rps": 20.0, "max_rps": 50.0},
        "constraints": [{
            "type": "Threshold",
            "id": "errors",
            "metric": "ErrorRate",
            "threshold": 50.0,
        }],
    }})
}

#[test]
fn a_test_cannot_choose_files_of_an_agent() {
    let dir = tempfile::tempdir().unwrap();
    let artifacts = dir.path().join("artifacts");
    let target = recording::http();
    let config = |event_log: Option<&str>, control_trace: Option<&str>| TestConfig {
        targets: vec![format!("http://{}/", target.addr)],
        duration: Duration::from_millis(2500),
        control_interval: Duration::from_secs(1),
        rate: serde_json::from_value(adaptive_rate()).unwrap(),
        num_cores: 1,
        event_log: event_log.map(|dir| EventLogOutput {
            output_dir: dir.into(),
            sample_rate: 1.0,
        }),
        control_trace: control_trace.map(Into::into),
        ..Default::default()
    };
    let outside = dir.path().join("outside");
    let outside = outside.to_str().unwrap();
    let args = ["agent", "--listen", "127.0.0.1:0", "--cores", "1"];

    let agent = Running::start(&mut command(&args));
    let addr = agent.addr("agent");
    for name in [outside, "name"] {
        for config in [config(Some(name), None), config(None, Some(name))] {
            let (status, answer) = post(&addr, "/test/start", EXAMPLE, &config);
            assert_eq!(status, 400, "{answer}");
            assert!(answer["error"].as_str().unwrap().contains("--artifact-dir"));
        }
    }
    let mut key = config(None, None);
    key.targets = vec!["https://127.0.0.1:1/".into()];
    key.tls_client = Some(TlsClientConfig {
        ca_cert: Some(file(dir.path(), "ca.pem", "x")),
        ..Default::default()
    });
    let (status, answer) = post(&addr, "/test/start", EXAMPLE, &key);
    assert_eq!(status, 400);
    assert!(
        answer["error"].as_str().unwrap().contains("ca_cert"),
        "{answer}"
    );

    let agent =
        Running::start(command(&args).args(["--artifact-dir", artifacts.to_str().unwrap()]));
    let addr = agent.addr("agent");
    for name in [outside, "../outside"] {
        let (status, _) = post(&addr, "/test/start", EXAMPLE, &config(Some(name), None));
        assert_eq!(status, 400);
    }
    assert!(!Path::new(outside).exists() && target.requests().is_empty());

    let both = config(Some("events"), Some("trace.jsonl"));
    let (status, answer) = post(&addr, "/test/start", EXAMPLE, &both);
    assert_eq!(status, 200, "{answer}");
    let started = Instant::now();
    while get(&addr, "/test/result", None) != 200 {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{}",
            agent.log()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let size = |name: &str| std::fs::metadata(artifacts.join(name)).unwrap().len();
    assert!(size("events/events_core_0.arrow") > 0);
    assert!(size("trace.jsonl") > 0);
    // Not a second time.
    let (status, answer) = post(&addr, "/test/start", EXAMPLE, &both);
    assert_eq!(status, 400, "{answer}");
}

#[test]
fn a_test_cannot_choose_files_of_a_leader() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let results = results.to_str().unwrap();
    let artifacts = dir.path().join("artifacts");
    let outside = dir.path().join("outside");
    let outside = outside.to_str().unwrap();
    let traced = |name: &str| {
        let mut spec = submission();
        // A submission has the same fields, but the type is one of them.
        spec["rate"] = adaptive_rate()["Adaptive"].take();
        spec["rate"]["type"] = "Adaptive".into();
        spec["control_trace"] = name.into();
        spec
    };
    let refused = |addr: &str, spec: &Value| {
        let (status, answer) = post(addr, "/tests", EXAMPLE, spec);
        if status == 200 {
            return false;
        }
        assert_eq!(status, 400, "{answer}");
        // What is refused is the file or the URL, not anything else.
        let error = answer["error"].as_str().unwrap();
        let names = ["control_trace", "external_metrics_url"];
        assert!(names.iter().any(|name| error.contains(name)), "{error}");
        assert!(!error.contains("no effect"), "{error}");
        true
    };
    let leader = Running::start(&mut command(&daemon(results, "0", &[])));
    let addr = leader.addr("leader API");
    assert!(refused(&addr, &traced(outside)));
    assert!(refused(&addr, &traced("name")));
    let mut metrics = submission();
    metrics["external_metrics_url"] = "http://127.0.0.1:1/".into();
    metrics["external_metrics_field"] = "load".into();
    assert!(!refused(&addr, &metrics));
    drop(leader);

    let more = [
        "--artifact-dir",
        artifacts.to_str().unwrap(),
        "--no-submitted-metrics-url",
    ];
    // Only a test that runs leaves a trace.
    let agent = Running::start(&mut command(&["agent", "--listen", "0", "--cores", "1"]));
    let worker = agent.addr("agent").replace("0.0.0.0", "127.0.0.1");
    let mut args = daemon(results, "0", &more);
    args[2] = &worker;
    let leader = Running::start(&mut command(&args));
    let addr = leader.addr("leader API");
    assert!(refused(&addr, &metrics));
    for bad in [outside, "../outside", ".."] {
        assert!(refused(&addr, &traced(bad)));
    }
    let target = recording::http();
    let mut named = traced("trace.jsonl");
    named["targets"] = json!([format!("http://{}/", target.addr)]);
    named["duration"] = "8s".into();
    let (status, answer) = post(&addr, "/tests", EXAMPLE, &named);
    assert_eq!(status, 200, "{answer}");
    let started = Instant::now();
    let trace = artifacts.join("trace.jsonl");
    while !std::fs::metadata(&trace).is_ok_and(|file| file.len() > 0) {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{}",
            leader.log()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!Path::new(outside).exists());
}

#[test]
fn everybody_can_ask_whether_a_leader_is_there() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().to_str().unwrap();
    let args = daemon(results, "127.0.0.1:0", &[]);
    let leader = Running::start(command(&args).env("NETANVIL_API_TOKEN", EXAMPLE));
    let addr = leader.addr("leader API");
    assert_eq!(get(&addr, "/health", None), 200);
    assert_eq!(get(&addr, "/agents", None), 401);
}

/// Everything the services answer to, with the permission that a client needs, or
/// `-` if it is for everybody. `x` stands for the ID of a test.
///
/// Written by hand: a route that is missing here, or needs something else than it
/// says here, is an error.
type Table = [(&'static str, &'static str, &'static str)];

const AGENT_ROUTES: &Table = &[
    ("GET", "/metrics", "ReadMetrics"),
    ("GET", "/metrics/prometheus", "ReadMetrics"),
    ("GET", "/info", "DriveAgent"),
    ("GET", "/status", "DriveAgent"),
    ("PUT", "/rate", "DriveAgent"),
    ("PUT", "/hold", "DriveAgent"),
    ("DELETE", "/hold", "DriveAgent"),
    ("GET", "/controller", "DriveAgent"),
    ("PUT", "/controller", "DriveAgent"),
    ("PUT", "/targets", "DriveAgent"),
    ("PUT", "/headers", "DriveAgent"),
    ("PUT", "/signal", "DriveAgent"),
    ("GET", "/test/result", "DriveAgent"),
    ("POST", "/test/start", "DriveAgent"),
    ("POST", "/cluster/prepare", "DriveAgent"),
    ("POST", "/cluster/start", "DriveAgent"),
    ("POST", "/cluster/rate", "DriveAgent"),
    ("POST", "/cluster/report", "DriveAgent"),
    ("POST", "/cluster/stop", "DriveAgent"),
    ("POST", "/cluster/result", "DriveAgent"),
    ("POST", "/stop", "DriveAgent"),
];

const LEADER_ROUTES: &Table = &[
    ("GET", "/health", "-"),
    ("GET", "/docs", "-"),
    ("GET", "/metrics/prometheus", "ReadMetrics"),
    ("GET", "/tests", "ReadTests"),
    ("GET", "/tests/x", "ReadTests"),
    ("GET", "/tests/x/result", "ReadTests"),
    ("GET", "/tests/x/metrics", "ReadTests"),
    ("GET", "/tests/x/controller", "ReadTests"),
    ("GET", "/agents", "ReadTests"),
    ("PUT", "/tests/x/signal", "PushSignal"),
    ("POST", "/tests", "SubmitTest"),
    ("DELETE", "/tests/x", "ControlAnyTest"),
    ("PUT", "/tests/x/rate", "ControlAnyTest"),
    ("PUT", "/tests/x/hold", "ControlAnyTest"),
    ("DELETE", "/tests/x/hold", "ControlAnyTest"),
    ("PUT", "/tests/x/controller", "ControlAnyTest"),
];

/// Of a single test.
const TEST_ROUTES: &Table = &[
    ("GET", "/docs", "-"),
    ("GET", "/metrics", "ReadMetrics"),
    ("GET", "/metrics/prometheus", "ReadMetrics"),
    ("GET", "/status", "ReadTests"),
    ("GET", "/controller", "ReadTests"),
    ("PUT", "/signal", "PushSignal"),
    ("PUT", "/rate", "ControlAnyTest"),
    ("PUT", "/hold", "ControlAnyTest"),
    ("DELETE", "/hold", "ControlAnyTest"),
    ("PUT", "/controller", "ControlAnyTest"),
    ("PUT", "/targets", "ControlAnyTest"),
    ("PUT", "/headers", "ControlAnyTest"),
    // Ends the process, so it is the last one.
    ("POST", "/stop", "ControlAnyTest"),
];

/// Who has which permission.
const PERMISSIONS: &[(&str, &[&str])] = &[
    (
        "ReadMetrics",
        &["metrics", "viewer", "submitter", "operator"],
    ),
    ("ReadTests", &["viewer", "submitter", "operator"]),
    ("PushSignal", &["signal", "operator"]),
    ("SubmitTest", &["submitter", "operator"]),
    ("ControlAnyTest", &["operator"]),
    ("DriveAgent", &["leader"]),
];

/// Whether somebody who is all of `kinds` may do what needs this.
fn may(kinds: &[&str], needed: &str) -> bool {
    let who = PERMISSIONS.iter().find(|(p, _)| *p == needed);
    needed == "-" || kinds.iter().any(|kind| who.unwrap().1.contains(kind))
}

#[test]
fn every_kind_of_client_has_its_permissions() {
    for kind in Kind::ALL {
        let mut has: Vec<_> = kind
            .permissions()
            .iter()
            .map(|p| format!("{p:?}"))
            .collect();
        let mut expected: Vec<_> = PERMISSIONS
            .iter()
            .filter(|(_, kinds)| kinds.contains(&kind.as_str()))
            .map(|(permission, _)| permission.to_string())
            .collect();
        has.sort();
        expected.sort();
        assert_eq!(has, expected, "{kind}");
    }
}

#[test]
fn every_route_needs_its_permission() {
    for (table, routes) in [
        (AGENT_ROUTES, netanvil_agent::route_list()),
        (
            LEADER_ROUTES,
            netanvil_distributed::leader_api::route_list(),
        ),
        (TEST_ROUTES, netanvil_api::route_list()),
    ] {
        let mut known: Vec<_> = table
            .iter()
            .map(|(method, path, needed)| format!("{method} {path} {needed}"))
            .collect();
        let mut added: Vec<_> = routes
            .iter()
            .map(|route| {
                let needed = route.permission.map(|p| format!("{p:?}"));
                let needed = needed.unwrap_or("-".into());
                let path = route.path.replace("{id}", "x");
                format!("{} {path} {needed}", route.method)
            })
            .collect();
        known.sort();
        added.sort();
        assert_eq!(added, known);
    }

    let dir = tempfile::tempdir().unwrap();
    let control = file(dir.path(), "control", EXAMPLE);
    let metrics = file(dir.path(), "metrics", METRICS);
    let results = dir.path().join("results");
    let metrics = ["--metrics-token-file", &metrics, "--metrics-port", "0"];
    let agent = ["agent", "--listen", "127.0.0.1:0", "--cores", "1"];
    let agent = Running::start(
        command(&agent)
            .args(["--agent-token-file", &control])
            .args(metrics),
    );
    let leader = daemon(results.to_str().unwrap(), "127.0.0.1:0", &metrics);
    let leader = Running::start(command(&leader).args(["--api-token-file", &control]));
    let test = ["test", "--url", "http://127.0.0.1:1/", "--rps", "1"];
    let test = Running::start(
        command(&test)
            .args(["--duration", "300s", "--cores", "1", "--api-port", "0"])
            .args(["--api-token-file", &control]),
    );
    // For whom the two tokens stand. Nobody has given the one for metrics to a
    // single test.
    let (leads, operates, reads) = (
        &["leader", "metrics"][..],
        &["operator"][..],
        &["metrics"][..],
    );
    for (service, name, routes, control, metrics) in [
        (&agent, "agent", AGENT_ROUTES, leads, reads),
        (&leader, "leader API", LEADER_ROUTES, operates, reads),
        (&test, "control API", TEST_ROUTES, operates, &[]),
    ] {
        let addr = service.addr(name);
        for (kinds, token) in [
            (&[][..], None),
            (metrics, Some(METRICS)),
            (control, Some(EXAMPLE)),
        ] {
            let ask = |method, path| ask(&addr, method, path, token);
            let is_somebody = !kinds.is_empty();
            // Whoever may do nothing is refused, whatever there is.
            let absent = [("PATCH", "/metrics/prometheus", 405), ("GET", "/no", 404)];
            for (method, path, status) in absent {
                let expected = if is_somebody { status } else { 401 };
                let what = format!("{name}: {method} {path} with {token:?}");
                assert_eq!(ask(method, path), expected, "{what}");
            }
            for &(method, path, needed) in routes {
                let status = ask(method, path);
                let what = format!("{name}: {method} {path} with {token:?}: {status}");
                match may(kinds, needed) {
                    // The route itself has answered.
                    true => {
                        let has_no_test = path.contains("/x") || path == "/test/result";
                        assert!(!matches!(status, 401 | 403 | 405), "{what}");
                        assert!(status != 404 || has_no_test, "{what}");
                    }
                    false if is_somebody => assert_eq!(status, 403, "{what}"),
                    false => assert_eq!(status, 401, "{what}"),
                }
            }
        }
    }
    for service in [&agent, &leader] {
        let addr = service.addr("metrics");
        for path in ["/metrics", "/metrics/prometheus"] {
            assert_eq!(ask(&addr, "GET", path, None), 401);
            assert_eq!(ask(&addr, "GET", path, Some(EXAMPLE)), 401);
            assert_eq!(ask(&addr, "GET", path, Some(METRICS)), 200);
            assert_eq!(ask(&addr, "POST", path, Some(METRICS)), 405);
        }
        for (method, path, _) in AGENT_ROUTES.iter().chain(LEADER_ROUTES) {
            if !path.starts_with("/metrics") {
                let status = ask(&addr, method, path, Some(METRICS));
                assert!(matches!(status, 404 | 405), "{method} {path}: {status}");
            }
        }
    }
}

/// The status of the answer to an empty object, or to nothing.
fn ask(addr: &str, method: &str, path: &str, token: Option<&str>) -> u16 {
    let method: reqwest::Method = method.parse().unwrap();
    let has_body = method != "GET" && method != "DELETE";
    let mut request = client().request(method, format!("http://{addr}{path}"));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if has_body {
        request = request.json(&json!({}));
    }
    request.send().unwrap().status().as_u16()
}

#[test]
fn a_leader_cannot_choose_files_of_an_agent() {
    let agent = Running::start(&mut command(&["agent", "--listen", "0", "--cores", "1"]));
    let addr = agent.addr("agent");
    let config = TestConfig {
        targets: vec!["https://127.0.0.1:1/".into()],
        control_trace: Some("trace.jsonl".into()),
        rate: serde_json::from_value(adaptive_rate()).unwrap(),
        ..Default::default()
    };
    let mut request = PrepareRequest {
        protocol_version: PROTOCOL_VERSION,
        release: String::new(),
        test: TestRef {
            test_id: "t-1".into(),
            leader_id: "l-1".into(),
        },
        lease_ms: 10_000,
        planned_load: config.planned_load(),
        config,
    };
    let (status, answer) = post(&addr, "/cluster/prepare", EXAMPLE, &request);
    assert_eq!(status, 400, "{answer}");
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains("control_trace"), "{error}");
    assert!(!error.contains("no effect"), "{error}");
    request.config.control_trace = None;
    let dir = tempfile::tempdir().unwrap();
    request.config.tls_client = Some(TlsClientConfig {
        ca_cert: Some(file(dir.path(), "ca.pem", "x")),
        ..Default::default()
    });
    let (status, answer) = post(&addr, "/cluster/prepare", EXAMPLE, &request);
    assert_eq!(status, 400, "{answer}");
    assert!(answer["error"].as_str().unwrap().contains("ca_cert"));
    request.config.tls_client = None;
    let (status, answer) = post(&addr, "/cluster/prepare", EXAMPLE, &request);
    assert_eq!(status, 200, "{answer}");
}

#[test]
fn a_token_for_metrics_cannot_control_anything() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let same = file(dir.path(), "token", EXAMPLE);
    let metrics = ["--metrics-token-file", &same, "--metrics-port", "0"];
    let agent = ["agent", "--listen", "127.0.0.1:0", "--cores", "1"];
    let leader = [
        "leader",
        "--workers",
        "127.0.0.1:1",
        "--url",
        "http://127.0.0.1:1/",
    ];
    let daemon = daemon(results.to_str().unwrap(), "127.0.0.1:0", &[]);
    for (command, control) in [
        (&agent[..], "--agent-token-file"),
        (&leader[..], "--agent-token-file"),
        (&daemon[..], "--agent-token-file"),
        (&daemon[..], "--api-token-file"),
    ] {
        let error = failure(&[command, &metrics[..], &[control, &same]].concat());
        assert!(error.contains("must not be the same"), "{error}");
    }
}

#[test]
fn services_say_what_others_can_read() {
    let dir = tempfile::tempdir().unwrap();
    let secret = file(dir.path(), "token", EXAMPLE);
    let results = dir.path().join("results");
    let results = results.to_str().unwrap();
    let log = |args: &[&str], secret_as: &str, service: &str| {
        let running = Running::start(command(args).args([secret_as, &secret]));
        let addr = running.addr(service);
        // The process goes on after the line with the address.
        let started = Instant::now();
        let warned = || running.log().contains("WITHOUT ENCRYPTION");
        while !warned() && started.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(20));
        }
        (addr, running.log())
    };
    let agent = |listen| ["agent", "--cores", "1", "--listen", listen];
    let (_, said) = log(&agent("127.0.0.1:0"), "--agent-token-file", "agent");
    assert!(!said.contains("WITHOUT ENCRYPTION"), "{said}");
    let (_, said) = log(&agent("0"), "--agent-token-file", "agent");
    assert!(
        said.contains("WITHOUT ENCRYPTION") && said.contains("--tls-ca"),
        "{said}"
    );
    let (_, said) = log(&daemon(results, "0", &[]), "--api-token-file", "leader API");
    assert!(
        said.contains("WITHOUT ENCRYPTION") && said.contains("--api-tls-ca"),
        "{said}"
    );
    let test = [
        "test",
        "--url",
        "http://127.0.0.1:1/",
        "--rps",
        "1",
        "--cores",
        "1",
    ];
    let test = [&test[..], &["--duration", "60s", "--api-port", "0"]].concat();
    let (addr, said) = log(&test, "--api-token-file", "control API");
    let line = said
        .lines()
        .find(|l| l.contains("WITHOUT ENCRYPTION"))
        .unwrap();
    assert!(line.contains(&addr) && !line.contains("--tls-ca"), "{line}");

    // The token of the agents leaves this machine.
    for (worker, expected) in [("127.0.0.1:1", false), ("192.0.2.1:1", true)] {
        let results = ["--results-dir", results, "--listen", "127.0.0.1:0"];
        let args = [&["leader-server", "--workers", worker], &results[..]].concat();
        let (_, said) = log(&args, "--agent-token-file", "leader API");
        assert_eq!(said.contains("WITHOUT ENCRYPTION"), expected, "{said}");
    }

    // Metrics are open unless there is a token. The addresses are real ones.
    let open = Running::start(command(&agent("0")).args(["--metrics-port", "0"]));
    let (port, metrics) = (open.addr("agent"), open.addr("metrics"));
    let started = Instant::now();
    while !open.log().contains("can read the metrics") {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{}",
            open.log()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let said = open.log();
    assert!(said.contains(&format!("reach {metrics}")) && said.contains("host names"));
    let port = port.rsplit(':').next().unwrap();
    assert!(said.contains(&format!("<this machine>:{port}")), "{said}");
}

/// An HTTPS server that only answers clients with a certificate of its CA.
/// Returns its address and the number of answers.
fn https_server(files: &TlsConfig) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let config = netanvil_proto::build_server_config(files).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let answers = Arc::new(AtomicUsize::new(0));
    let count = answers.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (config, count) = (config.clone(), count.clone());
            std::thread::spawn(move || {
                let connection = rustls::ServerConnection::new(config).unwrap();
                let mut stream = rustls::StreamOwned::new(connection, stream);
                let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                while stream.read(&mut [0; 4096]).is_ok_and(|n| n > 0) {
                    if stream.write_all(answer).is_err() {
                        break;
                    }
                    count.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    (addr, answers)
}

/// The CA, certificate and key for a target are part of the test, so an agent
/// needs no files. Nobody finds them in its log.
#[test]
fn an_agent_uses_the_certificates_in_a_test() {
    let dir = tempfile::tempdir().unwrap();
    let made = Command::new(GEN_CERTS)
        .arg(dir.path())
        .output_in_time()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let read = |name: &str| std::fs::read_to_string(path(name)).unwrap();
    let (target, answers) = https_server(&TlsConfig {
        ca_cert: path("ca.crt"),
        cert: path("agent-localhost.crt"),
        key: path("agent-localhost.key"),
    });
    let key = read("leader.key");
    // The middle of the key, which is the same however it is quoted.
    let secret = &key.lines().nth(2).unwrap()[..24];
    let config = |tls: TlsClientConfig| TestConfig {
        targets: vec![format!("https://localhost:{}/", target.port())],
        duration: Duration::from_secs(1),
        rate: netanvil_types::RateConfig::Static { rps: 50.0 },
        num_cores: 1,
        tls_client: Some(tls),
        ..Default::default()
    };
    let good = TlsClientConfig {
        ca_cert: Some(read("ca.crt")),
        client_cert: Some(read("leader.crt")),
        client_key: Some(key.clone()),
        ..Default::default()
    };
    let args = ["agent", "--listen", "127.0.0.1:0", "--cores", "1"];
    let agent = Running::start(command(&args).env("RUST_LOG", "trace,wasmtime=off,cranelift=off"));
    let addr = agent.addr("agent");

    let start = |config: &Value| {
        let (status, answer) = post(&addr, "/test/start", EXAMPLE, config);
        assert!(!answer.to_string().contains(secret), "{answer}");
        status
    };
    let good = serde_json::to_value(config(good)).unwrap();
    // The key where it does not belong, or damaged.
    let broken = format!("-----BEGIN PRIVATE KEY-----\n{secret}!\n-----END PRIVATE KEY-----\n");
    let bare: String = key.lines().filter(|l| !l.starts_with('-')).collect();
    for (field, value) in [
        ("client_key", broken.into()),
        ("client_key", format!("-----BEGIN {secret}").into()),
        ("client_cert", format!("-----BEGIN {secret}").into()),
        ("client_key", bare.clone().into()),
        ("client_key", json!([key])),
        ("client_cert", key.clone().into()),
        ("ca_cert", key.clone().into()),
        ("ca_cert", bare.into()),
        ("verify_server", key.clone().into()),
        ("sni_override", key.clone().into()),
    ] {
        let mut bad = good.clone();
        bad["tls_client"][field] = value;
        let status = start(&bad);
        assert!([400, 422].contains(&status), "{field}: {status}");
    }
    assert_eq!(answers.load(Ordering::SeqCst), 0);

    assert_eq!(start(&good), 200);
    let started = Instant::now();
    while get(&addr, "/test/result", None) != 200 {
        assert!(started.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(50));
    }
    let result = client().get(format!("http://{addr}/test/result")).send();
    let result: Value = result.unwrap().json().unwrap();
    assert_eq!(result["total_errors"], 0, "{result}");
    assert!(result["total_requests"].as_u64().unwrap() > 30, "{result}");
    assert!(answers.load(Ordering::SeqCst) > 30);
    assert!(!agent.log().contains(secret), "the log contains the key");

    // The same by way of a leader, which reads the files.
    let before = answers.load(Ordering::SeqCst);
    let url = format!("https://localhost:{}/", target.port());
    let output = command(&["leader", "--workers", &addr, "--url", &url, "--rps", "50"])
        .args(["--duration", "1s", "--target-ca", &path("ca.crt")])
        .args(["--target-cert", &path("leader.crt")])
        .args(["--target-key", &path("leader.key")])
        .arg("--allow-unencrypted-target-key")
        .output_in_time()
        .unwrap();
    let said = [output.stdout, output.stderr].concat();
    let said = String::from_utf8_lossy(&said);
    assert!(output.status.success(), "{said}");
    assert!(!said.contains(secret) && !agent.log().contains(secret));
    assert!(answers.load(Ordering::SeqCst) > before + 30, "{said}");
}

/// The key only gets to the agents, and nobody finds it on the leader.
#[test]
fn a_submitted_test_can_have_certificates_for_its_target() {
    let dir = tempfile::tempdir().unwrap();
    assert!(gen_certs(dir.path(), &[], &[]).status.success());
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let read = |name: &str| std::fs::read_to_string(path(name)).unwrap();
    let files = |who: &str| {
        let (cert, key) = (path(&format!("{who}.crt")), path(&format!("{who}.key")));
        let ca = path("ca.crt");
        ["--tls-ca", &ca, "--tls-cert", &cert, "--tls-key", &key].map(str::to_owned)
    };
    let (target, answers) = https_server(&TlsConfig {
        ca_cert: path("ca.crt"),
        cert: path("agent-localhost.crt"),
        key: path("agent-localhost.key"),
    });
    let args = ["agent", "--listen", "127.0.0.1:0", "--cores", "1"];
    let agent = Running::start(command(&args).args(files("agent-localhost")));
    let worker = agent.addr("agent").replace("127.0.0.1", "localhost");

    let results = path("results");
    let leader = |tls: &[String]| {
        let args = ["leader-server", "--workers", &worker, "--results-dir"];
        let more = [&results, "--listen", "127.0.0.1:0"];
        let leader = Running::start(command(&args).args(more).args(tls));
        let addr = leader.addr("leader API");
        (leader, addr)
    };
    let key = read("leader.key");
    let secret = &key.lines().nth(2).unwrap()[..24];
    let test = json!({
        "targets": [format!("https://localhost:{}/", target.port())],
        "duration": "1s",
        "rate": {"type": "Static", "rps": 50.0},
        "num_cores": 1,
        "tracked_response_headers": ["X-Cache"],
        "md5_check_enabled": true,
        "tls_client": {
            "ca_cert": read("ca.crt"),
            "client_cert": read("leader.crt"),
            "client_key": key,
        },
    });
    let run = |addr: &str| {
        let (status, answer) = post(addr, "/tests", EXAMPLE, &test);
        assert_eq!(status, 200, "{answer}");
        let id = answer["test"]["id"].as_str().unwrap().to_owned();
        let started = Instant::now();
        loop {
            let info = client().get(format!("http://{addr}/tests/{id}")).send();
            let info = info.unwrap().text().unwrap();
            assert!(!info.contains(secret), "{info}");
            let info: Value = serde_json::from_str(&info).unwrap();
            if ["completed", "failed"].contains(&info["status"].as_str().unwrap()) {
                break info;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "{info}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    let (daemon, addr) = leader(&files("leader"));
    let info = run(&addr);
    assert_eq!(info["status"], "completed", "{info}");
    let url = format!(
        "http://{addr}/tests/{}/result",
        info["id"].as_str().unwrap()
    );
    let answer: Value = client().get(url).send().unwrap().json().unwrap();
    let result = &answer["result"];
    assert_eq!(result["total_errors"], 0, "{answer}");
    assert_eq!(result["verdict"]["passed"], true, "{result}");
    let answered = answers.load(Ordering::SeqCst);
    assert!(answered > 30);
    assert!(!daemon.log().contains(secret) && !agent.log().contains(secret));
    drop(daemon);

    // Not without encryption.
    let (daemon, addr) = leader(&[]);
    let info = run(&addr);
    assert_eq!(info["status"], "failed", "{info}");
    let error = info["error"].as_str().unwrap();
    assert!(error.contains("unencrypted"), "{error}");
    assert_eq!(answers.load(Ordering::SeqCst), answered);
    drop(daemon);

    let mut stored = 0;
    for file in std::fs::read_dir(&results).unwrap() {
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        assert!(!text.contains(secret), "{text}");
        stored += usize::from(text.contains("[not stored]"));
    }
    assert_eq!(stored, 2);
}

const GEN_CERTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/gen-certs.sh");

/// Run it for a directory.
fn gen_certs(dir: &Path, options: &[&str], names: &[&str]) -> Output {
    let mut script = Command::new(GEN_CERTS);
    script
        .args(options)
        .arg(dir)
        .args(names)
        .output_in_time()
        .unwrap()
}

/// The files in a directory and what is in them.
fn contents(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let entries = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap());
    let name = |e: &std::fs::DirEntry| e.file_name().into_string().unwrap();
    entries
        .map(|e| (name(&e), std::fs::read(e.path()).unwrap_or_default()))
        .collect()
}

#[test]
fn generated_keys_are_private_and_certificates_complete() {
    use std::os::unix::fs::PermissionsExt;
    let outer = tempfile::tempdir().unwrap();
    let dir = outer.path().join("certs");
    let run = |names: &[&str]| gen_certs(&dir, &[], names);
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    for bad in ["999.1.1.1", "agent:9090", "a,DNS:b", ""] {
        let made = run(&["agent.example", bad]);
        let said = String::from_utf8_lossy(&made.stderr);
        assert!(
            !made.status.success() && said.contains(&format!("'{bad}'")),
            "{said}"
        );
    }
    assert!(!dir.exists());

    let names = ["agent.example", "192.0.2.1", "2001:db8::1"];
    assert!(run(&names).status.success());
    assert_eq!(mode(&dir), 0o700);
    let keys = ["ca.key", "agent-agent.example.key", "leader.key"].map(|name| dir.join(name));
    for key in &keys {
        assert_eq!(mode(key), 0o600);
        std::fs::set_permissions(key, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    assert!(run(&names).status.success());
    for key in &keys {
        assert_eq!(mode(key), 0o600, "{key:?}");
    }
    // What Python checks as well.
    let ca = dir.join("ca.crt");
    let verified = Command::new("openssl")
        .args(["verify", "-x509_strict", "-CAfile"])
        .args([&ca, &ca])
        .args([dir.join("agent-agent.example.crt"), dir.join("leader.crt")])
        .output_in_time()
        .unwrap();
    assert!(verified.status.success(), "{verified:?}");
}

/// Whoever has an agent already does not have to touch it for another one.
#[test]
fn agents_can_be_added_later() {
    let outer = tempfile::tempdir().unwrap();
    let dir = outer.path().join("certs");
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let agent = |name: &str| {
        let args = [
            "agent",
            "--listen",
            "127.0.0.1:0",
            "--cores",
            "1",
            "--trusted-san",
            "leader",
        ];
        let (cert, key) = (path(&format!("{name}.crt")), path(&format!("{name}.key")));
        let files = [
            "--tls-ca",
            &path("ca.crt"),
            "--tls-cert",
            &cert,
            "--tls-key",
            &key,
        ];
        let agent = Running::start(command(&args).args(files));
        let addr = agent.addr("agent");
        (agent, addr.replace("127.0.0.1", "localhost"))
    };
    let target = recording::http();
    let url = format!("http://{}/", target.addr);
    let run = |workers: &str| {
        let files = [
            "--tls-ca",
            &path("ca.crt"),
            "--tls-cert",
            &path("leader.crt"),
        ];
        command(&["leader", "--workers", workers, "--url", &url, "--rps", "50"])
            .args(["--duration", "1s", "--tls-key", &path("leader.key")])
            .args(files)
            .output_in_time()
            .unwrap()
    };
    assert!(gen_certs(&dir, &[], &["one.example"]).status.success());
    let first = contents(&dir);
    let (_one, one) = agent("agent-one.example");
    assert!(gen_certs(&dir, &[], &["two.example"]).status.success());
    let second = contents(&dir);
    assert_eq!(second.len(), first.len() + 2);
    assert!(first.iter().all(|(name, content)| second[name] == *content));
    let (_two, two) = agent("agent-two.example");
    let output = run(&format!("{one},{two}"));
    assert!(output.status.success(), "{output:?}");

    // Whatever fails, nothing is lost.
    let bin = outer.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let real = std::env::var("PATH").unwrap();
    let fake = "#!/bin/sh\ncase \"$1\" in \"$FAIL\") echo example failure >&2; exit 1;; esac\n\
                PATH=${PATH#*:}; exec openssl \"$@\"\n";
    let fake_path = bin.join("openssl");
    std::fs::write(&fake_path, fake).unwrap();
    std::fs::set_permissions(
        &fake_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let broken = format!("{}:{real}", bin.display());
    for step in ["req", "x509"] {
        for options in [&[][..], &["--new-ca"]] {
            let made = Command::new(GEN_CERTS)
                .args(options)
                .arg(&dir)
                .arg("one.example")
                .env("PATH", &broken)
                .env("FAIL", step)
                .output_in_time()
                .unwrap();
            let said = String::from_utf8_lossy(&made.stderr);
            assert!(
                !made.status.success() && said.contains("example failure"),
                "{said}"
            );
            assert_eq!(contents(&dir), second, "{step} {options:?}");
        }
    }

    // Half a CA is no reason to make another one, nor is none.
    let away = outer.path().join("away");
    for files in [&["ca.key"][..], &["ca.crt"], &["ca.key", "ca.crt"]] {
        std::fs::create_dir_all(&away).unwrap();
        for file in files {
            std::fs::rename(dir.join(file), away.join(file)).unwrap();
        }
        let before = contents(&dir);
        let made = gen_certs(&dir, &[], &["three.example"]);
        assert!(!made.status.success(), "{files:?}: {made:?}");
        assert_eq!(contents(&dir), before);
        for file in files {
            std::fs::rename(away.join(file), dir.join(file)).unwrap();
        }
    }

    // Only on request, and the old files are kept.
    let made = gen_certs(&dir, &["--new-ca"], &["one.example"]);
    let said = String::from_utf8_lossy(&made.stdout);
    assert!(
        made.status.success() && said.contains("EVERY node"),
        "{made:?}"
    );
    let third = contents(&dir);
    let is_backup = |name: &&String| name.starts_with("old-");
    let backup = third.keys().find(is_backup).unwrap();
    assert_eq!(contents(&dir.join(backup)), second);
    for name in ["ca.crt", "ca.key", "leader.crt", "agent-one.example.crt"] {
        assert_ne!(third[name], second[name], "{name}");
    }
    assert!(
        !third.contains_key("agent-two.example.crt"),
        "of no use any more"
    );
    assert!(!run(&one).status.success(), "this agent has the old files");
}

#[test]
fn unknown_options_of_a_test_are_errors() {
    let agent = Running::start(&mut command(&["agent", "--listen", "0", "--cores", "1"]));
    let addr = agent.addr("agent");
    let good = serde_json::to_value(TestConfig {
        targets: vec!["https://127.0.0.1:1/".into()],
        duration: Duration::from_secs(1),
        tls_client: Some(TlsClientConfig::default()),
        ..Default::default()
    })
    .unwrap();
    for (object, field) in [
        ("", "max_request"),
        ("/tls_client", "client_kex"),
        ("/connections", "request_time_out"),
    ] {
        let mut bad = good.clone();
        bad.pointer_mut(object).unwrap()[field] = "example".into();
        let (status, answer) = post(&addr, "/test/start", EXAMPLE, &bad);
        let error = answer["error"].as_str().unwrap_or_default();
        assert_eq!(status, 400, "{answer}");
        assert!(
            error.contains("unknown field") && error.contains(field),
            "{error}"
        );
    }
    assert_eq!(post(&addr, "/test/start", EXAMPLE, &good).0, 200);
}

/// The certificates of `scripts/gen-certs.sh`, which needs openssl.
#[test]
fn certificates_say_who_may_control_whom() {
    let dir = tempfile::tempdir().unwrap();
    let made = Command::new(GEN_CERTS)
        .arg(dir.path())
        .args(["agent.example", "192.0.2.1"])
        .output_in_time()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let file_of = |who: &str| match who {
        "agent" => "agent-agent.example".to_string(),
        who => who.to_string(),
    };
    let (ca, results) = (path("ca.crt"), path("results"));
    let files = |prefix: &str, who: &str| {
        [
            ("ca", ca.clone()),
            ("cert", path(&format!("{}.crt", file_of(who)))),
            ("key", path(&format!("{}.key", file_of(who)))),
        ]
        .into_iter()
        .flat_map(|(what, path)| [format!("--{prefix}-{what}"), path])
        .collect::<Vec<_>>()
    };

    // To an agent that lets every certificate of the CA in.
    let agent = Running::start(
        command(&["agent", "--listen", "0", "--cores", "1"]).args(files("tls", "agent")),
    );
    let addr = agent.addr("agent");
    assert!(addr.starts_with("0.0.0.0:"));
    let worker = format!("localhost:{}", addr.rsplit(':').next().unwrap());
    let target = recording::http();
    let url = format!("http://{}/", target.addr);
    let run = |who: &str| {
        command(&["leader", "--workers", &worker, "--url", &url, "--rps", "50"])
            .args(["--duration", "1s"])
            .args(files("tls", who))
            .output_in_time()
            .unwrap()
    };
    assert!(!run("agent").status.success(), "one agent controls another");
    assert!(target.requests().is_empty());
    let output = run("leader");
    assert!(output.status.success(), "{output:?}");

    // To the API of a leader.
    let mut args = daemon(&results, "0", &["--api-trusted-san", "leader"]);
    let api = files("api-tls", "agent");
    args.extend(api.iter().map(String::as_str));
    let leader = Running::start(&mut command(&args));
    let addr = leader.addr("leader API");
    let port = addr.rsplit(':').next().unwrap();
    let read = |name: &str| std::fs::read(path(name)).unwrap();
    let see = |identity: Option<&str>| {
        let ca = reqwest::Certificate::from_pem(&read("ca.crt")).unwrap();
        let mut builder = reqwest::blocking::Client::builder()
            .no_proxy()
            .add_root_certificate(ca);
        if let Some(who) = identity {
            let pem = [read(&format!("{who}.crt")), read(&format!("{who}.key"))].concat();
            builder = builder.identity(reqwest::Identity::from_pem(&pem).unwrap());
        }
        let url = format!("https://localhost:{port}/tests");
        builder
            .build()
            .unwrap()
            .get(url)
            .send()
            .map(|a| a.status().as_u16())
    };
    assert_eq!(see(Some("leader")).unwrap(), 200);
    assert!(see(None).is_err());
}
