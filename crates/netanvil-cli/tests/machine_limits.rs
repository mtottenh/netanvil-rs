//! What users of the real binary learn about the limits of a machine, whether it
//! is their own or that of an agent. The limit on open files is one that a test
//! can choose for a process.

mod clients;

use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use clients::https;
use netanvil_certs::testing::machine;
use netanvil_serve::Kind;
use netanvil_test_servers::recording;
use netanvil_types::{
    ConnectionConfig, ConnectionPolicy, HttpProtocolConfig, ProtocolConfig, RateConfig, TestConfig,
    MORE_FILES,
};
use serde_json::Value;

/// Every test has a spinning timer thread at real-time priority. If there are few
/// CPUs, tests that ran at the same time would starve each other.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// The binary, in a process that may only have this many open files. The shell
/// can redirect its output. Files that this test happens to have inherited, like
/// the lock of a script that runs it, are not passed on: they would count.
fn limited(files: u32, redirect: &str, log: &str, args: &[&str]) -> Command {
    let mut command = Command::new("sh");
    command
        .args(["-c", &format!("ulimit -n $0 && exec \"$@\" {redirect}")])
        .arg(files.to_string())
        .arg(env!("CARGO_BIN_EXE_netanvil-cli"))
        .args(args)
        .env("NO_COLOR", "1")
        .env("NETANVIL_CERTS", machine().dir().path())
        .env("RUST_LOG", log)
        .stdin(Stdio::null());
    let only_standard_streams = || {
        let flags = libc::CLOSE_RANGE_CLOEXEC as libc::c_int;
        // SAFETY: no pointers. Closing them at once would close one that `Command` needs.
        match unsafe { libc::close_range(3, libc::c_uint::MAX, flags) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    };
    // SAFETY: a single system call, which is allowed after a fork.
    unsafe { command.pre_exec(only_standard_streams) };
    command
}

/// The exit code, and all that it says in this order.
fn run(files: u32, log: &str, args: &[&str]) -> (i32, String) {
    let output = limited(files, "2>&1", log, args).output().unwrap();
    let said = String::from_utf8(output.stdout).unwrap();
    (output.status.code().unwrap(), said)
}

/// The exit code, and the document for another program on stdout.
fn json(files: u32, args: &[&str]) -> (i32, Value) {
    let args = [args, &["--output", "json"]].concat();
    let output = limited(files, "", "debug", &args).output().unwrap();
    let document = serde_json::from_slice(&output.stdout);
    let document = document.unwrap_or_else(|e| panic!("{e}: {output:?}"));
    (output.status.code().unwrap(), document)
}

struct Agent {
    process: Child,
    addr: String,
}

impl Agent {
    /// With one core, unless a test asks for more.
    fn start(name: &str, files: u32) -> Self {
        let args = ["agent", "--listen", "127.0.0.1:0", "--cores", "1"];
        let args = [&args[..], &["--node-id", name]].concat();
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
    let (code, said) = run(16, "off", &args("8"));
    assert_eq!(code, 2, "{said}");
    let reasons = [
        "too few open files for 8 workers",
        "may have 16 and has",
        "LimitNOFILE",
        "fewer workers (--cores)",
    ];
    assert!(reasons.iter().all(|r| said.contains(r)), "{said}");
    let (code, document) = json(16, &args("8"));
    assert_eq!(code, 2, "{document}");
    let error = document["error"].as_str().unwrap();
    assert!(reasons.iter().all(|r| error.contains(r)), "{error}");
    assert_eq!(server.connections(), 0);
    // The last of the remedies.
    let (code, said) = run(16, "off", &args("1"));
    assert_eq!(code, 0, "{said}");
    assert!(server.connections() > 0);
}

/// There is none with which it starts and then cannot do its work.
#[test]
fn with_any_number_of_files_a_test_works_or_says_that_it_needs_more() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let dir = tempfile::tempdir().unwrap();
    let mut args = vec!["test", "--url", &url, "--cores", "1"];
    args.extend(["--rps", "50", "--duration", "200ms"]);
    let api = ["--api-port", "0"];
    for (extra, logged) in [(&[][..], false), (&api, false), (&[], true), (&api, true)] {
        let works: Vec<_> = (4..=24)
            .map(|files| {
                let case = format!("{extra:?}, event log: {logged}, {files} files");
                let log = dir.path().join(format!("{}-{files}", extra.len()));
                let mut args = [&args[..], extra].concat();
                if logged {
                    args.extend(["--event-log-dir", log.to_str().unwrap()]);
                }
                let before = server.connections();
                // The shell would need another file to redirect the output.
                let output = limited(files, "", "off", &args).output().unwrap();
                let code = output.status.code().unwrap();
                let said = format!("{output:?}");
                assert!(!said.contains("panicked"), "{case}: {said}");
                if code != 0 {
                    assert!(said.contains("LimitNOFILE"), "{case}: {said}");
                    assert_eq!(server.connections(), before, "{case}: {said}");
                }
                code == 0
            })
            .collect();
        assert!(works.is_sorted(), "{works:?}");
        assert!(!works[0] && works[20], "{works:?}");
    }
}

#[test]
fn a_test_says_if_some_workers_cannot_have_a_connection() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let mut args = vec!["test", "--url", &url, "--cores", "3"];
    args.extend(["--rps", "30", "--duration", "200ms"]);
    let warned: Vec<_> = (18..=30)
        .map(|files| run(files, "off", &args))
        .filter(|(code, _)| *code != 2)
        .map(|(_, said)| said.contains("not all of the 3 workers can have a connection"))
        .collect();
    // With one file for connections and with two, but not with three.
    assert_eq!(warned[..3], [true, true, false], "{warned:?}");
    assert!(!warned[3..].contains(&true), "{warned:?}");
}

/// It either ends at once and says why, or it answers.
#[test]
fn an_agent_that_could_not_answer_does_not_start() {
    let _alone = alone();
    let client = https(&machine().dir().files(Kind::Leader));
    let args = ["agent", "--listen", "127.0.0.1:0", "--cores", "1"];
    let mut files = 4;
    let (_agent, addr, log) = loop {
        assert!(files < 30, "no agent starts");
        // The shell would need another file to redirect the output.
        let mut command = limited(files, "", "info", &args);
        let command = command.stdout(Stdio::null()).stderr(Stdio::piped());
        let mut process = command.spawn().unwrap();
        let log = BufReader::new(process.stderr.take().unwrap());
        let mut agent = Agent {
            process,
            addr: String::new(),
        };
        let mut lines = log.lines().map_while(Result::ok);
        let mut said = String::new();
        let mut listening = lines.by_ref().inspect(|line| said += line);
        let line = listening.find(|line| line.contains("agent listening"));
        let addr = line.map(|line| {
            let addr = line.split("addr=").nth(1).unwrap();
            addr.split_whitespace().next().unwrap().to_owned()
        });
        let answers = addr.as_ref().is_some_and(|addr| {
            let answer = client.get(format!("https://{addr}/info")).send();
            answer.is_ok_and(|answer| answer.status().is_success())
        });
        if answers {
            break (agent, addr.unwrap(), lines);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = agent.process.try_wait().unwrap() {
                break status;
            }
            let hangs = "it neither answers nor ends";
            assert!(Instant::now() < deadline, "{files}: {hangs}: {said}");
            std::thread::sleep(Duration::from_millis(20));
        };
        lines.for_each(|line| said += &line);
        assert!(!status.success(), "{files}: {said}");
        assert!(said.contains("LimitNOFILE"), "{files}: {said}");
        assert!(!said.contains("panicked"), "{files}: {said}");
        files += 1;
    };
    drop(client);

    // It has a file for one of these. That there is none for the other is only
    // said once, however often it tries, and whoever comes and goes meanwhile.
    let clients = || [(); 2].map(|()| TcpStream::connect(&addr).unwrap());
    let first = clients();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || log.for_each(|line| drop(tx.send(line))));
    let about = |line: &String| line.contains("cannot accept connections");
    let patience = Duration::from_secs(5);
    while !about(&rx.recv_timeout(patience).expect("it says nothing")) {}
    drop(first);
    for _ in 0..10 {
        let some = clients();
        std::thread::sleep(Duration::from_millis(150));
        drop(some);
    }
    assert_eq!(rx.try_iter().find(about), None);
}

/// Also the connection of the leader is one of its files.
#[test]
fn with_any_number_of_files_an_agent_runs_a_test_or_refuses_it() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let works: Vec<_> = (13..=20)
        .map(|files| {
            let agent = Agent::start("small", files);
            let mut args = vec!["leader", "--workers", &agent.addr, "--url", &url];
            args.extend(["--rps", "50", "--duration", "200ms"]);
            let before = server.connections();
            let (code, said) = run(2_000, "off", &args);
            if code != 0 {
                assert_eq!(code, 2, "{files}: {said}");
                assert!(said.contains("LimitNOFILE"), "{files}: {said}");
                assert_eq!(server.connections(), before, "{files}: {said}");
            }
            code == 0
        })
        .collect();
    assert!(works.is_sorted(), "{works:?}");
    assert!(!works[0] && works[7], "{works:?}");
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
    // Then some fail, and the report and the log say what to do about that.
    let advice = format!("client-side failure: Too many open files (os error 24). {MORE_FILES}");
    assert_eq!(
        said.matches(&format!("first: {advice}")).count(),
        1,
        "{said}"
    );
    let logged = format!("a request failed: {advice}");
    assert_eq!(said.matches(&logged).count(), 1, "{said}");
    let logged = said.find(ABOUT_ABANDONED).unwrap();
    assert!(logged < said.find(&in_the_result).unwrap(), "{said}");

    let (_, result) = json(100, &args);
    let warnings = result["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{result}");
    assert!(warnings[0].as_str().unwrap().contains(ABOUT_ABANDONED));
    // Nothing to say: no field.
    let (code, result) = json(2_000, &args);
    assert_eq!((code, result.get("warnings")), (0, None));
}

#[test]
fn a_leader_says_which_agent_a_warning_is_about() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let (small, large) = (Agent::start("small", 100), Agent::start("large", 2_000));
    let workers = format!("{},{}", large.addr, small.addr);
    // Ten per second for up to 30 s each, half of them for each agent. The rate is
    // not in the configuration that they get.
    let load = ["--rps", "10", "--duration", "1s", "--max-connections"];
    let test = ["leader", "--workers", &workers, "--url", &url];
    let args = [&test[..], &load, &["5000"]].concat();
    let warning = "the test may have 150 connections";

    let (code, said) = run(2_000, "warn", &args);
    assert_eq!(code, 0, "{said}");
    assert_eq!(said.matches(warning).count(), 2, "{said}");
    let logged = format!("small ({}): {warning}", small.addr);
    assert!(said.contains(&logged), "{said}");
    let lines: Vec<_> = said.lines().collect();
    let shown = format!("      warning: {warning}");
    let shown = lines.iter().position(|line| line.starts_with(&shown));
    let about = lines[shown.unwrap() - 1];
    assert!(about.starts_with("    small: "), "{said}");

    let (_, result) = json(2_000, &args);
    let agents = result["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 2);
    for agent in agents {
        if agent["id"] == "large" {
            assert_eq!(agent.get("warnings"), None, "{result}");
            continue;
        }
        let warnings = agent["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1, "{result}");
        assert!(warnings[0].as_str().unwrap().contains(warning), "{result}");
    }
}

#[test]
fn a_leader_says_why_an_agent_refuses_a_test() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let agent = Agent::start("small", 40);
    let mut args = vec!["leader", "--workers", &agent.addr, "--url", &url];
    args.extend(["--rps", "20", "--duration", "1s"]);
    let (code, said) = run(2_000, "off", &args);
    assert_eq!(code, 0, "{said}");
    let served = server.connections();
    args.extend(["--cores", "20"]);
    let agent = format!("small ({}): ", agent.addr);
    let reasons = ["1 of 1 agents", &agent, "may have 40 and has"];
    let (code, said) = run(2_000, "off", &args);
    assert_eq!(code, 2, "{said}");
    assert!(reasons.iter().all(|r| said.contains(r)), "{said}");
    let (code, document) = json(2_000, &args);
    assert_eq!(code, 2, "{document}");
    let error = document["error"].as_str().unwrap();
    assert!(reasons.iter().all(|r| error.contains(r)), "{error}");
    assert_eq!(server.connections(), served);
}

/// The agent has ten files itself, among them the socket that it listens on and
/// those that tell it of signals.
#[test]
fn an_agent_with_too_few_files_refuses_a_test_instead_of_failing() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    for files in 24..=26 {
        let agent = Agent::start("small", files);
        let mut args = vec!["leader", "--workers", &agent.addr, "--url", &url];
        args.extend(["--rps", "20", "--duration", "500ms", "--cores", "8"]);
        let (code, said) = run(2_000, "off", &args);
        assert_eq!(code, 2, "{files} files: {said}");
    }
}

#[test]
fn an_agent_tells_whoever_starts_a_test_by_hand() {
    let _alone = alone();
    let server = recording::http();
    let agent = Agent::start("small", 100);
    let client = https(&machine().dir().files(Kind::Leader));
    let start = |workers| {
        let config = TestConfig {
            targets: vec![format!("http://{}/", server.addr)],
            duration: Duration::from_secs(1),
            drain_timeout: Some(Duration::from_secs(1)),
            rate: RateConfig::Static { rps: 200.0 },
            cores: workers,
            protocol: ProtocolConfig::Http(HttpProtocolConfig {
                connections: ConnectionConfig {
                    connection_policy: ConnectionPolicy::NoReuse,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        let url = format!("https://{}/test/start", agent.addr);
        let answer = client.post(url).json(&config).send().unwrap();
        (answer.status().as_u16(), answer.text().unwrap())
    };
    let (status, answer) = start(50);
    assert_eq!(status, 400, "{answer}");
    assert!(answer.contains("may have 100 and has"), "{answer}");

    let (status, answer) = start(1);
    assert_eq!(status, 200, "{answer}");
    let deadline = Instant::now() + Duration::from_secs(60);
    let result: Value = loop {
        let url = format!("https://{}/test/result", agent.addr);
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
