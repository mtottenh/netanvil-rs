//! Runs the real binary the way a script does: what is on stdout, and what the
//! exit code says.

mod clients;
mod logins;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::ops::RangeInclusive;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};

use clients::https;
use logins::Logins;
use netanvil_agent::AgentServer;
use netanvil_certs::testing::machine;
use netanvil_serve::Kind;
use netanvil_test_servers::json;
use netanvil_test_servers::recording::{self, Recording};
use serde_json::Value;

/// Every test has a spinning timer thread, so tests that ran at the same time
/// would starve each other.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// `args` are separated by spaces. The certificates are those of the running test.
/// The log is as verbose as possible, so that everything shows that goes to the
/// wrong place.
fn cli(args: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"));
    command
        .args(args.split_whitespace())
        .env("RUST_LOG", "debug,wasmtime=off,cranelift=off")
        .env("NETANVIL_CERTS", machine().dir().path())
        .env_remove("NETANVIL_REDIS_PASSWORD");
    with_interrupt(&mut command, libc::SIG_DFL);
    command
}

/// What SIGINT does when the command starts. Whoever runs these tests in the background
/// may ignore it.
fn with_interrupt(command: &mut Command, action: libc::sighandler_t) {
    use std::os::unix::process::CommandExt;
    let set = move || {
        for (signal, action) in [(libc::SIGINT, action), (libc::SIGTERM, libc::SIG_DFL)] {
            // SAFETY: this may be called between fork and exec.
            unsafe { libc::signal(signal, action) };
        }
        Ok(())
    };
    // SAFETY: see above. Nothing is allocated.
    unsafe { command.pre_exec(set) };
}

/// A signal that arrives sooner after the first one is the same.
const ANOTHER: std::time::Duration = std::time::Duration::from_millis(300);

struct Ended {
    /// As a shell sees it: 130 and 143 for SIGINT and SIGTERM.
    code: i32,
    stdout: String,
    stderr: String,
}

impl Ended {
    fn new(output: Output) -> Self {
        Self {
            code: output.status.code().unwrap_or_else(|| {
                use std::os::unix::process::ExitStatusExt;
                128 + output.status.signal().unwrap()
            }),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    /// The one document that has to be on stdout.
    fn json(&self) -> Value {
        json::read(&self.stdout).unwrap_or_else(|e| panic!("{e}: {:?}", self.stdout))
    }
}

fn run(args: &str) -> Ended {
    Ended::new(cli(args).output().unwrap())
}

fn start_agent(artifacts: Option<&std::path::Path>) -> String {
    start_agent_with(1, artifacts)
}

fn start_agent_with(cores: usize, artifacts: Option<&std::path::Path>) -> String {
    let access = machine().access(Kind::Agent);
    let mut server = AgentServer::new("127.0.0.1:0", cores, None, access).unwrap();
    if let Some(dir) = artifacts {
        server.set_artifact_dir(dir.into());
    }
    let addr = server.local_addr().unwrap().to_string();
    std::thread::spawn(move || server.run());
    addr
}

/// The same test on this machine and on an agent.
fn both_ways(server: &Recording, more: &str) -> [String; 2] {
    let test = format!(
        "--url http://{}/p --rps 50 --duration 1s --cores 1 {more}",
        server.addr
    );
    let agent = start_agent(None);
    [
        format!("test {test}"),
        format!("leader --workers {agent} {test}"),
    ]
}

#[test]
fn criteria_decide_the_exit_code() {
    let _alone = alone();
    let server = recording::http();
    for (criteria, code) in [
        (&[][..], 0),
        (&["error-rate <= 0", "latency-p99 < 5000", "rps > 20"], 0),
        (&["rps > 20", "requests > 100000"], 3),
    ] {
        for args in both_ways(&server, "--output json") {
            let mut command = cli(&args);
            for criterion in criteria {
                command.args(["--require", criterion]);
            }
            let ended = Ended::new(command.output().unwrap());
            assert_eq!(ended.code, code, "{args} {criteria:?}: {}", ended.stderr);
            let result = ended.json();
            // The fields that scripts have always used.
            assert!(result["total_requests"].as_u64().unwrap() > 20, "{result}");
            assert!(result["error"].is_null(), "{result}");
            let verdict = &result["verdict"];
            assert_eq!(verdict["passed"], code == 0, "{verdict}");
            let judged = verdict["criteria"].as_array().unwrap();
            // The first is that any request succeeded.
            for (judged, criterion) in judged[1..].iter().zip(criteria) {
                assert_eq!(judged["criterion"], *criterion);
                assert!(judged["actual"].is_number(), "{judged}");
            }
            assert_eq!(judged.len(), criteria.len() + 1);
            if code == 3 {
                assert_eq!(judged[1]["met"], true);
                assert_eq!(judged[2]["met"], false);
                assert!(ended.stderr.contains("Not met: requests > 100000"));
            }
        }
    }
}

/// The paths of all values, with their types.
fn shape(value: &Value, path: &str, found: &mut BTreeMap<String, &'static str>) {
    let kind = match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "text",
        Value::Array(items) => {
            for item in items {
                shape(item, &format!("{path}[]"), found);
            }
            "list"
        }
        Value::Object(fields) => {
            for (name, value) in fields {
                shape(value, &format!("{path}.{name}"), found);
            }
            "object"
        }
    };
    found.insert(path.into(), kind);
}

/// Whoever reads one can read the other.
#[test]
fn test_and_leader_have_results_of_the_same_form() {
    let _alone = alone();
    let server = recording::http();
    // Nobody listens at the second target.
    let results = both_ways(&server, "--url http://127.0.0.1:1/ --output json").map(|args| {
        let ended = run(&args);
        assert_eq!(ended.code, 0, "{}", ended.stderr);
        ended.json()
    });
    let shapes = results.each_ref().map(|result| {
        let mut found = BTreeMap::new();
        shape(result, "", &mut found);
        // What a machine warns about and which signals there are is chance.
        found.retain(|path, _| !path.starts_with(".warnings") && !path.contains("_signals[]"));
        found
    });
    let [test, leader] = &shapes;
    let of_agent: BTreeMap<_, _> = leader
        .iter()
        .filter_map(|(path, kind)| Some((path.strip_prefix(".agents[]")?, *kind)))
        .filter(|(path, _)| !path.starts_with(".warnings"))
        .collect();
    let unknown_of_all = [
        ".saturation.cpu_affinity_ratio",
        ".saturation.tcp_rtt_mean_ms",
        ".saturation.tcp_rtt_max_ms",
        ".saturation.tcp_retransmit_ratio",
    ];
    let only = |path: &str, names: &[&str]| names.contains(&path);
    for (path, kind) in test {
        // Whether anything was sampled is chance.
        let is_sampled = only(path, &unknown_of_all);
        let is_same = |other: Option<&&str>| other == Some(kind) || is_sampled && other.is_some();
        assert!(is_same(leader.get(path)), "{path} of the leader");
        if !path.starts_with(".verdict") && !only(path, &[".format_version", ""]) {
            assert!(is_same(of_agent.get(path.as_str())), "{path} of an agent");
        }
    }
    for path in leader.keys().filter(|path| !path.starts_with(".agents")) {
        assert!(test.contains_key(path), "only the leader has {path}");
    }
    for path in of_agent.keys() {
        let own = ["", ".id", ".addr", ".certificate", ".status", ".target_rps"];
        assert!(test.contains_key(*path) || only(path, &own), "{path}");
    }
    assert!(test.len() > 70, "{}", test.len());
    assert_eq!(test[".first_errors[].message"], "text");
}

/// Answers each request after 100 ms, any number of them at once.
fn slow_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                while let Ok(1..) = stream.read(&mut [0; 4096]) {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
                    if stream.write_all(reply).is_err() {
                        return;
                    }
                }
            });
        }
    });
    addr
}

/// Every worker has one connection, and twice as many requests as that can carry.
#[test]
fn waits_for_connections_are_shown_with_and_without_a_leader() {
    let _alone = alone();
    let test = format!(
        "--url http://{}/ --duration 2s --cores 1 --max-connections 1",
        slow_server()
    );
    let agents = [start_agent(None), start_agent(None)].join(",");
    let leader = format!("leader --workers {agents} --rps 40 {test}");
    for args in [format!("test --rps 20 {test}"), leader.clone()] {
        let result = run(&format!("{args} --output json")).json();
        let s = &result["saturation"];
        let signals = s["client_signals"].as_array().unwrap();
        assert!(signals.contains(&"TooFewConnections".into()), "{s}");
        // Requests may also start late if the machine is busy.
        if signals.len() == 1 {
            assert_eq!(s["assessment"], "WaitedForConnections", "{s}");
        }
        let number = |name: &str| s[name].as_f64().unwrap_or_else(|| panic!("{name}: {s}"));
        for name in ["service_time_usual_ms", "service_time_mean_ms"] {
            assert!((95.0..250.0).contains(&number(name)), "{name}: {s}");
        }
        let (mean, max) = (
            number("connection_wait_mean_ms"),
            number("connection_wait_max_ms"),
        );
        assert!(100.0 < mean && mean < max, "{s}");
        assert!(number("connection_wait_ratio") > 0.5, "{s}");
    }
    let report = run(&leader).stdout;
    for line in [
        "  Wait for a connection (part of the latency):\n",
        " usual, ",
        "WAITS FOR CONNECTIONS — ",
    ] {
        assert!(report.contains(line), "{line} is not in {report}");
    }
}

/// Without a debugger or the log of the target.
#[test]
fn the_first_error_of_a_kind_is_in_the_result_and_once_in_the_log() {
    let _alone = alone();
    let server = recording::http();
    let options = "--url http://127.0.0.1:1/ --control-interval 1s";
    for args in both_ways(&server, options) {
        // Every control interval has errors.
        let args = args.replace("--duration 1s", "--duration 3s");
        let ended = run(&args);
        assert_eq!(ended.code, 0, "{}", ended.stderr);
        let (_, message) = ended.stdout.split_once("first: ").expect(&ended.stdout);
        let message = message.lines().next().unwrap();
        assert!(message.contains("onnection refused"), "{message}");
        let logged: Vec<_> = ended.stderr.matches("a request failed: ").collect();
        assert_eq!(logged.len(), 1, "{}", ended.stderr);
        assert!(ended.stderr.contains(message), "{}", ended.stderr);

        let result = run(&format!("{args} --output json")).json();
        let mut all = vec![&result["first_errors"]];
        all.extend(result["agents"].as_array().map(|a| &a[0]["first_errors"]));
        for errors in all {
            assert_eq!(errors.as_array().unwrap().len(), 1, "{errors}");
            assert_eq!(errors[0]["outcome"], "not_connected");
            assert_eq!(errors[0]["message"], message);
        }
    }
}

/// The names in what Prometheus gets, without those that are only there if the system said
/// something about a connection.
fn metric_names(client: &reqwest::blocking::Client, url: &str) -> Option<BTreeSet<String>> {
    let answer = client.get(format!("{url}/metrics/prometheus")).send();
    let text = answer.unwrap().error_for_status().unwrap().text().unwrap();
    if !text
        .lines()
        .any(|line| line.ends_with("_window_latency_seconds gauge"))
    {
        return None;
    }
    let lines = text.lines().filter_map(|line| line.strip_prefix("# TYPE "));
    let names = lines.map(String::from);
    let sampled = ["tcp_r", "cpu_affinity"];
    Some(
        names
            .filter(|n| !sampled.iter().any(|s| n.contains(s)))
            .collect(),
    )
}

#[test]
fn everything_that_runs_a_test_has_the_same_metrics() {
    use std::io::{BufRead, BufReader};
    let _alone = alone();
    let server = recording::http();
    let agent = start_agent(None);
    let test = format!(
        "--url http://{}/ --rps 50 --duration 60s --cores 1 --control-interval 1s \
         --rate-mode adaptive --latency-limit 500",
        server.addr
    );
    let client = https(&machine().dir().files(Kind::Metrics));
    let running = |command: String, listens: &str| {
        let mut child = cli(&command)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(child.stderr.take().unwrap()).lines();
        let port = log.find_map(|line| {
            let line = line.unwrap();
            let (_, addr) = line.split_once(listens)?;
            Some(addr.trim().rsplit(':').next()?.to_owned())
        });
        // It must not wait for somebody to read its log.
        std::thread::spawn(move || log.for_each(drop));
        (child, format!("https://localhost:{}", port.unwrap()))
    };
    let names = |url: &str| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if let Some(names) = metric_names(&client, url) {
                return names;
            }
            assert!(std::time::Instant::now() < deadline, "no numbers at {url}");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };

    let command = format!("leader --workers {agent} --metrics-port 0 {test}");
    let (mut child, url) = running(command, "metrics listening addr=");
    let leader = names(&url);
    let of_agent = names(&format!("https://{agent}"));
    child.kill().unwrap();
    child.wait().unwrap();
    let command = format!("test --api-port 0 {test}");
    let (mut child, url) = running(command, "control API listening addr=");
    let of_test = names(&url);
    child.kill().unwrap();
    child.wait().unwrap();

    let without = |names: &BTreeSet<String>, prefixes: &[&str]| -> BTreeSet<String> {
        let is_own = |name: &&String| !prefixes.iter().any(|prefix| name.starts_with(prefix));
        names.iter().filter(is_own).cloned().collect()
    };
    let own = ["netanvil_node_", "netanvil_active_nodes "];
    // Without values, a name is missing.
    for name in [
        "requests_total counter",
        "certificate_end_timestamp_seconds gauge",
    ] {
        let name = format!("{}{name}", own[0]);
        assert!(leader.contains(&name), "{name} is not in {leader:?}");
    }
    assert_eq!(without(&leader, &own), of_test);
    // Its rate is that of the leader.
    let arbiter = ["netanvil_arbiter_"];
    assert!(of_test.iter().any(|name| name.starts_with(arbiter[0])));
    assert_eq!(of_agent, without(&of_test, &arbiter));
}

#[test]
fn a_test_against_a_dead_server_does_not_pass() {
    let _alone = alone();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let test = format!("--url http://{addr}/ --duration 500ms --cores 1 --output json");
    let agent = start_agent(None);
    for args in [
        format!("test {test}"),
        format!("leader --workers {agent} {test}"),
    ] {
        let ended = run(&args);
        assert_eq!(ended.code, 3, "{}", ended.stderr);
        let result = ended.json();
        assert_eq!(result["total_requests"], result["total_errors"], "{result}");
        assert_eq!(result["verdict"]["passed"], false);
    }
}

/// On stdout is one report and nothing else, whatever is logged.
#[test]
fn the_report_goes_to_stdout_and_the_log_to_stderr() {
    let _alone = alone();
    let server = recording::http();
    for args in both_ways(&server, "--require rps>1") {
        let ended = run(&args);
        assert_eq!(ended.code, 0, "{}", ended.stderr);
        for expected in ["Total requests:", "PASSED", "met      rps > 1: "] {
            assert!(ended.stdout.contains(expected), "{}", ended.stdout);
        }
        for foreign in ["DEBUG", "INFO", "WARN", "\r", "\u{1b}["] {
            assert!(!ended.stdout.contains(foreign), "{}", ended.stdout);
        }
        assert!(ended.stderr.contains("DEBUG"));
        assert!(!ended.stderr.contains("Total requests:"));
        // Neither is a terminal.
        assert!(!ended.stderr.contains(['\r', '\u{1b}']), "{}", ended.stderr);
        let summary = ended.stdout.lines().filter(|l| l.contains("PASSED"));
        assert_eq!(summary.count(), 1);
    }
}

#[test]
fn wrong_arguments_are_errors_before_anything_is_sent() {
    let server = recording::http();
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let missing = missing.to_str().unwrap();
    for (wrong, expected) in [
        ("--duration=-5s", "--duration"),
        ("--rps nan", "rps"),
        ("--rps=-1", "rps"),
        ("--payload-hex abc", "--payload-hex"),
        ("--method get", "'GET'"),
        ("--method G@T", "method"),
        ("--rate-mode pid", "--setpoint"),
        ("--rate-mode ramp", "--rate-mode adaptive"),
        ("--pid-target 5", "--setpoint"),
        ("--chunk-size 5", "--request-size"),
        ("--require latency-p99", "METRIC < NUMBER"),
        ("--dns-domains a.example", "--dns-domains is only for dns"),
        ("--latency-limit 5", "--rate-mode adaptive"),
        (
            "--external-metrics-url http://a",
            "--external-metrics-field",
        ),
        ("--what", "--what"),
        ("--plugin MISSING", "MISSING"),
        ("--payload-file MISSING", "MISSING"),
        ("--warmup 1h", "warmup"),
        ("--target-insecure", "--target-insecure is only for https"),
        (
            "--rate-mode adaptive --limit external:load<80",
            "external:load",
        ),
        (
            "--rate-mode adaptive --response-signal X-A --setpoint external:X-B=80",
            "the only signals are: X-A",
        ),
    ] {
        for args in both_ways_without_agent(&server) {
            let wrong = wrong.replace("MISSING", missing);
            let expected = expected.replace("MISSING", missing);
            // In both orders, as the format has to be known for the error.
            for args in [
                format!("{args} --output json {wrong}"),
                format!("{args} {wrong} --output=json"),
            ] {
                let ended = run(&args);
                assert_eq!(ended.code, 2, "{args}: {}", ended.stderr);
                assert!(ended.stderr.contains(&expected), "{args}: {}", ended.stderr);
                let result = ended.json();
                let error = result["error"].as_str().unwrap();
                assert!(error.contains(&expected), "{args}: {error}");
                assert!(!error.contains("Usage"), "{error}");
                assert!(!error.contains("--help"), "{error}");
            }
            let text = run(&format!("{args} {wrong}"));
            assert_eq!((text.code, &text.stdout[..]), (2, ""), "{args} {wrong}");
        }
    }
    assert_eq!(server.connections(), 0);
}

fn both_ways_without_agent(server: &Recording) -> [String; 2] {
    let test = format!("--url http://{}/ --cores 1", server.addr);
    [
        format!("test {test}"),
        format!("leader --workers 127.0.0.1:1 {test}"),
    ]
}

#[test]
fn a_broken_plugin_is_a_wrong_argument() {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in [("a.lua", "function generate("), ("a.wasm", "no WASM")] {
        let path = dir.path().join(name);
        std::fs::write(&path, source).unwrap();
        let ended = run(&format!(
            "test --url http://127.0.0.1:1/ --output json --plugin {}",
            path.display()
        ));
        assert_eq!(ended.code, 2, "{}", ended.stderr);
        let result = ended.json();
        let error = result["error"].as_str().unwrap();
        assert!(error.contains("failed to load"), "{error}");

        // There, the agents are the ones who notice.
        let _alone = alone();
        let workers = |other: &str| format!("{}{other}", start_agent(None));
        for (workers, code) in [
            (workers(""), 2),
            (workers(&format!(",{}", start_agent(None))), 2),
            // This has nothing to do with the arguments.
            (workers(",127.0.0.1:1"), 1),
        ] {
            let ended = run(&format!(
                "leader --workers {workers} --url http://127.0.0.1:1/ --output json --plugin {}",
                path.display()
            ));
            assert_eq!(ended.code, code, "{}", ended.stderr);
            let error = ended.json()["error"].to_string();
            assert_eq!(error.contains("failed to load"), code == 2, "{error}");
        }
    }
}

#[test]
fn arguments_that_would_be_ignored_or_cannot_work_are_wrong() {
    let server = recording::http();
    let field = "--external-metrics-field load";
    for (command, expected) in [
        ("test --certs certificates".into(), "--api-port <"),
        (
            format!("test --external-metrics-url http://me:c2VjcmV0@127.0.0.1:1/ {field}"),
            "--external-metrics-url: a user name or password is not supported",
        ),
        (
            format!("test --external-metrics-url https://127.0.0.1:1/ {field}"),
            "--external-metrics-url: only http:// is supported",
        ),
        (
            "test --control-interval 999ms".into(),
            "control_interval must be between 1s and 60s",
        ),
        (
            "leader --workers 127.0.0.1:1 --control-interval 999ms".into(),
            "control_interval must be between 1s and 60s",
        ),
        (
            "test --max-requests 0".into(),
            "(--max-requests) must be at least 1; leave it out for no limit",
        ),
        ("test --max-errors 0".into(), "(--max-errors) must be"),
        (
            "leader --workers 127.0.0.1:1 --max-refused 0".into(),
            "(--max-refused) must be",
        ),
        (
            "leader --workers 127.0.0.1:1 --max-bytes 0".into(),
            "(--max-bytes) must be",
        ),
    ] {
        let ended = run(&format!(
            "{command} --url http://{} --output json",
            server.addr
        ));
        assert_eq!(ended.code, 2, "{command}: {}", ended.stderr);
        let error = ended.json()["error"].to_string();
        assert!(error.contains(expected), "{error}");
        assert!(!error.contains("c2VjcmV0") && !ended.stderr.contains("c2VjcmV0"));
    }
    assert_eq!(server.connections(), 0);
}

#[test]
fn passwords_in_targets_are_refused_and_not_repeated() {
    let server = recording::http();
    for (scheme, option) in [("http", "--header"), ("redis", "--redis-password-file")] {
        for command in ["test", "leader --workers 127.0.0.1:1"] {
            let target = format!("{scheme}://me:c2VjcmV0@{}", server.addr);
            let ended = run(&format!("{command} --url {target} --output json"));
            assert_eq!(ended.code, 2, "{}", ended.stderr);
            assert!(!ended.stdout.contains("c2VjcmV0"), "{}", ended.stdout);
            assert!(!ended.stderr.contains("c2VjcmV0"), "{}", ended.stderr);
            let result = ended.json();
            assert!(result["error"].as_str().unwrap().contains(option));
        }
    }
    assert_eq!(server.connections(), 0);
}

/// It used to be noticed after the test, whose result was lost.
#[test]
fn a_wrong_output_format_is_noticed_before_the_test() {
    let server = recording::http();
    for args in both_ways_without_agent(&server) {
        let ended = run(&format!("{args} --output jsno"));
        assert_eq!((ended.code, &ended.stdout[..]), (2, ""));
        assert!(
            ended.stderr.contains("use text or json"),
            "{}",
            ended.stderr
        );
    }
    assert_eq!(server.connections(), 0);
}

#[test]
fn a_test_that_cannot_run_has_another_exit_code() {
    let _alone = alone();
    for args in [
        "test --url tcp://no-such-host.invalid:80 --payload x",
        "leader --workers 127.0.0.1:1 --url http://127.0.0.1:1/",
    ] {
        let ended = run(&format!("{args} --duration 1s --output json"));
        assert_eq!(ended.code, 1, "{args}: {}", ended.stderr);
        assert!(!ended.json()["error"].as_str().unwrap().is_empty());
    }
}

/// Answers the first requests with 10 bytes and then nothing more, like a service
/// that has run out of some resource.
fn server_that_stops_answering(answers: usize) -> std::net::SocketAddr {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(AtomicUsize::new(0));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, seen) = (stream.unwrap(), seen.clone());
            if seen.load(Ordering::Relaxed) >= answers {
                // The kernel still accepts some, and the others wait for that.
                // Thousands of them would be too many for this process.
                loop {
                    std::thread::park();
                }
            }
            std::thread::spawn(move || {
                let lines = BufReader::new(stream.try_clone().unwrap()).lines();
                for line in lines.map_while(Result::ok) {
                    if line.is_empty() && seen.fetch_add(1, Ordering::Relaxed) < answers {
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123456789");
                    }
                }
            });
        }
    });
    addr
}

/// The criteria of the example in the README.
#[test]
fn a_target_that_stops_answering_does_not_pass() {
    let _alone = alone();
    for (limits, lost) in [
        // The default timeout is longer than the wait at the end, too.
        ("--drain-timeout 500ms", "abandoned_requests"),
        ("--timeout 300ms", "timeouts"),
    ] {
        let agent = start_agent(None);
        for command in ["test".into(), format!("leader --workers {agent}")] {
            let server = server_that_stops_answering(10);
            let args = format!(
                "{command} --url http://{server}/ --rps 100 --duration 1s --cores 1 \
                 --output json {limits}"
            );
            let mut command = cli(&args);
            command.args(["--require", "latency-p99 < 200"]);
            command.args(["--require", "error-rate <= 1"]);
            let ended = Ended::new(command.output().unwrap());
            assert_eq!(ended.code, 3, "{args}: {}", ended.stderr);
            let result = ended.json();
            assert!(result[lost].as_u64().unwrap() > 50, "{result}");
            let criteria = result["verdict"]["criteria"].as_array().unwrap();
            assert_eq!(criteria[0]["met"], true, "{result}");
            assert_eq!(criteria[1]["met"], false, "{result}");
            assert!(criteria[2]["actual"].as_f64().unwrap() > 80.0, "{result}");
        }
    }
}

/// The interval at which measurements are evaluated has nothing to do with it.
#[test]
fn steps_take_effect_at_their_time() {
    let _alone = alone();
    let server = recording::http();
    let more = "--rate-mode step --steps 0s:50,1s:500,2s:50 --duration 3s --output json";
    for args in both_ways(&server, "") {
        let args = args.replace("--rps 50 --duration 1s", more);
        let ended = run(&args);
        assert_eq!(ended.code, 0, "{args}: {}", ended.stderr);
        // 600, and 50 for each 0.1 s that the changes are late.
        let requests = ended.json()["total_requests"].as_u64().unwrap();
        assert!((540..=660).contains(&requests), "{args}: {requests}");
    }
}

/// Once as many requests are waiting as the limit allows, the others are not
/// sent. They must not be forgotten.
#[test]
fn a_target_that_fills_the_in_flight_limit_does_not_pass() {
    let _alone = alone();
    // Those that wait are too few to fail the first two. If more than half failed,
    // no latency would be good enough.
    let criteria = [
        "latency-p60 < 200",
        "error-rate <= 45",
        "latency-p10 < 1000",
    ];
    for (load, answers, limit) in [
        // The default limit is 4096 per core. Some of these wait for a connection.
        (
            "--rps 1000 --duration 10500ms --connect-timeout 30s",
            5_500,
            4096,
        ),
        ("--rps 400 --duration 2s --max-in-flight 5", 424, 5),
    ] {
        let agent = start_agent(None);
        for command in ["test".into(), format!("leader --workers {agent}")] {
            for format in ["json", "text"] {
                if (format, limit) == ("text", 4096) {
                    continue;
                }
                let server = server_that_stops_answering(answers);
                let args = format!(
                    "{command} --url http://{server}/ {load} --cores 1 --drain-timeout 500ms \
                     --output {format}"
                );
                let mut command = cli(&args);
                for criterion in criteria {
                    command.args(["--require", criterion]);
                }
                let ended = Ended::new(command.output().unwrap());
                assert_eq!(ended.code, 3, "{args}: {}", ended.stderr);
                if format == "text" {
                    let not_sent = "not sent because the in-flight limit was reached";
                    assert!(ended.stdout.contains(not_sent), "{}", ended.stdout);
                    assert!(ended.stdout.contains("--max-in-flight"));
                    continue;
                }
                let verdict = &ended.json()["verdict"];
                let failures = &verdict["failures"];
                assert_eq!(failures["abandoned"], limit, "{verdict}");
                assert!(failures["in_flight_drops"].as_u64().unwrap() > 100);
                let met: Vec<_> = (0..4).map(|i| &verdict["criteria"][i]["met"]).collect();
                assert_eq!(met, [true, false, false, true], "{verdict}");
                let reason = verdict["criteria"][1]["reason"].as_str().unwrap();
                assert!(reason.contains("in-flight limit"), "{reason}");
            }
        }
    }
}

/// A low limit is no reason to fail as long as it is not reached.
#[test]
fn a_target_that_stays_below_the_in_flight_limit_passes() {
    let _alone = alone();
    let server = recording::http();
    for args in both_ways(&server, "--max-in-flight 40 --output json") {
        let mut command = cli(&args);
        command.args(["--require", "latency-p99 < 5000"]);
        command.args(["--require", "error-rate <= 0"]);
        let ended = Ended::new(command.output().unwrap());
        assert_eq!(ended.code, 0, "{args}: {}", ended.stdout);
        let verdict = &ended.json()["verdict"];
        assert_eq!(verdict["failures"]["in_flight_drops"], 0, "{verdict}");
        assert!(verdict["notes"].is_null(), "{verdict}");
    }
}

#[test]
fn a_test_that_is_stopped_does_not_pass() {
    use std::io::{BufRead, BufReader};
    let _alone = alone();
    let server = recording::http();
    let args = format!(
        "test --url http://{}/ --rps 50 --duration 1m --cores 1 --api-port 0 --output json",
        server.addr
    );
    let mut child = cli(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut log = BufReader::new(child.stderr.take().unwrap()).lines();
    let api = url_of_api(&mut log);
    // Until a request has succeeded, that would be a reason not to pass.
    let progress = log.find(|line| line.as_ref().unwrap().contains(" req/s "));
    assert!(progress.is_some());
    let rest = std::thread::spawn(move || log.map_while(Result::ok).collect::<Vec<_>>());
    let client = https(&machine().dir().files(Kind::Operator));
    let answer = client.post(format!("{api}/stop")).send();
    assert!(answer.unwrap().status().is_success());
    let ended = Ended::new(child.wait_with_output().unwrap());
    let log = rest.join().unwrap().join("\n");
    assert_eq!(ended.code, 1, "{log}");
    let result = ended.json();
    assert!(result["total_requests"].as_u64().unwrap() > 0);
    assert!(result["error"].as_str().unwrap().contains("stopped"));
    assert_eq!(result["verdict"]["passed"], false);
}

/// The control API of a test that has just been started, once its log says where
/// it is. It listens on all interfaces, but the certificate is for this machine.
fn url_of_api(log: &mut impl Iterator<Item = std::io::Result<String>>) -> String {
    let port = log.find_map(|line| {
        let line = line.unwrap();
        let (_, addr) = line.split_once("control API listening addr=")?;
        Some(addr.trim().rsplit(':').next()?.to_owned())
    });
    format!("https://localhost:{}", port.expect("the port of the API"))
}

/// A test that has sent all its requests and waits for the answers.
struct Waiting {
    child: std::process::Child,
    log: std::thread::JoinHandle<Vec<String>>,
    stop: String,
    client: reqwest::blocking::Client,
}

impl Waiting {
    fn start(target: SocketAddr, options: &str) -> Self {
        use std::io::{BufRead, BufReader};
        let args = format!(
            "test --url http://{target}/ --rps 50 --duration 1s --cores 1 --api-port 0 \
             --output json {options}"
        );
        let mut child = cli(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(child.stderr.take().unwrap()).lines();
        let api = url_of_api(&mut log);
        let log = std::thread::spawn(move || log.map_while(Result::ok).collect());
        let client = https(&machine().dir().files(Kind::Operator));
        let hold = || {
            let request = client.put(format!("{api}/hold"));
            let request = request.header("content-type", "application/json");
            request.body(r#"{"rps": 50}"#).send().unwrap().status()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while hold() != 409 {
            assert!(std::time::Instant::now() < deadline, "still sending");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        Self {
            child,
            log,
            stop: format!("{api}/stop"),
            client,
        }
    }

    fn stop(&mut self) {
        assert!(self.child.try_wait().unwrap().is_none(), "it did not wait");
        let answer = self.client.post(&self.stop).send();
        assert!(answer.unwrap().status().is_success());
    }

    fn end(mut self) -> Ended {
        let since = std::time::Instant::now();
        while self.child.try_wait().unwrap().is_none() {
            if since.elapsed() > std::time::Duration::from_secs(20) {
                self.child.kill().unwrap();
                panic!("still waiting: {}", self.log.join().unwrap().join("\n"));
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        Ended::new(self.child.wait_with_output().unwrap())
    }
}

/// As at an agent, see `leader_commands.rs` there.
#[test]
fn a_test_that_waits_for_its_last_requests_ends_at_the_second_stop() {
    let _alone = alone();
    // Accepts connections, but never answers.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = silent.local_addr().unwrap();
    let mut test = Waiting::start(addr, "--timeout 1h --drain-timeout 1h");
    test.stop();
    std::thread::sleep(std::time::Duration::from_millis(500));
    test.stop();
    let result = test.end().json();
    assert!(result["abandoned_requests"].as_u64().unwrap() > 0);
}

/// Whoever sends it cannot know whether the test has ended yet.
#[test]
fn a_stop_just_after_the_end_does_not_change_the_result() {
    let _alone = alone();
    let server = recording::http_after(std::time::Duration::from_secs(2));
    let mut test = Waiting::start(server.addr, "--require error-rate<1");
    test.stop();
    let ended = test.end();
    let result = ended.json();
    assert_eq!(ended.code, 0, "{result}");
    assert_eq!(result["abandoned_requests"], 0);
    assert_eq!(result["total_requests"], server.requests().len());
}

/// Ends a leader with `signal` once its test runs. Returns how it ended and the
/// address of its agent.
fn interrupt_leader(target: SocketAddr, signals: usize, signal: libc::c_int) -> (Ended, String) {
    let moments = [" RPS target | ", "stopping the test"];
    interrupt_leader_at(moments, 0, target, signals, signal, "1m")
}

/// The signals are sent `millis` after `moments` appear in the log.
fn interrupt_leader_at(
    moments: [&str; 2],
    millis: u64,
    target: SocketAddr,
    signals: usize,
    signal: libc::c_int,
    duration: &str,
) -> (Ended, String) {
    let agent = start_agent(None);
    let command = cli(&format!(
        "leader --workers {agent} --url http://{target}/ --rps 50 --duration {duration} \
         --cores 1 --output json"
    ));
    (
        interrupt(command, &moments[..signals], millis, signal),
        agent,
    )
}

/// Sends `signal` to a command `millis` after each of `moments` appears in its log,
/// and waits for its end.
fn interrupt(command: Command, moments: &[&str], millis: u64, signal: libc::c_int) -> Ended {
    interrupt_after(command, moments, millis, signal, || ())
}

/// Calls `before` when the first moment has come.
fn interrupt_after(
    mut command: Command,
    moments: &[&str],
    millis: u64,
    signal: libc::c_int,
    before: impl FnOnce(),
) -> Ended {
    let mut before = Some(before);
    use std::io::{BufRead, BufReader};
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut log = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut seen = String::new();
    for (i, expected) in moments.iter().enumerate() {
        let has_come = log.any(|line| {
            let line = line.unwrap();
            seen += &line;
            seen.push('\n');
            line.contains(expected)
        });
        assert!(has_come, "the command ended too early: {seen}");
        if let Some(before) = before.take() {
            before();
        }
        if i > 0 {
            std::thread::sleep(ANOTHER);
        }
        std::thread::sleep(std::time::Duration::from_millis(millis));
        let pid = child.id().try_into().unwrap();
        // SAFETY: it is a child that nobody has waited for yet.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }
    let rest = std::thread::spawn(move || log.map_while(Result::ok).collect::<Vec<_>>());
    let mut ended = Ended::new(child.wait_with_output().unwrap());
    ended.stderr = seen + rest.join().unwrap().join("\n").as_str();
    ended
}

/// A test on this machine that would take a minute.
fn long_test(target: SocketAddr, options: &str) -> Command {
    cli(&format!(
        "test --url http://{target}/ --rps 50 --duration 1m --cores 1 \
         --control-interval 1s --output json {options}"
    ))
}

const SECOND: std::time::Duration = std::time::Duration::from_secs(1);

#[test]
fn a_test_that_is_interrupted_has_a_result() {
    let _alone = alone();
    let is_running = &["coordinator tick"];
    for (signal, options) in [
        (libc::SIGINT, ""),
        (libc::SIGTERM, "--api-port 0"),
        // Nothing counts yet.
        (libc::SIGINT, "--warmup 50s"),
    ] {
        let server = recording::http();
        let ended = interrupt(long_test(server.addr, options), is_running, 0, signal);
        // A shell has to see the signal, or it goes on with a loop.
        assert_eq!(ended.code, 128 + signal, "{options}: {}", ended.stderr);
        let result = ended.json();
        let error = result["error"].as_str().unwrap();
        assert!(error.contains("stopped by a signal"), "{error}");
        assert_eq!(result["verdict"]["passed"], false);
        // Signals cannot raise the rate, so they do not raise this limit.
        // 50 per second, for at most 30 seconds each.
        let limit = if options.contains("api") { 4096 } else { 1500 };
        let logged = format!("limit of requests in flight per worker limit={limit}\n");
        assert!(ended.stderr.contains(&logged), "{}", ended.stderr);
        let sent = server.requests().len() as u64;
        assert!(sent > 0);
        let finished = result["total_requests"].as_u64().unwrap();
        if options.contains("warmup") {
            assert_eq!(finished, 0);
            continue;
        }
        // The answers to everything that was sent have been awaited. What a worker
        // would start late after the stop is abandoned, as happens on a busy
        // machine. So nothing that was due is missing.
        assert_eq!(finished, sent);
        let abandoned = result["abandoned_requests"].as_u64().unwrap();
        let due = (result["duration_secs"].as_f64().unwrap() * 50.0) as u64;
        assert!(finished + abandoned >= due, "{due} due, {result}");
    }
}

/// Otherwise, Ctrl-C would only skip one of them.
#[test]
fn an_interrupted_command_ends_the_loop_of_a_shell() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;
    let _alone = alone();
    // The second one is for tests whose load has ended.
    for (delay, duration, moment, is_leader) in [
        (0, "1m", "coordinator tick", false),
        (2, "1s", "waiting for outstanding requests", false),
        (0, "1m", " RPS target | ", true),
    ] {
        let server = recording::http_after(delay * SECOND);
        let command = match is_leader {
            true => format!("leader --workers {}", start_agent(None)),
            false => "test".into(),
        };
        let script = format!(
            "for i in 1 2 3; do echo run $i; $CLI {command} --url http://{}/ --rps 50 \
             --duration {duration} --cores 1 --control-interval 1s >/dev/null; done; echo end",
            server.addr
        );
        // Ctrl-C reaches all processes of the terminal, which are a group.
        let shell = cli("");
        let mut bash = Command::new("bash");
        with_interrupt(&mut bash, libc::SIG_DFL);
        let mut shell = bash
            .args(["-c", &script])
            .envs(shell.get_envs().filter_map(|(k, v)| Some((k, v?))))
            .env("CLI", shell.get_program())
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(shell.stderr.take().unwrap()).lines();
        assert!(log.any(|line| line.unwrap().contains(moment)));
        let log = std::thread::spawn(move || log.map_while(Result::ok).collect::<String>());
        let group: libc::pid_t = shell.id().try_into().unwrap();
        // SAFETY: nobody has waited for the shell yet, so the group is there.
        assert_eq!(unsafe { libc::kill(-group, libc::SIGINT) }, 0);
        let ended = Ended::new(shell.wait_with_output().unwrap());
        assert_eq!(ended.stdout, "run 1\n", "{}", log.join().unwrap());
        assert_eq!(ended.code, 130);
    }
}

/// The same signal may arrive twice, once for the process and once for its group, and
/// another one may follow at once. The first one decides the exit status.
#[test]
fn signals_in_quick_succession_are_one() {
    use std::io::{BufRead, BufReader};
    let _alone = alone();
    let server = recording::http_after(SECOND);
    let agent = start_agent(None);
    let mut leader = cli(&format!(
        "leader --workers {agent} --url http://{}/ --rps 50 --duration 1m --cores 1 \
         --output json",
        server.addr
    ));
    let mut test = long_test(server.addr, "");
    for (command, moment) in [
        (&mut test, "coordinator tick"),
        (&mut leader, " RPS target | "),
    ] {
        let before = server.requests().len();
        let command = command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut log = BufReader::new(child.stderr.take().unwrap()).lines();
        assert!(log.any(|line| line.unwrap().contains(moment)));
        let log = std::thread::spawn(move || log.map_while(Result::ok).collect::<String>());
        for signal in [libc::SIGINT, libc::SIGINT, libc::SIGTERM] {
            let pid = child.id().try_into().unwrap();
            // SAFETY: it is a child that nobody has waited for yet.
            assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
            std::thread::sleep(SECOND / 100);
        }
        let ended = Ended::new(child.wait_with_output().unwrap());
        assert_eq!(ended.code, 130, "{}", log.join().unwrap());
        let result = ended.json();
        // The wait went on.
        let sent = server.requests().len() - before;
        assert_eq!(result["total_requests"], sent, "{result}");
    }
}

/// As a script does with what it runs in the background, for which Ctrl-C is not
/// meant.
#[test]
fn a_signal_that_was_ignored_at_the_start_stays_ignored() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;
    let _alone = alone();
    let server = recording::http();
    let test = format!(
        "--url http://{}/ --rps 50 --duration 3s --cores 1 --control-interval 1s",
        server.addr
    );
    let dir = tempfile::tempdir().unwrap();
    let daemon = format!(
        "leader-server --listen 127.0.0.1:0 --workers 127.0.0.1:1 --results-dir {}",
        dir.path().display()
    );
    // It needs a list of its users.
    Logins::at(dir.path());
    let agent = start_agent(None);
    // Only SIGINT is ignored, so the daemon can be ended.
    for (command, moment, then, code) in [
        (format!("test {test}"), "coordinator tick", "", 0),
        (
            format!("leader --workers {agent} {test}"),
            " RPS target | ",
            "",
            0,
        ),
        (
            daemon,
            "leader API listening",
            "sleep 1; kill $! || exit 9;",
            0,
        ),
    ] {
        // Without the trap, the signal would end the shell.
        let script = format!(
            "trap 'interrupted=1' INT; $CLI {command} & read; {then}
             wait $!; code=$?; [ $code = 130 ] && [ $interrupted ] && {{ wait $!; code=$?; }}
             exit $code"
        );
        let cli = cli("");
        let mut bash = Command::new("bash");
        with_interrupt(&mut bash, libc::SIG_DFL);
        let mut shell = bash
            .args(["-c", &script])
            .envs(cli.get_envs().filter_map(|(k, v)| Some((k, v?))))
            .env("CLI", cli.get_program())
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(shell.stderr.take().unwrap()).lines();
        assert!(log.any(|line| line.unwrap().contains(moment)));
        let log = std::thread::spawn(move || log.map_while(Result::ok).collect::<Vec<_>>());
        let group: libc::pid_t = shell.id().try_into().unwrap();
        // SAFETY: nobody has waited for the shell yet, so the group is there.
        assert_eq!(unsafe { libc::kill(-group, libc::SIGINT) }, 0);
        // The shell goes on, and waits for the command.
        let mut stdin = shell.stdin.take().unwrap();
        stdin.write_all(b"\n").unwrap();
        drop(stdin);
        let ended = Ended::new(shell.wait_with_output().unwrap());
        let log = log.join().unwrap().join("\n");
        assert_eq!(ended.code, code, "{command}: {log}");
    }
}

/// Like a second `POST /stop`. A runner may send two signals in a row, and still wants
/// to know what was measured.
#[test]
fn a_second_signal_ends_the_wait_for_the_last_requests() {
    let _alone = alone();
    let start = std::time::Instant::now();
    let server = server_that_stops_answering(10);
    let options = "--timeout 1h --drain-timeout 1h";
    let moments = ["coordinator tick", "stopping the test"];
    let ended = interrupt(long_test(server, options), &moments, 0, libc::SIGINT);
    assert_eq!(ended.code, 130, "{}", ended.stderr);
    let result = ended.json();
    let error = result["error"].to_string();
    assert!(error.contains("stopped by a signal"), "{error}");
    assert_eq!(result["total_requests"], 10, "{result}");
    assert!(result["abandoned_requests"].as_u64().unwrap() > 0);
    assert!(start.elapsed() < 30 * SECOND);
}

/// A call of a plugin cannot be interrupted before its time limit.
#[test]
fn a_test_that_does_not_end_after_two_signals_is_left() {
    let _alone = alone();
    let server = recording::http();
    let dir = tempfile::tempdir().unwrap();
    let stuck = dir.path().join("stuck.lua");
    let script = format!(
        "local n = 0 function generate(ctx) n = n + 1 while n > 60 do end
         return {{ url = 'http://{}/' }} end",
        server.addr
    );
    std::fs::write(&stuck, script).unwrap();
    let options = format!("--plugin-call-timeout 10s --plugin {}", stuck.display());
    let moments = ["coordinator tick", "stopping the test", "not waiting"];
    // The plugin is stuck by the time of the signals.
    for signals in [2, 3] {
        let test = long_test(server.addr, &options);
        let start = std::time::Instant::now();
        let ended = interrupt(test, &moments[..signals], 500, libc::SIGTERM);
        assert_eq!(ended.code, 143, "{}", ended.stderr);
        let error = ended.json()["error"].to_string();
        assert!(error.contains("without a result"), "{error}");
        let took = start.elapsed();
        assert!(took < 9 * SECOND, "{took:?}");
    }
}

/// The first signal then cuts nothing off.
#[test]
fn a_signal_does_not_change_the_result_of_a_test_whose_load_has_ended() {
    let _alone = alone();
    let server = recording::http_after(3 * SECOND);
    let moments = ["waiting for outstanding requests", "the test is over"];
    for api in ["", "--api-port 0"] {
        let test = || {
            cli(&format!(
                "test --url http://{}/ --rps 50 --duration 1s --cores 1 --output json {api}",
                server.addr
            ))
        };
        let before = server.requests().len();
        let ended = interrupt(test(), &moments[..1], 100, libc::SIGINT);
        assert_eq!(ended.code, 130, "{}", ended.stderr);
        let result = ended.json();
        assert!(result["error"].is_null(), "{result}");
        assert_eq!(result["verdict"]["passed"], true, "{result}");
        assert_eq!(result["abandoned_requests"], 0);
        let sent = server.requests().len() - before;
        assert_eq!(result["total_requests"], sent);

        let ended = interrupt(test(), &moments, 100, libc::SIGTERM);
        assert_eq!(ended.code, 143, "{}", ended.stderr);
        let result = ended.json();
        assert_eq!(result["error"], "the test was stopped by a signal");
        assert!(result["abandoned_requests"].as_u64().unwrap() > 0);
    }
}

#[test]
fn a_test_can_be_interrupted_before_it_starts() {
    let _alone = alone();
    let server = recording::http();
    let dir = tempfile::tempdir().unwrap();
    let slow = dir.path().join("slow.lua");
    let script = "while true do end function generate(ctx) return { url = 'http://a/' } end";
    std::fs::write(&slow, script).unwrap();
    // Nothing else could interrupt this.
    let options = format!("--plugin-load-timeout 60s --plugin {}", slow.display());
    let start = std::time::Instant::now();
    let test = long_test(server.addr, &options);
    let ended = interrupt(test, &["preparing test"], 500, libc::SIGINT);
    assert!(start.elapsed() < 30 * SECOND);
    assert_eq!(ended.code, 130, "{}", ended.stderr);
    let expected = "the test was stopped by a signal before it started";
    assert_eq!(ended.json()["error"], expected);

    // Different stages of the setup.
    for millis in [0, 5, 10, 20, 40] {
        let test = long_test(server.addr, "");
        let ended = interrupt(test, &["preparing test"], millis, libc::SIGINT);
        assert_eq!(ended.code, 130, "{}", ended.stderr);
        let error = ended.json()["error"].to_string();
        assert!(error.contains("stopped by a signal"), "{error}");
    }
}

/// Whoever controls the test learns that it takes no more changes.
#[test]
fn the_control_api_says_that_a_test_was_interrupted() {
    use std::io::{BufRead, BufReader};
    let _alone = alone();
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let options = "--api-port 0 --timeout 1h --drain-timeout 1h";
    let mut test = long_test(silent.local_addr().unwrap(), options);
    let child = test.stdout(Stdio::null()).stderr(Stdio::piped()).spawn();
    let mut child = KilledOnDrop(child.unwrap());
    let mut log = BufReader::new(child.0.stderr.take().unwrap()).lines();
    let api = url_of_api(&mut log);
    let mut wait_for = |text| assert!(log.any(|line| line.unwrap().contains(text)));
    wait_for("coordinator tick");
    let pid = child.0.id().try_into().unwrap();
    // SAFETY: it is a child that nobody has waited for yet.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
    wait_for("test completed, waiting");
    let log = std::thread::spawn(move || log.map_while(Result::ok).count());
    let client = https(&machine().dir().files(Kind::Operator));
    let status = client.get(format!("{api}/status")).send().unwrap();
    let status: Value = status.json().unwrap();
    assert_eq!(status["state"], "draining", "{status}");
    child.0.kill().unwrap();
    log.join().unwrap();
}

/// Such as a pager that nobody scrolls. A signal has to reach the test although all of
/// its threads may want to log something.
#[test]
fn signals_end_a_command_whose_log_nobody_reads() {
    use std::io::{BufRead, BufReader};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let _alone = alone();
    let server = server_that_stops_answering(10);
    let agent = start_agent(None);
    let test = format!(
        "--url http://{server}/ --rps 50 --duration 1m --cores 1 --control-interval 1s \
         --timeout 1h --drain-timeout 1h --output json"
    );
    for (args, moment) in [
        (format!("test {test}"), "coordinator tick"),
        (format!("leader --workers {agent} {test}"), " RPS target | "),
    ] {
        let mut command = cli(&args);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = KilledOnDrop(command.spawn().unwrap());
        let stderr = child.0.stderr.take().unwrap();
        // SAFETY: `stderr` is open. The smallest pipe has a page.
        let capacity = unsafe { libc::fcntl(stderr.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
        assert_eq!(capacity, 4096);
        // Somebody reads it until the test runs. From then on, the pipe is full, and a
        // second later, somebody wants to write to it.
        let mut log = BufReader::new(stderr).lines();
        assert!(log.any(|line| line.unwrap().contains(moment)));
        let mut pipe = std::fs::File::options()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(format!("/proc/{}/fd/2", child.0.id()))
            .unwrap();
        while pipe.write(b"\n").is_ok() {}
        std::thread::sleep(2 * SECOND);
        for _ in 0..2 {
            assert!(child.0.try_wait().unwrap().is_none(), "{args}");
            let pid = child.0.id().try_into().unwrap();
            // SAFETY: it is a child that nobody has waited for yet.
            assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
            std::thread::sleep(SECOND / 2);
        }
        let start = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(start.elapsed() < 5 * SECOND, "{args}");
            std::thread::sleep(SECOND / 50);
        };
        drop(log);
        let mut stdout = Vec::new();
        let mut pipe = child.0.stdout.take().unwrap();
        pipe.read_to_end(&mut stdout).unwrap();
        let ended = Ended::new(Output {
            status,
            stdout,
            stderr: Vec::new(),
        });
        assert_eq!(ended.code, 143, "{args}");
        assert!(!ended.json()["error"].is_null(), "{args}");
    }
}

fn state_of(agent: &str) -> String {
    let client = https(&machine().dir().files(Kind::Leader));
    let answer = client.get(format!("https://{agent}/info")).send();
    let info: Value = answer.unwrap().json().unwrap();
    info["state"].as_str().unwrap().into()
}

/// Otherwise they would go on until they miss their leader.
#[test]
fn a_leader_that_is_interrupted_stops_its_agents_and_has_a_result() {
    let _alone = alone();
    let server = recording::http();
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let (ended, agent) = interrupt_leader(server.addr, 1, signal);
        assert_eq!(state_of(&agent), "Idle");
        assert_eq!(ended.code, 128 + signal, "{}", ended.stderr);
        let result = ended.json();
        assert!(result["total_requests"].as_u64().unwrap() > 0, "{result}");
        assert_eq!(result["error"], "the test was stopped by a signal");
        assert_eq!(result["verdict"]["passed"], false);
    }
}

/// The first signal then cuts nothing off, and the second does not wait.
#[test]
fn a_signal_after_the_end_of_the_load_does_not_change_the_result() {
    let _alone = alone();
    let server = recording::http_after(std::time::Duration::from_secs(3));
    let moments = ["the load has ended", "the test is over"];
    let interrupt =
        |signals| interrupt_leader_at(moments, 0, server.addr, signals, libc::SIGINT, "2s");
    let (ended, _) = interrupt(1);
    assert_eq!(ended.code, 130, "{}", ended.stderr);
    let result = ended.json();
    assert!(result["error"].is_null(), "{result}");
    assert_eq!(result["verdict"]["passed"], true, "{result}");
    assert_eq!(result["abandoned_requests"], 0);
    assert_eq!(result["total_requests"], server.requests().len());

    let (ended, _) = interrupt(2);
    assert_eq!(ended.code, 130, "{}", ended.stderr);
    let result = ended.json();
    assert_eq!(result["error"], "the test was stopped by a signal");
    assert!(result["abandoned_requests"].as_u64().unwrap() > 0);
}

/// The agents then say that the test was stopped, which the leader has done.
#[test]
fn stopping_a_test_before_it_starts_is_not_a_failure_of_the_agents() {
    let _alone = alone();
    let server = recording::http();
    // Different stages of the preparation.
    for millis in [0, 5, 10, 20, 40] {
        let moments = ["found agent at", ""];
        let (ended, agent) =
            interrupt_leader_at(moments, millis, server.addr, 1, libc::SIGINT, "1m");
        assert_eq!(ended.code, 130, "{}", ended.stderr);
        assert_eq!(ended.json()["error"], "the test was stopped by a signal");
        assert_eq!(state_of(&agent), "Idle");
    }
}

/// The agent waits for an answer that does not come.
#[test]
fn a_second_signal_ends_the_wait_of_the_agents() {
    let _alone = alone();
    let start = std::time::Instant::now();
    let server = server_that_stops_answering(10);
    let (ended, agent) = interrupt_leader(server, 2, libc::SIGINT);
    assert_eq!(ended.code, 130, "{}", ended.stderr);
    let result = ended.json();
    assert_eq!(result["error"], "the test was stopped by a signal");
    assert_eq!(result["total_requests"], 10, "{result}");
    assert!(result["abandoned_requests"].as_u64().unwrap() > 0);
    assert_eq!(state_of(&agent), "Idle");
    // The wait at the end is 10 seconds.
    assert!(start.elapsed() < std::time::Duration::from_secs(9));
}

/// It would wait for the result of that agent.
#[test]
fn a_leader_whose_agent_is_stuck_is_left_after_two_signals() {
    use std::io::{BufRead, BufReader};
    let _alone = alone();
    let server = recording::http();
    let mut command = cli("agent --listen 127.0.0.1:0 --cores 1");
    let command = command.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut agent = KilledOnDrop(command.spawn().unwrap());
    let mut log = BufReader::new(agent.0.stderr.take().unwrap()).lines();
    let line = log.find_map(|line| {
        let line = line.unwrap();
        let (_, addr) = line.split_once("agent listening addr=")?;
        Some(addr.trim().to_owned())
    });
    let addr = line.unwrap();
    let _log = std::thread::spawn(move || log.map_while(Result::ok).count());
    let temporary = tempfile::tempdir().unwrap();
    let mut command = cli(&format!(
        "leader --workers {addr} --url http://{}/ --rps 50 --duration 1m --cores 1 \
         --output json",
        server.addr
    ));
    let pid = agent.0.id().try_into().unwrap();
    let (moments, before) = (
        [" RPS target | ", "stopping the test"],
        // SAFETY: it is a child that nobody has waited for yet.
        move || assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0),
    );
    command.env("TMPDIR", temporary.path());
    let ended = interrupt_after(command, &moments, 0, libc::SIGTERM, before);
    assert_eq!(ended.code, 143, "{}", ended.stderr);
    let error = ended.json()["error"].to_string();
    assert!(error.contains("agents may still be busy"), "{error}");
    let left: Vec<_> = temporary.path().read_dir().unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
}

/// Whoever ends the daemon wants the agents to be free and nothing to be lost.
#[test]
fn a_leader_daemon_that_is_ended_cancels_and_stores_its_test() {
    let _alone = alone();
    let server = recording::http();
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let dir = tempfile::tempdir().unwrap();
        let (ended, agent) = end_daemon(server.addr, dir.path(), 1, signal, None);
        assert_eq!(ended.code, 0, "{}", ended.stderr);
        assert_eq!(state_of(&agent), "Idle");
        let mut tests = stored_tests(dir.path());
        tests.sort_by_key(|test| test["number"].as_u64());
        let [running, queued] = &tests[..] else {
            panic!("{tests:?}");
        };
        assert_eq!(running["info"]["status"], "cancelled", "{running}");
        assert_eq!(running["info"]["error"], "the leader was ended");
        assert!(running["result"]["total_requests"].as_u64().unwrap() > 0);
        // It runs when the daemon is started again.
        assert_eq!(queued["info"]["status"], "queued", "{queued}");
    }
}

/// Nothing is missing in the result, so there is nothing to cancel.
#[test]
fn a_leader_daemon_that_is_ended_completes_a_test_that_only_waits() {
    let _alone = alone();
    let server = recording::http_after(std::time::Duration::from_secs(3));
    let dir = tempfile::tempdir().unwrap();
    let (ended, _) = end_daemon(server.addr, dir.path(), 1, libc::SIGTERM, Some("2s"));
    assert_eq!(ended.code, 0, "{}", ended.stderr);
    let mut tests = stored_tests(dir.path());
    tests.sort_by_key(|test| test["number"].as_u64());
    let (first, second) = (&tests[0], &tests[1]);
    assert_eq!(first["info"]["status"], "completed", "{first}");
    assert!(first["info"]["error"].is_null(), "{first}");
    assert_eq!(first["result"]["abandoned_requests"], 0, "{first}");
    assert_eq!(second["info"]["status"], "queued", "{second}");
}

#[test]
fn a_second_signal_ends_the_leader_daemon_at_once() {
    let _alone = alone();
    let start = std::time::Instant::now();
    let server = server_that_stops_answering(10);
    let dir = tempfile::tempdir().unwrap();
    let (ended, agent) = end_daemon(server, dir.path(), 2, libc::SIGTERM, None);
    assert_eq!(ended.code, 1, "{}", ended.stderr);
    assert!(ended.stderr.contains("agents may still be busy"));
    assert_eq!(state_of(&agent), "Running");
    // The wait at the end is 10 seconds.
    assert!(start.elapsed() < std::time::Duration::from_secs(9));
}

fn stored_tests(dir: &std::path::Path) -> Vec<Value> {
    let files = std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().path());
    files
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .filter(|path| !path.ends_with("users.json"))
        .map(|path| serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap())
        .collect()
}

/// A test must not leave a daemon behind, whether it fails or not.
struct KilledOnDrop(std::process::Child);

impl Drop for KilledOnDrop {
    fn drop(&mut self) {
        // Does nothing if somebody has waited for it already.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Submits two tests to a leader daemon and sends it `signals` while the first
/// one runs, or after the load of one of this `duration` has ended. Returns how it
/// ended and the address of its agent.
fn end_daemon(
    target: SocketAddr,
    dir: &std::path::Path,
    signals: usize,
    signal: libc::c_int,
    duration: Option<&str>,
) -> (Ended, String) {
    use std::io::{BufRead, BufReader, Read};
    let agent = start_agent(None);
    let client = https(&Logins::at(dir).files(Kind::Operator));
    let mut child = cli(&format!(
        "leader-server --workers {agent} --listen 127.0.0.1:0 --results-dir {}",
        dir.display()
    ))
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .map(KilledOnDrop)
    .unwrap();
    let mut log = BufReader::new(child.0.stderr.take().unwrap()).lines();
    let mut seen = String::new();
    let mut find = |expected: &str| {
        let line = log.find(|line| line.as_ref().unwrap().contains(expected));
        let line = line.expect("the daemon ended too early").unwrap();
        seen += &line;
        line
    };
    let line = find("leader API listening");
    let addr = line
        .split("addr=")
        .nth(1)
        .unwrap_or_else(|| panic!("{line}"));
    let addr = addr.split_whitespace().next().unwrap().to_owned();
    let test = serde_json::json!({
        "targets": [format!("http://{target}/")],
        "rate": { "type": "Static", "rps": 50.0 },
        "duration": duration.unwrap_or("1m"),
        "cores": 1,
    });
    let submit = || -> Value {
        let answer = client.post(format!("https://{addr}/tests")).json(&test);
        answer.send().unwrap().json().unwrap()
    };
    let (first, _second) = (submit(), submit());
    let id = first["test"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{first}"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    if duration.is_some() {
        find("the load has ended");
    } else {
        loop {
            let answer = client.get(format!("https://{addr}/tests/{id}")).send();
            let info: Value = answer.unwrap().json().unwrap();
            if info["progress"]["total_requests"].as_u64() > Some(0) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{info}");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    for i in 0..signals {
        if i > 0 {
            find("ending; a running test");
            std::thread::sleep(ANOTHER);
        }
        let pid = child.0.id().try_into().unwrap();
        // SAFETY: it is a child that nobody has waited for yet.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }
    let rest = std::thread::spawn(move || log.map_while(Result::ok).collect::<String>());
    let mut stdout = String::new();
    let mut pipe = child.0.stdout.take().unwrap();
    pipe.read_to_string(&mut stdout).unwrap();
    let output = std::process::Output {
        status: child.0.wait().unwrap(),
        stdout: stdout.into(),
        stderr: Vec::new(),
    };
    let mut ended = Ended::new(output);
    ended.stderr = seen + rest.join().unwrap().as_str();
    (ended, agent)
}

/// A reader that has stopped reading, such as a pager, must not keep the command
/// alive.
#[test]
fn a_signal_ends_a_command_that_cannot_write_its_result() {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::ExitStatusExt;
    let _alone = alone();
    let server = recording::http();
    // They are in the result, which has to be larger than the pipe.
    let criteria = (0..50).flat_map(|i| ["--require".into(), format!("rps > {i}")]);
    let [test, leader] = both_ways(&server, "--output json");
    for (signal, args) in [
        (libc::SIGINT, &test),
        (libc::SIGTERM, &test),
        (libc::SIGINT, &leader),
        (libc::SIGTERM, &leader),
    ] {
        let temporary = tempfile::tempdir().unwrap();
        let mut command = cli(args);
        let is_ignored = signal == libc::SIGTERM;
        if is_ignored {
            with_interrupt(&mut command, libc::SIG_IGN);
        }
        let mut child = command
            .env("TMPDIR", temporary.path())
            .args(criteria.clone())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let fd = stdout.as_raw_fd();
        // SAFETY: `stdout` is open. The smallest pipe has a page.
        let capacity = unsafe { libc::fcntl(fd, libc::F_SETPIPE_SZ, 4096) };
        assert_eq!(capacity, 4096);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let wait = || {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let mut unread = 0;
        while unread < capacity {
            // SAFETY: this request writes one integer.
            assert_eq!(unsafe { libc::ioctl(fd, libc::FIONREAD, &mut unread) }, 0);
            assert!(
                child.try_wait().unwrap().is_none(),
                "the result is too small"
            );
            wait();
        }
        let pid = child.id().try_into().unwrap();
        if is_ignored {
            // SAFETY: see below.
            assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
            std::thread::sleep(ANOTHER);
            assert!(child.try_wait().unwrap().is_none());
        }
        // SAFETY: it is a child that nobody has waited for yet.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
        // Closing the pipe would end the leader as well.
        let mut ended = None;
        for _ in 0..100 {
            ended = child.try_wait().unwrap();
            if ended.is_some() {
                break;
            }
            wait();
        }
        if ended.is_none() {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        drop(stdout);
        let ended = ended.expect("the command ignored the signal");
        assert_eq!(ended.signal(), Some(signal), "{ended}");
        // It had no chance to remove anything at that point.
        let left: Vec<_> = temporary.path().read_dir().unwrap().collect();
        assert!(left.is_empty(), "{left:?}");
    }
}

/// What the agent did is only half of the answer to why there is no result.
#[test]
fn an_interrupted_leader_mentions_the_signal_and_the_agent_that_did_not_answer() {
    use std::io::{BufRead, BufReader};
    let _alone = alone();
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = silent.local_addr().unwrap();
    let mut child = cli(&format!(
        "leader --workers {addr} --url http://127.0.0.1:1/ --duration 1s --output json"
    ))
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let log = BufReader::new(child.stderr.take().unwrap());
    let log = std::thread::spawn(move || log.lines().map_while(Result::ok).collect::<Vec<_>>());
    // The leader waits for the agent now, so it has its signal handlers.
    let _connection = silent.accept().unwrap();
    let pid = child.id().try_into().unwrap();
    // SAFETY: it is a child that nobody has waited for yet.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
    let ended = Ended::new(child.wait_with_output().unwrap());
    assert_eq!(ended.code, 130, "{:?}", log.join().unwrap());
    let error = ended.json()["error"].to_string();
    assert!(error.contains("stopped by a signal"), "{error}");
    assert!(error.contains(&addr.to_string()), "{error}");
}

/// The result matters more than what is said about it.
#[test]
fn a_stderr_that_cannot_be_written_does_not_cost_the_result() {
    let _alone = alone();
    let server = recording::http();
    let mut commands = both_ways(&server, "--output json").to_vec();
    commands.push("test --url http://127.0.0.1:1/ --rate-mode what --output json".into());
    commands.push("test --url tcp://127.0.0.1:1 --output json".into());
    for args in commands {
        for is_full in [true, false] {
            let mut command = cli(&args);
            command
                .stdout(Stdio::piped())
                .args(["--require", "rps > 1e6"]);
            let full = || std::fs::File::options().write(true).open("/dev/full");
            command.stderr(match is_full {
                true => full().unwrap().into(),
                false => Stdio::piped(),
            });
            let mut child = command.spawn().unwrap();
            drop(child.stderr.take());
            let ended = Ended::new(child.wait_with_output().unwrap());
            let result = ended.json();
            if args.contains("127.0.0.1:1") {
                assert_eq!(ended.code, 2, "{args}");
                assert!(result["error"].is_string(), "{result}");
            } else {
                assert_eq!(ended.code, 3, "{args}");
                assert_eq!(result["verdict"]["passed"], false, "{result}");
            }
        }
    }
}

#[test]
fn a_control_trace_that_cannot_be_written_is_an_error() {
    let _alone = alone();
    let server = recording::http();
    let more = "--rate-mode adaptive --control-interval 1s --duration 2500ms \
                --control-trace /dev/full --output json";
    for args in both_ways(&server, "") {
        let args = args.replace("--rps 50 --duration 1s", more);
        let ended = run(&args);
        assert_eq!(ended.code, 1, "{args}: {}", ended.stderr);
        let result = ended.json();
        assert!(result["total_requests"].as_u64().unwrap() > 0, "{result}");
        let error = result["error"].as_str().unwrap();
        assert!(error.contains("control trace '/dev/full'"), "{error}");
        assert_eq!(result["verdict"]["passed"], false);
    }
}

/// Requests that a plugin does not deliver are failures like others.
#[test]
fn requests_that_a_plugin_does_not_generate_count_as_failed() {
    let _alone = alone();
    let dir = tempfile::tempdir().unwrap();
    let server = recording::http();
    let script = |failure: &str| {
        format!(
            "local target, calls = nil, 0
            function init(targets) target = targets[1] end
            function generate(ctx)
                calls = calls + 1
                if calls % 5 == 0 then {failure} end
                return {{ url = target }}
            end"
        )
    };
    let fails = dir.path().join("fails.lua");
    std::fs::write(&fails, script("error('no idea')")).unwrap();
    let hangs = dir.path().join("hangs.lua");
    std::fs::write(&hangs, script("while true do end")).unwrap();
    for plugin in [fails, hangs] {
        let options = format!(
            "--output json --plugin-call-timeout 20ms --plugin {}",
            plugin.display()
        );
        for args in both_ways(&server, &options) {
            for (criterion, code) in [
                (None, 0),
                (Some("error-rate < 1"), 3),
                (Some("generator-errors <= 0"), 3),
            ] {
                let mut command = cli(&args);
                command.args(criterion.iter().flat_map(|c| ["--require", c]));
                let ended = Ended::new(command.output().unwrap());
                assert_eq!(ended.code, code, "{args} {criterion:?}: {}", ended.stderr);
                let result = ended.json();
                assert!(result["generator_errors"].as_u64() > Some(0), "{result}");
                assert!(result["error"].is_null(), "{result}");
                let notes = result["verdict"].to_string();
                assert!(notes.contains("could not be generated"), "{notes}");
            }
        }
    }
}

/// Neither what it prints nor its errors, while it is loaded or later. They can also have
/// what the target sent.
#[test]
fn a_plugin_cannot_forge_lines_of_a_log_or_control_a_terminal() {
    use std::io::{BufRead, BufReader};
    let _alone = alone();
    let mut command = cli("agent --listen 127.0.0.1:0 --cores 1");
    let command = command.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut agent = KilledOnDrop(command.spawn().unwrap());
    let mut log = BufReader::new(agent.0.stderr.take().unwrap()).lines();
    let addr = log.find_map(|line| {
        let line = line.unwrap();
        let (_, addr) = line.split_once("agent listening addr=")?;
        Some(addr.trim().to_owned())
    });
    let addr = addr.unwrap();
    let log = std::thread::spawn(move || log.map_while(Result::ok).collect::<Vec<_>>());

    let server = recording::http();
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, script: String| {
        let path = dir.path().join(name);
        std::fs::write(&path, script).unwrap();
        path.display().to_string()
    };
    let url = format!("http://{}/", server.addr);
    let sometimes = format!(
        "local calls = 0
        function generate(ctx)
            calls = calls + 1
            if calls == 1 then print('said \\27[31mX\\nFORGED') end
            if calls % 2 == 0 then error('boom \\27[31mX\\nFORGED') end
            return {{ url = '{url}' }}
        end"
    );
    let rhai = format!(
        "fn generate(ctx) {{
            print(\"said \\x1b[31mX\\nFORGED\");
            #{{ method: \"GET\", url: \"{url}\" }}
        }}"
    );
    let sometimes = write("sometimes.lua", sometimes);
    let rhai = write("prints.rhai", rhai);
    let never = write("never.lua", "error('boom \\27[31mX\\nFORGED')".into());
    let test = format!("--url {url} --rps 20 --duration 1s --cores 1");
    let mut lines = Vec::new();
    for (command, plugin, said) in [
        ("test".to_string(), &sometimes, &["said ", "boom "][..]),
        ("test".to_string(), &rhai, &["said "]),
        (format!("leader --workers {addr}"), &sometimes, &["boom "]),
        (format!("leader --workers {addr}"), &never, &["boom "]),
    ] {
        let log = run(&format!("{command} {test} --plugin {plugin}")).stderr;
        for said in said {
            let shown = format!(r"{said}\u{{1b}}[31mX\nFORGED");
            assert!(log.contains(&shown), "{command} {plugin}: {log}");
        }
        lines.extend(log.lines().map(str::to_owned));
    }
    // Here the error is for people, who also want to see where the plugin was.
    let ended = run(&format!("test {test} --plugin {never}"));
    let shown = "boom \\u{1b}[31mX\nFORGED\nstack traceback:\n    [C]: ";
    assert!(ended.stderr.contains(shown), "{}", ended.stderr);
    assert!(!ended.stderr.contains('\x1b'), "{}", ended.stderr);
    // A leader has words of its own as well.
    let other = serde_json::json!({
        "protocol_version": 0,
        "release": "of \u{1b}[31mX\nFORGED",
    });
    let client = https(&machine().dir().files(Kind::Leader));
    let request = client.post(format!("https://{addr}/cluster/prepare"));
    let request = request.header("Content-Type", "application/json");
    let answer = request.body(other.to_string()).send().unwrap();
    let status = answer.status();
    assert_eq!(status, 409, "{}", answer.text().unwrap());
    drop(agent);
    let of_agent = log.join().unwrap();
    for said in ["said ", "boom ", "of "] {
        let has_said = |line: &String| line.contains(&format!(r"{said}\u{{1b}}[31mX\nFORGED"));
        assert!(of_agent.iter().any(has_said), "{of_agent:#?}");
    }
    for line in lines.iter().chain(&of_agent) {
        assert!(!line.contains('\x1b'), "{line:?}");
        assert!(!line.starts_with("FORGED"), "{line:?}");
    }
}

/// One worker cannot keep up. When a limit ends the test, it still sends what was
/// due before, whoever has noticed the limit.
#[test]
fn a_limit_ends_a_test_in_the_same_way_with_and_without_a_leader() {
    let _alone = alone();
    let dir = tempfile::tempdir().unwrap();
    // It never does.
    let server = server_that_stops_answering(usize::MAX);
    let plugin = dir.path().join("slow.lua");
    let script = "local target
        function init(targets) target = targets[1] end
        function generate(ctx)
            local done = os.clock() + 0.1
            while ctx.core_id == 1 and os.clock() < done do end
            return { url = target }
        end";
    std::fs::write(&plugin, script).unwrap();
    let agent = start_agent_with(2, None);
    let test = format!(
        "--url http://{server} --plugin {} --plugin-call-timeout 5s --cores 2 --rps 100
         --duration 50s --control-interval 1s --max-bytes 1000 --drain-timeout 120s
         --timeout 60s --output json",
        plugin.display()
    );
    for args in [
        format!("test {test}"),
        format!("leader --workers {agent} {test}"),
    ] {
        let mut command = cli(&args);
        command.args(["--require", "error-rate < 5"]);
        let ended = Ended::new(command.output().unwrap());
        assert_eq!(ended.code, 0, "{args}: {}", ended.stderr);
        let result = ended.json();
        assert_eq!(result["abandoned_requests"], 0, "{args}: {result}");
        // Well before the end of the duration.
        assert!(result["total_requests"].as_u64() < Some(3000), "{result}");
    }
}

#[test]
fn a_plugin_that_does_not_finish_loading_is_a_wrong_argument() {
    let _alone = alone();
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("endless.lua");
    std::fs::write(&plugin, "while true do end").unwrap();
    let server = recording::http();
    let options = format!(
        "--output json --plugin-load-timeout 200ms --plugin {}",
        plugin.display()
    );
    for args in both_ways(&server, &options) {
        let ended = run(&args);
        assert_eq!(ended.code, 2, "{args}: {}", ended.stderr);
        let error = ended.json()["error"].to_string();
        assert!(error.contains("longer than the limit of 200ms"), "{error}");
    }
    assert!(server.requests().is_empty());
}

/// The result is not that of the test that was asked for.
#[test]
fn a_test_that_loses_an_agent_has_a_result_and_an_error() {
    let _alone = alone();
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("broken.lua");
    std::fs::write(&plugin, "function generate(ctx) error('no idea') end").unwrap();
    let agent = start_agent(None);
    let ended = run(&format!(
        "leader --workers {agent} --url http://127.0.0.1:1/ --plugin {} --duration 1s \
         --cores 1 --output json",
        plugin.display()
    ));
    assert_eq!(ended.code, 1, "{}", ended.stderr);
    let result = ended.json();
    assert!(result["generator_errors"].as_u64().unwrap() > 0);
    let error = result["error"].as_str().unwrap();
    assert!(error.contains("no request was sent"), "{error}");
    assert_eq!(result["verdict"]["passed"], false);
}

#[test]
fn nobody_reading_the_result_is_an_error_and_no_panic() {
    let _alone = alone();
    let server = recording::http();
    let [args, _] = both_ways(&server, "");
    let mut child = cli(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let ended = Ended::new(child.wait_with_output().unwrap());
    assert_eq!(ended.code, 1);
    assert!(!ended.stderr.contains("panicked"), "{}", ended.stderr);
    assert!(ended.stderr.contains("cannot write the result"));
}

#[test]
fn help_is_no_error() {
    for args in ["--help", "--version", "test --help", "leader --help"] {
        let ended = run(args);
        assert_eq!(ended.code, 0);
        assert!(!ended.stdout.is_empty());
    }
}

#[test]
fn redis_commands_and_passwords_reach_the_server_but_not_the_output() {
    let _alone = alone();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("password");
    std::fs::write(&file, "example-from-file\n").unwrap();
    let agent = start_agent(None);
    for (how, password) in [
        (
            format!("--redis-password-file {}", file.display()),
            "example-from-file",
        ),
        (String::new(), "example-from-env"),
    ] {
        for command in ["test".to_owned(), format!("leader --workers {agent}")] {
            let server = recording::redis();
            let args = format!(
                "{command} --url redis://{} --rps 20 --duration 1s --cores 1 --redis-db 3 \
                 --redis-command SET --redis-arg key --redis-arg -1 {how}",
                server.addr
            );
            let ended = Ended::new(
                cli(&args)
                    .env("NETANVIL_REDIS_PASSWORD", "example-from-env")
                    .output()
                    .unwrap(),
            );
            assert_eq!(ended.code, 0, "{args}: {}", ended.stderr);
            let sent = server.distinct().join("\n");
            for expected in ["SET", "key", "-1", "SELECT", password] {
                assert!(sent.contains(expected), "{args}: no {expected} in {sent}");
            }
            for output in [&ended.stdout, &ended.stderr] {
                assert!(!output.contains("example-from"), "{output}");
            }
        }
    }
}

/// What went through a proxy on one connection.
#[derive(Debug, Default)]
struct Connection {
    /// The first bytes from the client.
    start: Vec<u8>,
    to_server: u64,
    to_client: u64,
    /// Directions that have ended.
    ended: u8,
}

type Connections = Arc<Mutex<Vec<Connection>>>;

/// Pass on what arrives, and count it even if the receiver is already gone. A
/// server may go on without end, so not forever.
fn pass_on(mut from: TcpStream, mut to: TcpStream, count: impl Fn(&[u8])) {
    let mut buf = vec![0; 64 * 1024];
    let mut in_vain = 0;
    while let Ok(n @ 1..) = from.read(&mut buf) {
        count(&buf[..n]);
        if in_vain > 0 || to.write_all(&buf[..n]).is_err() {
            in_vain += n;
        }
        if in_vain > 4 << 20 {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

fn counting_proxy(server: SocketAddr) -> (SocketAddr, Connections) {
    // Of this process only. With 127.0.0.1, the port may just have been that of
    // another server, whose clients would be counted if they still try.
    let [_, high, middle, low] = std::process::id().to_be_bytes();
    let own = Ipv4Addr::new(127, high + 1, middle, low);
    let listener = TcpListener::bind((own, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Connections::default();
    let all = connections.clone();
    std::thread::spawn(move || {
        for (i, client) in listener.incoming().enumerate() {
            let client = client.unwrap();
            let server = TcpStream::connect(server).unwrap();
            all.lock().unwrap().push(Connection::default());
            let (client2, server2) = (client.try_clone().unwrap(), server.try_clone().unwrap());
            let (up, down) = (all.clone(), all.clone());
            std::thread::spawn(move || {
                pass_on(client, server, |data| {
                    let this = &mut up.lock().unwrap()[i];
                    let missing = 16 - this.start.len();
                    this.start.extend(data.iter().take(missing));
                    this.to_server += data.len() as u64;
                });
                up.lock().unwrap()[i].ended += 1;
            });
            std::thread::spawn(move || {
                pass_on(server2, client2, |data| {
                    down.lock().unwrap()[i].to_client += data.len() as u64;
                });
                down.lock().unwrap()[i].ended += 1;
            });
        }
    });
    (addr, connections)
}

/// Sizes used to be ignored in some modes, which then transferred nothing. What
/// the client says it sent is no evidence.
#[test]
fn as_many_bytes_arrive_as_the_sizes_say() {
    let _alone = alone();
    let server = netanvil_test_servers::tcp::start_tcp_echo();
    let agent = start_agent(None);
    // Per request: the least and the most that has to arrive at the server, and
    // that has to come back.
    for (args, up, down) in [
        ("stream --request-size 3000", 3000..=3000, 0..=0),
        ("stream", 65_535..=65_535, 0..=0),
        ("stream --payload abcd", 4..=4, 0..=0),
        (
            "bidir --request-size 3000 --response-size 500",
            3000..=3000,
            500..=500,
        ),
        ("bidir", 65_535..=65_535, 65_535..=65_535),
        // The server does not stop after as much as was asked for.
        ("maerts", 0..=0, 65_535..=u64::MAX),
        ("rr --request-size uniform:100,200", 100..=206, 100..=206),
        ("crr --request-size 7", 7..=7, 7..=7),
    ] {
        for how in ["test".into(), format!("leader --workers {agent}")] {
            let (addr, connections) = counting_proxy(server.addr);
            let args = format!(
                "{how} --url tcp://{addr} --rps 20 --duration 1s --cores 1 --output json \
                 --mode {args}"
            );
            let ended = run(&args);
            assert_eq!(ended.code, 0, "{args}: {}", ended.stderr);
            let result = ended.json();
            assert_eq!(result["total_errors"], 0, "{args}: {result}");
            assert_eq!(result["abandoned_requests"], 0, "{args}: {result}");
            let requests = result["total_requests"].as_u64().unwrap();
            assert!(requests > 10, "{args}: {result}");

            let is_right = |bytes: u64, each: &RangeInclusive<u64>| {
                let most = each.end().saturating_mul(requests);
                (each.start() * requests..=most).contains(&bytes)
            };
            let is_complete = |connections: &[Connection]| {
                let sum = |bytes: fn(&Connection) -> u64| connections.iter().map(bytes).sum();
                // Each connection begins with a header of 10 bytes.
                connections
                    .iter()
                    .all(|c| c.ended == 2 && c.start.starts_with(&[0xF0, 10]))
                    && is_right(sum(|c| c.to_server - 10), &up)
                    && is_right(sum(|c| c.to_client), &down)
            };
            // An agent closes its connections a moment after the result.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let connections = connections.lock().unwrap();
                if is_complete(&connections) {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{args}: {requests} requests with {up:?} bytes up and {down:?} down, but \
                     {connections:?}"
                );
                drop(connections);
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

/// These were only there for `test`, or did nothing for `leader`.
#[test]
fn options_reach_the_target_through_the_leader() {
    let _alone = alone();
    let agent = start_agent(None);
    let leader = |args: &str| {
        let ended = run(&format!("leader --workers {agent} --cores 1 {args}"));
        assert_eq!(ended.code, 0, "{args}: {}", ended.stderr);
    };

    let http = recording::http_with_headers();
    leader(&format!(
        "--url http://{}/ --rps 20 --duration 1s --method POST --payload-hex 7b7d \
         --connection-policy always-new",
        http.addr
    ));
    let requests = http.distinct();
    assert_eq!(requests.len(), 1, "{requests:?}");
    for expected in ["POST / ", "content-length: 2", "connection: close"] {
        assert!(requests[0].contains(expected), "{requests:?}");
    }
    assert_eq!(http.connections(), http.requests().len());

    let tcp = recording::tcp_echo();
    leader(&format!(
        "--url tcp://{} --rps 20 --duration 1s --payload ping --framing delimiter --delimiter ;",
        tcp.addr
    ));
    let sent = tcp.requests().concat();
    assert!(sent.starts_with(b"ping;"), "{sent:?}");
}

#[test]
fn redis_connections_follow_the_policy() {
    let _alone = alone();
    let connections = |policy: &str| {
        let server = recording::redis();
        let ended = run(&format!(
            "test --url redis://{} --rps 20 --duration 1s --cores 1 --connection-policy {policy}",
            server.addr
        ));
        assert_eq!(ended.code, 0, "{policy}: {}", ended.stderr);
        (server.connections(), server.requests().len())
    };
    let (each, requests) = connections("always-new");
    assert!(requests > 10);
    assert_eq!(each, requests);
    let (shared, requests) = connections("keepalive");
    assert!(shared < requests, "{shared} connections for {requests}");
}

/// Its files would be mixed with those of the test before, or replace them.
#[test]
fn a_directory_with_an_event_log_is_not_used_again() {
    let _alone = alone();
    let server = recording::http();
    let dir = tempfile::tempdir().unwrap();
    let test = |cores| {
        run(&format!(
            "test --url http://{}/ --rps 50 --duration 1s --cores {cores} --event-log-dir {}",
            server.addr,
            dir.path().display()
        ))
    };
    let log = || {
        let files = std::fs::read_dir(dir.path()).unwrap().map(|file| {
            let file = file.unwrap();
            (file.file_name(), std::fs::read(file.path()).unwrap())
        });
        files.collect::<std::collections::BTreeMap<_, _>>()
    };
    let first = test(2);
    assert_eq!(first.code, 0, "{}", first.stderr);
    let (kept, sent) = (log(), server.requests().len());

    let second = test(1);
    assert_eq!(second.code, 2, "{}", second.stderr);
    for expected in [
        dir.path().to_str().unwrap(),
        "events_core_0.arrow",
        "use another directory",
    ] {
        assert!(second.stderr.contains(expected), "{}", second.stderr);
    }
    assert_eq!(server.requests().len(), sent, "load was sent");
    assert_eq!(log(), kept);
}

/// Not even root can create a file there.
#[test]
fn an_event_log_that_cannot_be_created_is_a_wrong_configuration() {
    let _alone = alone();
    let server = recording::http();
    let ended = run(&format!(
        "test --url http://{}/ --rps 50 --duration 1s --cores 1 --event-log-dir /proc/self",
        server.addr
    ));
    assert_eq!(ended.code, 2, "{}", ended.stderr);
    let expected = "cannot create the event log: /proc/self/events_core_0.arrow";
    assert!(ended.stderr.contains(expected), "{}", ended.stderr);
    assert!(server.requests().is_empty());
}

/// Each agent has its own log.
#[test]
fn agents_write_event_logs_for_the_leader() {
    let _alone = alone();
    let server = recording::http();
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let agents = dirs.each_ref().map(|dir| start_agent(Some(dir.path())));
    let test = format!(
        "--url http://{}/ --rps 50 --duration 1s --cores 1 --event-log-dir events",
        server.addr
    );
    let ended = run(&format!("leader --workers {} {test}", agents.join(",")));
    assert_eq!(ended.code, 0, "{}", ended.stderr);
    for dir in &dirs {
        let files = std::fs::read_dir(dir.path().join("events")).unwrap();
        let sizes: Vec<_> = files
            .map(|f| f.unwrap().metadata().unwrap().len())
            .collect();
        assert!(!sizes.is_empty() && sizes.iter().all(|size| *size > 0));
    }
    let sent = server.requests().len();
    let again = run(&format!("leader --workers {} {test}", agents.join(",")));
    assert_eq!(again.code, 2, "{}", again.stderr);
    assert!(again.stderr.contains("exists already"), "{}", again.stderr);
    assert_eq!(server.requests().len(), sent, "load was sent");

    let ended = run(&format!("leader --workers {} {test}", start_agent(None)));
    assert_eq!(ended.code, 2);
    assert!(ended.stderr.contains("--artifact-dir"), "{}", ended.stderr);
}

/// Errors end up in logs.
#[test]
fn a_wrong_value_is_only_repeated_if_it_cannot_be_secret() {
    let secret = "c2VjcmV0";
    let test = "test --url http://127.0.0.1:1/";
    for (command, expected) in [
        (format!("{test} --header X={secret}"), "'...' for '--header"),
        (format!("{test} --header=X={secret}"), "'...' for '--header"),
        (format!("{test} -H X={secret}"), "'...' for '--header"),
        (
            format!("leader --url http://a/ --workers a:1,me:{secret}@a:1"),
            "'...' for '--workers",
        ),
        (
            format!("leader-server --workers me:{secret}@a:1"),
            "'...' for '--workers",
        ),
        // Without the quotes that these need.
        (format!("{test} --header X: {secret}"), "needs quotes"),
        (
            format!("leader --url http://a/ --workers a:1, me:{secret}@b:1"),
            "needs quotes",
        ),
        (format!("{test} --urk {secret}"), "'--urk'"),
        (
            format!("{test} --no-spin={secret}"),
            "'...' for '--no-spin'",
        ),
        (secret.to_string(), "unrecognized subcommand '...'"),
        (format!("tests{secret}"), "unrecognized subcommand '...'"),
        ("tets".into(), "unrecognized subcommand 'tets'"),
        (format!("{test} --payload-hex {secret}"), "invalid hex"),
        (
            format!("test --url htps://a/?key={secret}"),
            "invalid target: ",
        ),
        (
            format!("test --url http://[{secret}]/"),
            "invalid http target",
        ),
        (
            format!("test --url http://a:x/?key={secret}"),
            "invalid http target: ",
        ),
        (format!("{test} --header X:{secret}:\u{1}"), "header 'x'"),
        (format!("{test} --header X\u{1}{secret}:1"), "(header 1)"),
        (format!("{test} --rps abc"), "'abc' for '--rps"),
        (format!("{test} --duration abc"), "'abc' for '--duration"),
    ] {
        let is_test = !command.starts_with("leader-server");
        let output = if is_test { " --output json" } else { "" };
        let ended = run(&format!("{command}{output}"));
        assert_eq!(ended.code, 2, "{command}: {}", ended.stderr);
        assert!(
            ended.stderr.contains(expected),
            "{command}: {}",
            ended.stderr
        );
        assert!(!ended.stderr.contains(secret), "{}", ended.stderr);
        assert!(!ended.stdout.contains(secret), "{}", ended.stdout);
        assert_eq!(ended.stdout.contains(expected), is_test, "{}", ended.stdout);
    }
}

#[test]
fn a_leader_daemon_does_not_ignore_half_of_the_external_metrics() {
    let dir = tempfile::tempdir().unwrap();
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    for (args, expected) in [
        (
            "--external-metrics-url http://a/",
            "--external-metrics-field",
        ),
        ("--external-metrics-field load", "--external-metrics-url"),
        (
            "--external-metrics-url file:///load --external-metrics-field load",
            "--external-metrics-url: must be an http or https URL",
        ),
        (
            "--external-metrics-url me:c2VjcmV0@a/ --external-metrics-field load",
            "--external-metrics-url: must be an http or https URL",
        ),
        (
            "--external-metrics-url http://me:c2VjcmV0@a:x/ --external-metrics-field load",
            "--external-metrics-url: invalid port",
        ),
    ] {
        // The address is taken, so that it ends even if it accepts the options.
        let ended = run(&format!(
            "leader-server --workers 127.0.0.1:1 --listen {} --results-dir {} {args}",
            taken.local_addr().unwrap(),
            dir.path().display()
        ));
        assert_eq!(ended.code, 2, "{}", ended.stderr);
        assert!(ended.stderr.contains(expected), "{}", ended.stderr);
        assert!(!ended.stderr.contains("c2VjcmV0"), "{}", ended.stderr);
    }
}

/// Also for the services, whose exit code a supervisor looks at.
#[test]
fn missing_certificates_are_a_wrong_configuration() {
    let empty = tempfile::tempdir().unwrap();
    let results = empty.path().join("results");
    for args in [
        "agent --listen 127.0.0.1:0 --cores 1".to_string(),
        format!(
            "leader-server --listen 127.0.0.1:0 --workers a:1 --results-dir {}",
            results.display()
        ),
        "leader --workers a:1 --url http://127.0.0.1:1/".into(),
        "test --api-port 0 --url http://127.0.0.1:1/".into(),
    ] {
        let mut command = cli(&args);
        let command = command.args(["--certs".as_ref(), empty.path()]);
        let ended = Ended::new(command.output().unwrap());
        assert_eq!(ended.code, 2, "{args}: {}", ended.stderr);
        assert!(ended.stderr.contains("needs certificates"), "{args}");
    }
}

#[test]
fn steps_that_never_happen_are_pointed_out() {
    let _alone = alone();
    let server = recording::http();
    for args in both_ways(&server, "--rate-mode step --steps 0s:20,1s:30,5s:40") {
        // The rate is in the steps.
        let ended = run(&args.replace("--rps 50 ", ""));
        assert_eq!(ended.code, 0, "{args}: {}", ended.stderr);
        let expected = "the test ends after 1s, so these steps never happen: 1s, 5s";
        assert!(ended.stderr.contains(expected), "{}", ended.stderr);
    }
}

/// The URLs of a hybrid plugin are in its script.
#[test]
fn new_targets_without_an_effect_are_refused_by_a_test_on_this_machine() {
    use std::io::{BufRead, BufReader};
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let dir = tempfile::tempdir().unwrap();
    let hybrid = dir.path().join("hybrid.lua");
    let script = format!(
        "function configure() return {{ method = 'GET', url_patterns = {{
            {{ pattern = '{url}', weight = 1 }} }} }} end"
    );
    std::fs::write(&hybrid, script).unwrap();
    let plugin = format!("--plugin {} --plugin-type hybrid", hybrid.display());
    // Nobody can call it.
    let local = dir.path().join("local.lua");
    let script = format!(
        "local function update_targets(targets) end
         function generate(ctx) return {{ url = '{url}' }} end"
    );
    std::fs::write(&local, script).unwrap();
    let local = format!("--plugin {}", local.display());
    let warning = "the plugin did not notice the new targets";
    for (options, code, warns) in [
        (plugin.as_str(), 409, false),
        (&local, 200, true),
        ("", 200, false),
    ] {
        let mut child = long_test(server.addr, &format!("--api-port 0 {options}"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(child.stderr.take().unwrap()).lines();
        let api = url_of_api(&mut log);
        let (warned, warning_of) = std::sync::mpsc::channel();
        let log = std::thread::spawn(move || {
            let lines = log.map_while(Result::ok);
            let warnings = lines.filter(|line| line.contains(warning));
            for _ in warnings {
                let _ = warned.send(());
            }
        });
        let client = https(&machine().dir().files(Kind::Operator));
        let request = client.put(format!("{api}/targets"));
        let request = request.header("content-type", "application/json");
        let answer = request.body(format!(r#"{{"targets": ["{url}"]}}"#)).send();
        let has_warned = warns && warning_of.recv_timeout(SECOND * 10).is_ok();
        child.kill().unwrap();
        child.wait().unwrap();
        log.join().unwrap();
        let answer = answer.unwrap();
        assert_eq!(answer.status(), code, "{options}");
        assert_eq!(has_warned, warns, "{options}");
        if code == 409 {
            let said = answer.text().unwrap();
            assert!(said.contains("hybrid plugin"), "{said}");
        }
    }
}
