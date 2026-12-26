//! Runs the real binary: whom its services let in, and what those can make it do.

mod clients;
mod common;
mod logins;

#[cfg(target_os = "linux")]
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clients::https;
use common::OutputInTime;
use logins::Logins;
use netanvil_certs::testing::{machine, Machine};
use netanvil_certs::{Clock, Files, Fingerprint, LeaderCa, Visitor};
use netanvil_login::roles;
use netanvil_proto::cluster::{PrepareRequest, TestRef, PROTOCOL_VERSION};
use netanvil_serve::{unix_seconds, Kind, Usage};
use netanvil_test_servers::recording;
use netanvil_types::config::TlsClientConfig;
use netanvil_types::{EventLogOutput, TestConfig};
use reqwest::blocking::Client;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use rustls::ClientConnection;
use serde_json::{json, Value};

/// With the certificates of the running test.
fn command(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"));
    command
        .args(args)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "debug,wasmtime=off,cranelift=off")
        .env("NETANVIL_CERTS", machine().dir().path());
    command
}

/// Somebody of this kind, with the certificate of the running test.
fn client(kind: Kind) -> Client {
    https(&machine().dir().files(kind))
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

    /// Wait until the log contains this.
    fn says(&self, expected: &str) {
        let started = Instant::now();
        while !self.log().contains(expected) {
            let log = self.log();
            assert!(started.elapsed() < Duration::from_secs(30), "{log}");
            std::thread::sleep(Duration::from_millis(20));
        }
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
fn failure(command: &mut Command) -> String {
    let output = command.output_in_time().unwrap();
    assert!(!output.status.success(), "{command:?} succeeded");
    String::from_utf8(output.stderr).unwrap()
}

/// By way of loopback.
fn url(addr: &str, path: &str) -> String {
    let port = addr.rsplit(':').next().unwrap();
    format!("https://127.0.0.1:{port}{path}")
}

/// The status of a GET.
fn get(client: &Client, addr: &str, path: &str) -> u16 {
    let answer = client.get(url(addr, path)).send().unwrap();
    answer.status().as_u16()
}

fn post(client: &Client, addr: &str, path: &str, body: &impl serde::Serialize) -> (u16, Value) {
    let answer = client.post(url(addr, path)).json(body).send().unwrap();
    (answer.status().as_u16(), answer.json().unwrap())
}

fn file(dir: &Path, name: &str, content: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    path.to_str().unwrap().into()
}

/// Arguments of a leader daemon that has no agents. It needs users.
fn daemon<'a>(results: &'a str, listen: &'a str, more: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["leader-server", "--workers", "127.0.0.1:1"];
    args.extend(["--results-dir", results, "--listen", listen]);
    args.extend(more);
    args
}

const AGENT: [&str; 5] = ["agent", "--listen", "127.0.0.1:0", "--cores", "1"];

/// A test of a target that does not answer.
const LONG_TEST: [&str; 9] = [
    "test",
    "--url",
    "http://127.0.0.1:1/",
    "--rps",
    "1",
    "--duration",
    "300s",
    "--cores",
    "1",
];

/// The same by way of this agent.
fn long_test_on(agent: &str) -> Vec<&str> {
    let mut args = vec!["leader", "--workers", agent];
    args.extend(&LONG_TEST[1..]);
    args
}

fn submission() -> Value {
    json!({
        "targets": ["http://127.0.0.1:1/"],
        "duration": "1s",
        "rate": {"type": "Static", "rps": 1.0},
    })
}

/// Everything that offers something, for somebody who has not made certificates.
#[test]
fn nothing_starts_without_certificates() {
    let home = tempfile::tempdir().unwrap();
    let results = home.path().join("results");
    let agent = AGENT.as_slice();
    let daemon = daemon(results.to_str().unwrap(), "127.0.0.1:0", &[]);
    let test = LONG_TEST.as_slice();
    let leader = long_test_on("127.0.0.1:1");
    let metrics = ["--metrics-port", "0"].as_slice();
    for (args, who, request) in [
        (agent.to_vec(), "the agent", "certs request <name"),
        (
            [agent, metrics].concat(),
            "the agent",
            "certs request <name",
        ),
        (
            daemon.clone(),
            "the API of the leader",
            "certs request --as server <name",
        ),
        (
            [&daemon, metrics].concat(),
            "the API of the leader",
            "certs request --as server <name",
        ),
        (
            [test, &["--api-port", "0"]].concat(),
            "the control API (--api-port)",
            "certs request --as server <name",
        ),
        (leader.clone(), "the leader", "certs request --as leader\n"),
        (
            [&leader, metrics].concat(),
            "the leader",
            "certs request --as leader\n",
        ),
    ] {
        let mut command = command(&args);
        command
            .env_remove("NETANVIL_CERTS")
            .env("HOME", home.path());
        let error = failure(&mut command);
        let expected = format!(
            "{who} needs certificates; there are none in {}/.config/netanvil or /etc/netanvil\n",
            home.path().display()
        );
        assert!(error.contains(&expected), "{args:?}: {error}");
        assert!(error.contains("netanvil-cli certs init\n"), "{error}");
        assert!(error.contains(request), "{error}");
    }
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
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
    let _logins = Logins::at(dir.path());
    let agent = Running::start(&mut command(&AGENT));
    let daemon = Running::start(&mut command(&daemon(results, "127.0.0.1:0", &[])));
    let test = Running::start(command(&LONG_TEST).args(["--api-port", "0"]));
    let workers = agent.addr("agent");
    let leader = Running::start(&mut command(&long_test_on(&workers)));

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

/// Nobody could use it, so it is a mistake.
#[test]
fn a_daemon_needs_users() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let results = results.to_str().unwrap();
    let list = dir.path().join("list.json");
    let list = list.to_str().unwrap();
    let default = format!("{results}/users.json");
    for (more, missing, option) in [
        (&[][..], default.as_str(), String::new()),
        (&["--users", list], list, format!(" --users {list}")),
    ] {
        let error = failure(&mut command(&daemon(results, "127.0.0.1:0", more)));
        let expected = format!("there is no list of users {missing}");
        assert!(error.contains(&expected), "{error}");
        let command = format!(
            "netanvil-cli users add --results-dir {results}{option} NAME --as operator \
             --ssh-key FILE.pub\n"
        );
        assert!(error.contains(&command), "{error}");
        assert!(!Path::new(results).exists());
    }
}

/// It offers nothing to anybody.
#[test]
fn a_test_on_this_machine_needs_no_certificates() {
    let home = tempfile::tempdir().unwrap();
    let target = recording::http();
    let url = format!("http://{}/", target.addr);
    let test = ["test", "--url", &url, "--rps", "50", "--cores", "1"];
    let mut command = command(&test);
    command
        .args(["--duration", "1s"])
        .env_remove("NETANVIL_CERTS")
        .env("HOME", home.path());
    let output = command.output_in_time().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!target.requests().is_empty());
}

/// Each says so before it does anything.
#[test]
fn tokens_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let daemon = daemon(results.to_str().unwrap(), "127.0.0.1:0", &[]);
    let leader = long_test_on("127.0.0.1:1");
    let test = [LONG_TEST.as_slice(), &["--api-port", "0"]].concat();
    for (args, variables) in [
        (AGENT.as_slice(), &["AGENT", "METRICS"][..]),
        (&leader, &["AGENT", "METRICS"]),
        (&daemon, &["AGENT", "API", "METRICS"]),
        (&test, &["API"]),
    ] {
        for name in variables {
            let variable = format!("NETANVIL_{name}_TOKEN");
            let error = failure(command(args).env(&variable, "example"));
            let expected = format!(
                "{variable} is set, and does not exist any more, so remove it: there are no tokens"
            );
            assert!(error.contains(&expected), "{args:?}: {error}");
            assert!(error.contains("netanvil-cli certs --help"), "{error}");
            assert!(error.contains("netanvil-cli users --help"), "{error}");
        }
    }
    for (args, option) in [
        (AGENT.as_slice(), "--agent-token-file"),
        (&leader, "--agent-token-file"),
        (&daemon, "--api-token-file"),
        (&test, "--api-token-file"),
    ] {
        let error = failure(command(args).args([option, "example"]));
        let expected =
            format!("{option} does not exist any more, so remove it: there are no tokens");
        assert!(error.contains(&expected), "{args:?}: {error}");
        assert!(error.contains("netanvil-cli certs --help"), "{error}");
        assert!(error.contains("netanvil-cli users --help"), "{error}");
    }
    assert!(!results.exists());
}

/// The defaults are ports without an address, which are for everybody with a
/// certificate.
#[test]
fn services_can_be_reached_from_other_machines() {
    for (service, port) in [("agent", "9090"), ("leader-server", "8080")] {
        let help = command(&[service, "--help"])
            .output_in_time()
            .unwrap()
            .stdout;
        let help = String::from_utf8(help).unwrap();
        assert!(help.contains(&format!("[default: {port}]")), "{help}");
    }
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().to_str().unwrap();
    let _logins = Logins::at(dir.path());
    let agent = ["agent", "--listen", "0", "--cores", "1"];
    let test = [LONG_TEST.as_slice(), &["--api-port", "0"]].concat();
    let metrics = ["--metrics-port", "0"];
    for (args, names) in [
        ([&agent[..], &metrics].concat(), &["agent", "metrics"][..]),
        (daemon(results, "0", &metrics), &["leader API", "metrics"]),
        (test, &["control API"]),
    ] {
        let service = Running::start(&mut command(&args));
        for name in names {
            let addr = service.addr(name);
            assert!(addr.starts_with("0.0.0.0:"), "{name}: {addr}");
        }
    }
}

/// Each side has to be what the other one expects, and of the same cluster.
#[test]
fn a_leader_and_an_agent_need_their_own_certificates() {
    let agent = Running::start(&mut command(&AGENT));
    let addr = agent.addr("agent");
    let target = recording::http();
    let url = format!("http://{}/", target.addr);
    let leader = ["leader", "--workers", &addr, "--url", &url, "--rps", "50"];
    let leader = [&leader[..], &["--duration", "1s"]].concat();
    let options = |files: &Files| {
        [
            ("--tls-ca", &files.trusted),
            ("--tls-cert", &files.certificate),
            ("--tls-key", &files.key),
        ]
        .into_iter()
        .flat_map(|(option, path)| [option.into(), path.as_os_str().to_owned()])
        .collect::<Vec<_>>()
    };
    let machine = machine();
    let own = |kind| machine.dir().files(kind);
    let other = Machine::new();
    let elsewhere = other.dir().files(Kind::Leader);
    let half = Files {
        trusted: machine.dir().trusted(),
        ..elsewhere.clone()
    };
    for (args, files, reason) in [
        (
            &leader[..],
            own(Kind::Operator),
            "this certificate is of kind operator (localhost), but has to be one of kind leader",
        ),
        (
            &leader,
            own(Kind::Agent),
            "this certificate is of kind agent (localhost), but has to be one of kind leader",
        ),
        (
            &AGENT,
            own(Kind::Leader),
            "this certificate is of kind leader (localhost), but has to be one of kind agent",
        ),
        (
            &leader,
            elsewhere,
            "this leader does not trust the CA of its certificate",
        ),
        (
            &leader,
            half,
            "it does not trust the CA of the certificate of this leader",
        ),
    ] {
        let error = failure(command(args).args(options(&files)));
        assert!(error.contains(reason), "{error}");
    }
    assert!(target.requests().is_empty());
    let mut leader = command(&leader);
    let output = leader.args(options(&own(Kind::Leader))).output_in_time();
    let output = output.unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!target.requests().is_empty());
}

/// The others have no decisions to record in a control trace.
fn adaptive_rate() -> Value {
    json!({ "type": "Adaptive",
        "bounds": {"min_rps": 20.0, "max_rps": 50.0},
        "constraints": [{
            "type": "Threshold",
            "id": "errors",
            "metric": "ErrorRate",
            "threshold": 50.0,
        }],
    })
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
        cores: 1,
        event_log: event_log.map(|dir| EventLogOutput {
            output_dir: dir.into(),
            sample_rate: 1.0,
        }),
        control_trace: control_trace.map(Into::into),
        ..Default::default()
    };
    let outside = dir.path().join("outside");
    let outside = outside.to_str().unwrap();
    let leader = client(Kind::Leader);
    let start = |addr: &str, config: &TestConfig| post(&leader, addr, "/test/start", config);

    let agent = Running::start(&mut command(&AGENT));
    let addr = agent.addr("agent");
    for name in [outside, "name"] {
        for config in [config(Some(name), None), config(None, Some(name))] {
            let (status, answer) = start(&addr, &config);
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
    let (status, answer) = start(&addr, &key);
    assert_eq!(status, 400);
    assert!(
        answer["error"].as_str().unwrap().contains("ca_cert"),
        "{answer}"
    );

    let agent =
        Running::start(command(&AGENT).args(["--artifact-dir", artifacts.to_str().unwrap()]));
    let addr = agent.addr("agent");
    for name in [outside, "../outside"] {
        let (status, _) = start(&addr, &config(Some(name), None));
        assert_eq!(status, 400);
    }
    assert!(!Path::new(outside).exists() && target.requests().is_empty());

    let both = config(Some("events"), Some("trace.jsonl"));
    let (status, answer) = start(&addr, &both);
    assert_eq!(status, 200, "{answer}");
    let started = Instant::now();
    while get(&leader, &addr, "/test/result") != 200 {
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
    let (status, answer) = start(&addr, &both);
    assert_eq!(status, 400, "{answer}");
}

#[test]
fn a_test_cannot_choose_files_of_a_leader() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let operator = https(&Logins::at(&results).files(Kind::Operator));
    let results = results.to_str().unwrap();
    let artifacts = dir.path().join("artifacts");
    let outside = dir.path().join("outside");
    let outside = outside.to_str().unwrap();
    let traced = |name: &str| {
        let mut spec = submission();
        spec["rate"] = adaptive_rate();
        spec["control_trace"] = name.into();
        spec
    };
    let refused = |addr: &str, spec: &Value| {
        let (status, answer) = post(&operator, addr, "/tests", spec);
        if status == 200 {
            return false;
        }
        assert_eq!(status, 400, "{answer}");
        // What is refused is the file or the URL, not anything else.
        let error = answer["error"].as_str().unwrap();
        let names = ["control_trace", "external metrics"];
        assert!(names.iter().any(|name| error.contains(name)), "{error}");
        assert!(!error.contains("no effect"), "{error}");
        true
    };
    let leader = Running::start(&mut command(&daemon(results, "127.0.0.1:0", &[])));
    let addr = leader.addr("leader API");
    assert!(refused(&addr, &traced(outside)));
    assert!(refused(&addr, &traced("name")));
    let mut metrics = submission();
    metrics["external_metrics"] = json!({"url": "http://127.0.0.1:1/", "field": "load"});
    assert!(!refused(&addr, &metrics));
    drop(leader);

    let more = [
        "--artifact-dir",
        artifacts.to_str().unwrap(),
        "--no-submitted-metrics-url",
    ];
    // Only a test that runs leaves a trace.
    let agent = Running::start(&mut command(&AGENT));
    let worker = agent.addr("agent");
    let mut args = daemon(results, "127.0.0.1:0", &more);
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
    let (status, answer) = post(&operator, &addr, "/tests", &named);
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

/// Everything the services answer to, with the permission that a client needs. `x`
/// stands for the ID of a test.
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
    ("POST", "/cluster/revoked", "DriveAgent"),
    ("GET", "/docs", "DriveAgent"),
    ("POST", "/stop", "DriveAgent"),
];

const LEADER_ROUTES: &Table = &[
    ("GET", "/health", "ReadMetrics"),
    ("GET", "/docs", "ReadTests"),
    ("GET", "/metrics/prometheus", "ReadMetrics"),
    ("GET", "/tests", "ReadTests"),
    ("GET", "/tests/x", "ReadTests"),
    ("GET", "/tests/x/result", "ReadTests"),
    ("GET", "/tests/x/metrics", "ReadTests"),
    ("GET", "/tests/x/controller", "ReadTests"),
    ("GET", "/agents", "ReadTests"),
    ("PUT", "/tests/x/signal", "PushSignal"),
    ("POST", "/tests", "SubmitTest"),
    // For a test of somebody else, `ControlAnyTest`.
    ("DELETE", "/tests/x", "ControlOwnTests"),
    ("PUT", "/tests/x/rate", "ControlOwnTests"),
    ("PUT", "/tests/x/hold", "ControlOwnTests"),
    ("DELETE", "/tests/x/hold", "ControlOwnTests"),
    ("PUT", "/tests/x/controller", "ControlOwnTests"),
];

/// Of a single test.
const TEST_ROUTES: &Table = &[
    ("GET", "/docs", "ReadTests"),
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

/// Of each port that has nothing else.
const METRICS_ROUTES: &Table = &[
    ("GET", "/metrics", "ReadMetrics"),
    ("GET", "/metrics/prometheus", "ReadMetrics"),
];

/// Who has which permission, where such a certificate counts, and with which words all
/// others are refused.
const PERMISSIONS: &[(&str, &[&str], &str)] = &[
    (
        "ReadMetrics",
        &["metrics", "viewer", "submitter", "operator"],
        "to read metrics you need",
    ),
    (
        "ReadTests",
        &["viewer", "submitter", "operator"],
        "to see all tests and their results you need",
    ),
    (
        "PushSignal",
        &["signal", "operator"],
        "to send signals that change the rate of a test you need",
    ),
    (
        "SubmitTest",
        &["submitter", "operator"],
        "to submit tests you need",
    ),
    (
        "SubmitPlugin",
        &["operator"],
        "to submit plugins that all agents then run you need",
    ),
    (
        "ControlOwnTests",
        &["submitter", "operator"],
        "to change and stop own tests you need",
    ),
    (
        "ControlAnyTest",
        &["operator"],
        "to change and stop all tests and see everything in them you need",
    ),
    ("DriveAgent", &["leader"], "to control every agent you need"),
];

/// Whose certificates count at an agent, at a test, and at a leader daemon.
/// All others may do nothing there, whatever the table above says.
const AT_AN_AGENT: &[&str] = &["leader", "metrics"];
const AT_A_TEST: &[&str] = &["metrics", "viewer", "signal", "operator"];
const AT_A_LEADER: &[&str] = &["metrics", "viewer", "signal", "submitter", "operator"];

fn has(kind: &str, permission: &str) -> bool {
    let entry = PERMISSIONS.iter().find(|(p, _, _)| *p == permission);
    entry.unwrap().1.contains(&kind)
}

fn refusal(permission: &str) -> &'static str {
    let entry = PERMISSIONS.iter().find(|(p, _, _)| *p == permission);
    entry.unwrap().2
}

#[test]
fn every_kind_of_client_has_its_permissions() {
    for kind in Kind::ALL {
        let mut known: Vec<_> = kind
            .permissions()
            .iter()
            .map(|p| format!("{p:?}"))
            .collect();
        let mut expected: Vec<_> = PERMISSIONS
            .iter()
            .filter(|(permission, _, _)| has(kind.as_str(), permission))
            .map(|(permission, _, _)| permission.to_string())
            .collect();
        known.sort();
        expected.sort();
        assert_eq!(known, expected, "{kind}");
    }
}

#[test]
fn every_route_is_in_a_table() {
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
                let path = route.path.replace("{id}", "x");
                format!("{} {path} {:?}", route.method, route.permission)
            })
            .collect();
        known.sort();
        added.sort();
        assert_eq!(added, known);
    }
}

/// A port of a running service.
struct Port {
    name: &'static str,
    addr: String,
    routes: &'static Table,
    /// The kinds of certificates that count here.
    counted: &'static [&'static str],
    /// If this service has users of its own, everybody else is nobody here.
    logins: Option<Rc<Logins>>,
}

impl Port {
    /// Somebody of this kind whom this service knows, if there is one.
    fn client(&self, kind: Kind) -> Option<Client> {
        match &self.logins {
            Some(logins) => roles()
                .any(|role| role == kind)
                .then(|| https(&logins.files(kind))),
            None => Some(client(kind)),
        }
    }
}

/// Every port that there is, and what keeps them open.
fn all_ports() -> (Vec<Port>, impl Sized) {
    let dir = tempfile::tempdir().unwrap();
    let metrics = ["--metrics-port", "0"].as_slice();
    let agent = Running::start(command(&AGENT).args(metrics));
    let logins = Rc::new(Logins::at(dir.path()));
    let daemon = daemon(dir.path().to_str().unwrap(), "127.0.0.1:0", metrics);
    let daemon = Running::start(&mut command(&daemon));
    let test = Running::start(command(&LONG_TEST).args(["--api-port", "0"]));
    // It needs an agent for as long as it runs.
    let other = Running::start(&mut command(&AGENT));
    let other_addr = other.addr("agent");
    let leader = long_test_on(&other_addr);
    let leader = Running::start(command(&leader).args(metrics));
    let port = |name, process: &Running, service, routes, counted| Port {
        name,
        addr: process.addr(service),
        routes,
        counted,
        logins: (counted == AT_A_LEADER).then(|| logins.clone()),
    };
    for process in [&agent, &daemon, &test, &leader] {
        // Only for those who ask for it.
        assert!(!process.log().contains("health listening"));
    }
    let ports = vec![
        port("agent", &agent, "agent", AGENT_ROUTES, AT_AN_AGENT),
        port(
            "metrics of an agent",
            &agent,
            "metrics",
            METRICS_ROUTES,
            AT_AN_AGENT,
        ),
        port(
            "leader-server",
            &daemon,
            "leader API",
            LEADER_ROUTES,
            AT_A_LEADER,
        ),
        port(
            "metrics of leader-server",
            &daemon,
            "metrics",
            METRICS_ROUTES,
            AT_A_LEADER,
        ),
        port("test", &test, "control API", TEST_ROUTES, AT_A_TEST),
        port(
            "metrics of leader",
            &leader,
            "metrics",
            METRICS_ROUTES,
            AT_A_TEST,
        ),
    ];
    (ports, (dir, agent, daemon, test, other, leader))
}

/// The status and the text of the answer to an empty object, or to nothing.
fn ask(client: &Client, addr: &str, method: &str, path: &str) -> (u16, String) {
    let has_body = !["GET", "HEAD", "DELETE"].contains(&method);
    let mut request = client.request(method.parse().unwrap(), url(addr, path));
    if has_body {
        request = request.json(&json!({}));
    }
    let answer = request.send().unwrap();
    (answer.status().as_u16(), answer.text().unwrap())
}

#[test]
fn every_route_needs_its_permission() {
    let mut kinds: Vec<_> = Kind::ALL
        .iter()
        .filter(|kind| kind.usage() == Usage::Client)
        .collect();
    // This one can stop everything.
    kinds.sort_by_key(|kind| **kind == Kind::Operator);
    let (ports, _running) = all_ports();
    for port in &ports {
        for kind in &kinds {
            let Some(client) = port.client(**kind) else {
                assert_eq!(**kind, Kind::Leader, "{}", port.name);
                continue;
            };
            let kind = kind.as_str();
            let counts = port.counted.contains(&kind);
            let may = |needed: &str| counts && has(kind, needed);
            let is_somebody = port.routes.iter().any(|(_, _, needed)| may(needed));
            let ask = |method, path| ask(&client, &port.addr, method, path);
            // Whoever may do nothing is refused, whatever there is.
            let absent = [
                ("PATCH", "/metrics/prometheus", 405),
                ("GET", "/no", 404),
                ("POST", "/no", 404),
            ];
            for (method, path, status) in absent {
                let expected = if is_somebody { status } else { 403 };
                let what = format!("{}: {method} {path} as {kind}", port.name);
                assert_eq!(ask(method, path).0, expected, "{what}");
            }
            for &(method, path, needed) in port.routes {
                let (status, text) = ask(method, path);
                let what = format!("{}: {method} {path} as {kind}: {status} {text}", port.name);
                if method == "GET" {
                    assert_eq!(ask("HEAD", path), (status, String::new()), "HEAD, {what}");
                }
                match may(needed) {
                    // The route itself has answered.
                    true => {
                        let has_no_test = path.contains("/x") || path == "/test/result";
                        assert!(!matches!(status, 401 | 403 | 405), "{what}");
                        assert!(status != 404 || has_no_test, "{what}");
                    }
                    false => {
                        assert_eq!(status, 403, "{what}");
                        assert!(text.contains(refusal(needed)), "{what}");
                    }
                }
            }
            // Nor does a port for metrics have anything else.
            if port.routes == METRICS_ROUTES && is_somebody {
                let all = [AGENT_ROUTES, LEADER_ROUTES, TEST_ROUTES].concat();
                for (method, path, _) in all {
                    if !path.starts_with("/metrics") {
                        let (status, _) = ask(method, path);
                        assert_eq!(status, 404, "{}: {method} {path}", port.name);
                    }
                }
            }
        }
    }
}

/// Everything that a document refers to, as paths within it.
fn references(document: &Value, found: &mut Vec<String>) {
    match document {
        Value::Object(fields) => {
            let reference = fields.get("$ref").and_then(Value::as_str);
            found.extend(reference.map(|r| r.trim_start_matches('#').to_owned()));
            fields.values().for_each(|field| references(field, found));
        }
        Value::Array(items) => items.iter().for_each(|item| references(item, found)),
        _ => {}
    }
}

#[test]
fn a_service_describes_all_that_it_has() {
    let (ports, _running) = all_ports();
    let has_page = |port: &&Port| port.routes.iter().any(|(_, path, _)| *path == "/docs");
    let mut titles = Vec::new();
    for port in ports.iter().filter(has_page) {
        let Port {
            name, addr, routes, ..
        } = port;
        let kind = match *name {
            "agent" => Kind::Leader,
            _ => Kind::Operator,
        };
        // A leader daemon knows only its own users.
        let client = port.client(kind).unwrap();
        let (status, page) = ask(&client, addr, "GET", "/docs");
        assert_eq!(status, 200, "{name}: {page}");
        let (_, title) = page.split_once("<title>").unwrap();
        titles.push(title.split_once("</title>").unwrap().0.to_owned());
        let (_, document) = page.split_once("}'>").unwrap();
        let document = serde_json::Deserializer::from_str(document).into_iter::<Value>();
        let document = document.into_iter().next().unwrap().unwrap();

        let mut names = Vec::new();
        for (method, path, _) in *routes {
            if *path == "/docs" {
                continue;
            }
            let documented = format!("{path}/").replace("/x/", "/{id}/");
            let operations = &document["paths"][documented.trim_end_matches('/')];
            let operation = &operations[method.to_lowercase()];
            let what = format!("{name}: {method} {path}: {operation}");
            assert!(operation["summary"].is_string(), "{what}");
            assert!(operation["responses"]["200"].is_object(), "{what}");
            let parameters = operation["parameters"].as_array();
            let is_id = |p: &Value| p["name"] == "id" && p["in"] == "path";
            let has_id = parameters.is_some_and(|all| all.iter().any(is_id));
            assert_eq!(has_id, documented.contains("{id}"), "{what}");

            // Refused before a handler sees it, but like everything else.
            let mut wrong = vec![path.replace("/x", "/%ff")];
            if parameters.is_some_and(|all| all.iter().any(|p| p["name"] == "limit")) {
                wrong.push(format!("{path}?limit=x"));
            }
            for wrong in wrong.iter().filter(|wrong| wrong != path) {
                let (status, text) = ask(&client, addr, method, wrong);
                assert_eq!(status, 400, "{method} {wrong}: {text}");
                let answer: Value = serde_json::from_str(&text).expect(&text);
                assert_eq!(answer["ok"], false, "{method} {wrong}: {text}");
                assert!(operation["responses"]["400"].is_object(), "{what}");
            }
            names.push(operation["operationId"].as_str().unwrap());
        }
        let count = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), count, "{name}: {names:?}");

        let schemas = document["components"]["schemas"].as_object().unwrap();
        let undescribed = schemas.iter().filter(|(name, schema)| {
            let is_of_rust = ["BTreeMap", "Vec"].contains(&name.as_str());
            !is_of_rust && !schema["description"].is_string()
        });
        let undescribed: Vec<_> = undescribed.map(|(name, _)| name).collect();
        assert!(undescribed.is_empty(), "{name}: {undescribed:?}");

        let mut referred = Vec::new();
        references(&document, &mut referred);
        assert!(!referred.is_empty());
        for reference in referred {
            assert!(
                document.pointer(&reference).is_some(),
                "{name}: {reference}"
            );
        }
    }
    titles.sort();
    let of = |name| format!("NetAnvil: {name}");
    assert_eq!(titles, ["a running test", "agent", "leader"].map(of));
}

/// The CA of the cluster has signed them, but nobody knows what for.
#[test]
fn a_certificate_that_is_not_clear_opens_nothing() {
    let machine = machine();
    let both = ["netanvil:operator:x", "netanvil:leader:x"];
    let odd = [
        // Agents had such ones before there were marks.
        (&[][..], None, "does not say who has it"),
        (&[], Some(Usage::Client), "does not say who has it"),
        (&both[..1], None, "does not say that it is for a client"),
        (&both, Some(Usage::Client), "more than one mark"),
        (&["netanvil:king:x"], Some(Usage::Client), "is not a mark"),
        (
            &["netanvil:operator:"],
            Some(Usage::Client),
            "is not a mark",
        ),
    ];
    let odd = odd.into_iter().enumerate().map(|(i, (marks, usage, why))| {
        let files = machine.odd(&format!("odd-{i}"), marks, usage);
        (https(&files), why)
    });
    let odd: Vec<_> = odd.collect();
    let (ports, _running) = all_ports();
    for port in &ports {
        for (client, why) in &odd {
            let what = [("GET", "/metrics/prometheus"), ("POST", "/no")];
            // The last one does the most.
            let (method, path, _) = port.routes.last().unwrap();
            for (method, path) in what.into_iter().chain([(*method, *path)]) {
                let request = client.request(method.parse().unwrap(), url(&port.addr, path));
                let answer = request.send();
                if port.logins.is_some() {
                    // It has another CA for its users, and does not even look at them.
                    let error = format!("{:?}", answer.unwrap_err());
                    assert!(error.contains("UnknownCA"), "{}: {error}", port.name);
                    continue;
                }
                let answer = answer.unwrap();
                assert_eq!(answer.status().as_u16(), 403, "{}: {why}", port.name);
                let answer = answer.text().unwrap();
                assert!(answer.contains(why), "{}: {answer}", port.name);
            }
        }
    }
}

/// These do not even get an answer.
#[test]
fn nobody_else_can_talk_to_any_port() {
    let machine = machine();
    let own = machine.dir();
    // It believes the services, but they do not know its CA.
    let stranger = Machine::new();
    let stranger = Files {
        trusted: own.trusted(),
        ..stranger.dir().files(Kind::Operator)
    };
    let pem = std::fs::read(own.trusted()).unwrap();
    let ca = Fingerprint::of(&CertificateDer::from_pem_slice(&pem).unwrap());
    let pem = reqwest::Certificate::from_pem(&pem).unwrap();
    let nobody = Client::builder().no_proxy().add_root_certificate(pem);
    let refused = [
        (nobody.build().unwrap(), "CertificateRequired"),
        (https(&stranger), "UnknownCA"),
        (client(Kind::Agent), "UnsupportedCertificate"),
        (client(Kind::Server), "UnsupportedCertificate"),
    ];
    let (ports, _running) = all_ports();
    let logins = ports.iter().find_map(|port| port.logins.clone()).unwrap();
    let users: Vec<_> = roles().map(|role| https(&logins.files(role))).collect();
    let of_the_cluster = Kind::ALL
        .iter()
        .filter(|kind| kind.usage() == Usage::Client);
    let of_the_cluster: Vec<_> = of_the_cluster.map(|kind| client(*kind)).collect();
    for port in &ports {
        // What is good at the one is no use at the other, whatever it says.
        let others = match port.logins {
            Some(_) => &of_the_cluster,
            None => &users,
        };
        let others = others.iter().map(|client| (client, "UnknownCA"));
        let refused = refused.iter().map(|(client, alert)| (client, *alert));
        for (client, alert) in refused.chain(others) {
            let answer = client.get(url(&port.addr, "/metrics/prometheus")).send();
            let error = format!("{:?}", answer.unwrap_err());
            assert!(error.contains(alert), "{}: {error}", port.name);
        }
        // There is one place to log in.
        let visitor = Visitor::new(LeaderCa::Fingerprint(ca), Clock::system());
        let server = "localhost".try_into().unwrap();
        let mut tls = ClientConnection::new(visitor.config(), server).unwrap();
        let mut stream = TcpStream::connect(&port.addr).unwrap();
        let handshake = tls.complete_io(&mut stream);
        let expected = port.name == "leader-server";
        assert_eq!(handshake.is_ok(), expected, "{}: {handshake:?}", port.name);

        let plain = url(&port.addr, "/metrics/prometheus").replace("https", "http");
        let answer = client(Kind::Operator).get(plain).send().unwrap();
        assert_eq!(answer.status().as_u16(), 400, "{}", port.name);
    }
}

/// So that somebody can be woken up before that.
#[test]
fn every_port_tells_when_its_certificates_end() {
    let own = machine().dir().own().unwrap().into_iter();
    let ends: Vec<_> = own
        .map(|one| one.unwrap())
        .map(|one| (one.mark.kind, unix_seconds(one.until)))
        .collect();
    let (ports, _running) = all_ports();
    for port in &ports {
        let kinds: &[Kind] = match port.name {
            "agent" | "metrics of an agent" => &[Kind::Agent],
            "test" => &[Kind::Server],
            // It is also a client of its agents.
            _ => &[Kind::Server, Kind::Leader],
        };
        let address = url(&port.addr, "/metrics/prometheus");
        let prometheus = port.client(Kind::Metrics).unwrap();
        let answer = prometheus.get(address).send().unwrap();
        let answer = answer.text().unwrap();
        let name = "netanvil_certificate_end_timestamp_seconds";
        let shown = answer.lines().filter(|line| line.starts_with(name));
        let expected = kinds.iter().map(|kind| {
            let (_, end) = ends.iter().find(|(one, _)| one == kind).unwrap();
            format!("{name}{{kind=\"{kind}\"}} {end}")
        });
        let (shown, expected): (Vec<_>, Vec<_>) = (shown.collect(), expected.collect());
        assert_eq!(shown, expected, "{}", port.name);
    }
}

/// Nobody can switch that off.
#[test]
fn a_daemon_writes_down_who_wants_to_change_something() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let logins = Logins::at(&results);
    let client = |kind| https(&logins.files(kind));
    let in_results = results.join("audit.jsonl");
    let elsewhere = dir.path().join("elsewhere");
    let results = results.to_str().unwrap();
    let list = std::fs::read_to_string(format!("{results}/users.json")).unwrap();
    let metrics = ["--metrics-port", "0"];
    let option = [&metrics[..], &["--audit-log", elsewhere.to_str().unwrap()]].concat();
    for (more, path) in [(&metrics[..], &in_results), (&option, &elsewhere)] {
        let daemon = Running::start(&mut command(&daemon(results, "127.0.0.1:0", more)));
        let api = daemon.addr("leader API");
        for (kind, status) in [
            (Kind::Submitter, 200),
            (Kind::Viewer, 403),
            (Kind::Signal, 403),
        ] {
            // The other port has the same record.
            let answer = match kind {
                Kind::Signal => {
                    let metrics = daemon.addr("metrics");
                    get(&client(kind), &metrics, "/metrics/prometheus")
                }
                _ => post(&client(kind), &api, "/tests", &submission()).0,
            };
            assert_eq!(answer, status);
            // The answer comes after the line.
            let lines = std::fs::read_to_string(path).unwrap();
            let last = lines.lines().last().unwrap();
            let line: Value = serde_json::from_str(last).unwrap();
            assert_eq!(line["kind"], kind.as_str());
            assert_eq!(line["status"], status);
            // Somebody else can get the same name later, but not this.
            let id = line["user"].as_str().unwrap();
            assert!(list.contains(&format!("\"{id}\"")), "{line}");
            daemon.says(&format!("audit: {last}"));
        }
        let file = std::fs::metadata(path).unwrap();
        assert_eq!(file.permissions().mode() & 0o777, 0o600);
        let lines = std::fs::read_to_string(path).unwrap();
        assert_eq!(lines.lines().count(), 3, "{lines}");
    }

    // A directory is not a file.
    let args = daemon(results, "127.0.0.1:0", &["--audit-log", results]);
    let error = failure(&mut command(&args));
    let expected = format!("cannot write the audit log {results}");
    assert!(error.contains(&expected), "{error}");
}

/// With or without the certificate of somebody who is known elsewhere.
#[test]
fn the_log_of_an_agent_says_whom_it_has_refused() {
    let agent = Running::start(&mut command(&AGENT));
    let info = url(&agent.addr("agent"), "/info");
    let answer = client(Kind::Operator).get(&info).send().unwrap();
    assert_eq!(answer.status().as_u16(), 403);
    let ca = std::fs::read(machine().dir().trusted()).unwrap();
    let ca = reqwest::Certificate::from_pem(&ca).unwrap();
    let nobody = Client::builder().no_proxy().add_root_certificate(ca);
    nobody.build().unwrap().get(&info).send().unwrap_err();
    agent.says("there was no certificate");
    let log = agent.log();
    let lines = log.lines().filter_map(|line| line.split_once(" audit: "));
    let lines: Vec<Value> = lines
        .map(|(_, line)| serde_json::from_str(line).unwrap())
        .collect();
    let seen = lines.iter().map(|line| (&line["kind"], &line["status"]));
    let expected = [(json!("operator"), json!(403)), (json!(null), json!(null))];
    assert!(
        seen.eq(expected.iter().map(|(kind, status)| (kind, status))),
        "{log}"
    );
}

/// Everybody can ask it, so there must not be anything else.
#[test]
fn a_health_port_only_says_whether_a_service_works() {
    let dir = tempfile::tempdir().unwrap();
    let health = ["--health-listen", "127.0.0.1:0"];
    let agent = Running::start(command(&AGENT).args(health));
    let addr = agent.addr("agent");
    let results = dir.path().to_str().unwrap();
    let operator = https(&Logins::at(dir.path()).files(Kind::Operator));
    let mut daemon = vec!["leader-server", "--workers", &addr];
    daemon.extend(["--results-dir", results, "--listen", "127.0.0.1:0"]);
    let daemon = Running::start(command(&daemon).args(health));

    // One test keeps the agent busy, and another one waits for its end.
    let api = daemon.addr("leader API");
    for _ in 0..2 {
        let mut test = submission();
        test["duration"] = "300s".into();
        assert_eq!(post(&operator, &api, "/tests", &test).0, 200);
    }
    let leader = client(Kind::Leader);
    agent.says("test started");

    let anybody = Client::builder().no_proxy().build().unwrap();
    for service in [&agent, &daemon] {
        let addr = service.addr("health");
        let ask = |method: &str, path: &str| {
            let request = anybody.request(method.parse().unwrap(), format!("http://{addr}{path}"));
            let answer = request.send().unwrap();
            let mut headers: Vec<_> = answer.headers().keys().map(|h| h.to_string()).collect();
            headers.sort();
            assert_eq!(headers, ["connection", "content-length"]);
            (answer.status().as_u16(), answer.text().unwrap())
        };
        assert_eq!(ask("GET", "/health"), (200, "ok".into()));
        for (method, path, _) in [AGENT_ROUTES, LEADER_ROUTES, TEST_ROUTES].concat() {
            if (method, path) != ("GET", "/health") {
                assert_eq!(ask(method, path), (404, String::new()), "{method} {path}");
            }
        }
        // Nor does a certificate change that.
        let answer = leader.get(format!("https://{addr}/health")).send();
        assert!(answer.unwrap_err().is_connect());
    }
    let state = leader
        .get(url(&agent.addr("agent"), "/info"))
        .send()
        .unwrap();
    assert_eq!(state.json::<Value>().unwrap()["state"], "Running");
    let waiting = operator.get(url(&api, "/tests?status=queued")).send();
    let waiting = waiting.unwrap().json::<Value>().unwrap();
    assert_eq!(waiting["tests"].as_array().unwrap().len(), 1, "{waiting}");

    let taken = agent.addr("health");
    let error = failure(command(&AGENT).args(["--health-listen", &taken]));
    let expected = format!("cannot listen on --health-listen {taken}");
    assert!(error.contains(&expected), "{error}");
}

#[test]
fn a_leader_cannot_choose_files_of_an_agent() {
    let agent = Running::start(&mut command(&AGENT));
    let addr = agent.addr("agent");
    let leader = client(Kind::Leader);
    let prepare = |request: &PrepareRequest| post(&leader, &addr, "/cluster/prepare", request);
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
    let (status, answer) = prepare(&request);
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
    let (status, answer) = prepare(&request);
    assert_eq!(status, 400, "{answer}");
    assert!(answer["error"].as_str().unwrap().contains("ca_cert"));
    request.config.tls_client = None;
    let (status, answer) = prepare(&request);
    assert_eq!(status, 200, "{answer}");
}

/// An HTTPS server that only answers clients with a certificate of its CA.
/// Returns its address and the number of answers.
fn https_server(tls: Arc<rustls::ServerConfig>) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let answers = Arc::new(AtomicUsize::new(0));
    let count = answers.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (tls, count) = (tls.clone(), count.clone());
            std::thread::spawn(move || {
                let connection = rustls::ServerConnection::new(tls).unwrap();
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

/// The middle of a key, which is the same however it is quoted.
fn part_of(key: &str) -> &str {
    &key.lines().nth(1).unwrap()[..24]
}

/// The CA, certificate and key for a target are part of the test, so an agent
/// needs no files. Nobody finds them in its log, nor its own key.
#[test]
fn an_agent_uses_the_certificates_in_a_test() {
    // The target has a CA of its own.
    let of_target = Machine::new();
    let (target, answers) = https_server(of_target.access(Kind::Server).tls.config());
    let Files {
        trusted,
        certificate,
        key: key_file,
    } = of_target.dir().files(Kind::Operator);
    let read = |path: &Path| std::fs::read_to_string(path).unwrap();
    let key = read(&key_file);
    let secret = part_of(&key);
    let own_key = read(&machine().dir().key(Kind::Agent));
    let config = |tls: TlsClientConfig| TestConfig {
        targets: vec![format!("https://localhost:{}/", target.port())],
        duration: Duration::from_secs(1),
        rate: netanvil_types::RateConfig::Static { rps: 50.0 },
        cores: 1,
        tls_client: Some(tls),
        ..Default::default()
    };
    let good = TlsClientConfig {
        ca_cert: Some(read(&trusted)),
        client_cert: Some(read(&certificate)),
        client_key: Some(key.clone()),
        ..Default::default()
    };
    let agent = Running::start(command(&AGENT).env("RUST_LOG", "trace,wasmtime=off,cranelift=off"));
    let addr = agent.addr("agent");
    let leader = client(Kind::Leader);

    let start = |config: &Value| {
        let (status, answer) = post(&leader, &addr, "/test/start", config);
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
    while get(&leader, &addr, "/test/result") != 200 {
        assert!(started.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(50));
    }
    let result = leader.get(url(&addr, "/test/result")).send();
    let result: Value = result.unwrap().json().unwrap();
    assert_eq!(result["total_errors"], 0, "{result}");
    assert!(result["total_requests"].as_u64().unwrap() > 30, "{result}");
    assert!(answers.load(Ordering::SeqCst) > 30);
    let keeps_secrets = || {
        let log = agent.log();
        !log.contains(secret) && !log.contains(part_of(&own_key))
    };
    assert!(keeps_secrets(), "the log contains a key");

    // The same by way of a leader, which reads the files.
    let before = answers.load(Ordering::SeqCst);
    let target = format!("https://localhost:{}/", target.port());
    let output = command(&["leader", "--workers", &addr, "--url", &target])
        .args(["--rps", "50", "--duration", "1s", "--target-ca"])
        .args([&trusted, Path::new("--target-cert"), &certificate])
        .args([Path::new("--target-key"), &key_file])
        .output_in_time()
        .unwrap();
    let said = [output.stdout, output.stderr].concat();
    let said = String::from_utf8_lossy(&said);
    assert!(output.status.success(), "{said}");
    assert!(!said.contains(secret) && keeps_secrets());
    assert!(answers.load(Ordering::SeqCst) > before + 30, "{said}");
}

/// The key only gets to the agents, and nobody finds it on the leader.
#[test]
fn a_submitted_test_can_have_certificates_for_its_target() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let of_target = Machine::new();
    let (target, answers) = https_server(of_target.access(Kind::Server).tls.config());
    let files = of_target.dir().files(Kind::Operator);
    let read = |path: &Path| std::fs::read_to_string(path).unwrap();
    let key = read(&files.key);
    let secret = part_of(&key);
    let agent = Running::start(&mut command(&AGENT));
    let worker = agent.addr("agent");
    let operator = https(&Logins::at(&results).files(Kind::Operator));
    let mut args = daemon(results.to_str().unwrap(), "127.0.0.1:0", &[]);
    args[2] = &worker;
    let daemon = Running::start(&mut command(&args));
    let addr = daemon.addr("leader API");
    let test = json!({
        "targets": [format!("https://localhost:{}/", target.port())],
        "duration": "1s",
        "rate": {"type": "Static", "rps": 50.0},
        "cores": 1,
        "tracked_response_headers": ["X-Cache"],
        "check_md5": true,
        "tls_client": {
            "ca_cert": read(&files.trusted),
            "client_cert": read(&files.certificate),
            "client_key": key,
        },
    });
    let (status, answer) = post(&operator, &addr, "/tests", &test);
    assert_eq!(status, 200, "{answer}");
    let id = answer["test"]["id"].as_str().unwrap().to_owned();
    let see = |path: &str| {
        let answer = operator.get(url(&addr, path)).send().unwrap();
        let answer = answer.text().unwrap();
        assert!(!answer.contains(secret), "{answer}");
        serde_json::from_str::<Value>(&answer).unwrap()
    };
    let started = Instant::now();
    let info = loop {
        let info = see(&format!("/tests/{id}"));
        if ["completed", "failed"].contains(&info["status"].as_str().unwrap()) {
            break info;
        }
        assert!(started.elapsed() < Duration::from_secs(30), "{info}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(info["status"], "completed", "{info}");
    let answer = see(&format!("/tests/{id}/result"));
    let result = &answer["result"];
    assert_eq!(result["total_errors"], 0, "{answer}");
    assert_eq!(result["verdict"]["passed"], true, "{result}");
    assert!(answers.load(Ordering::SeqCst) > 30);
    assert!(!daemon.log().contains(secret) && !agent.log().contains(secret));
    drop(daemon);

    let mut stored = 0;
    let files = std::fs::read_dir(&results).unwrap();
    let files = files.map(|file| file.unwrap().path());
    // The other one is the CA for users.
    for file in files.filter(|file| file.is_file()) {
        let text = std::fs::read_to_string(file).unwrap();
        assert!(!text.contains(secret), "{text}");
        stored += usize::from(text.contains("[not stored]"));
    }
    assert_eq!(stored, 1);
}

#[test]
fn unknown_options_of_a_test_are_errors() {
    let agent = Running::start(&mut command(&AGENT));
    let addr = agent.addr("agent");
    let leader = client(Kind::Leader);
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
        let (status, answer) = post(&leader, &addr, "/test/start", &bad);
        let error = answer["error"].as_str().unwrap_or_default();
        assert_eq!(status, 400, "{answer}");
        assert!(
            error.contains("unknown field") && error.contains(field),
            "{error}"
        );
    }
    assert_eq!(post(&leader, &addr, "/test/start", &good).0, 200);
}
