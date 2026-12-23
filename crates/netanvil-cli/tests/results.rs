//! Runs the real binary the way a script does: what is on stdout, and what the
//! exit code says.

use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};

use netanvil_agent::AgentServer;
use netanvil_test_servers::recording::{self, Recording};
use serde_json::Value;

/// Every test has a spinning timer thread, so tests that ran at the same time
/// would starve each other.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// `args` are separated by spaces. The log is as verbose as possible, so that
/// everything shows that goes to the wrong place.
fn cli(args: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"));
    command
        .args(args.split_whitespace())
        .env("RUST_LOG", "debug,wasmtime=off,cranelift=off")
        .env_remove("NETANVIL_REDIS_PASSWORD")
        .env_remove("NETANVIL_AGENT_TOKEN");
    command
}

struct Ended {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Ended {
    fn new(output: Output) -> Self {
        Self {
            code: output.status.code().unwrap(),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    /// The one document that has to be on stdout.
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("{e}: {:?}", self.stdout))
    }
}

fn run(args: &str) -> Ended {
    Ended::new(cli(args).output().unwrap())
}

fn start_agent(artifacts: Option<&std::path::Path>) -> String {
    let mut server = AgentServer::new("127.0.0.1:0", 1, None).unwrap();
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
        assert_eq!(result["total_requests"], result["total_errors"]);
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

    let ended = run(&format!("leader --workers {} {test}", start_agent(None)));
    assert_eq!(ended.code, 1);
    assert!(ended.stderr.contains("--artifact-dir"), "{}", ended.stderr);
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
            "http or https",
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
    }
}
