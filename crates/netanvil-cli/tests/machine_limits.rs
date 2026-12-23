//! What users of the real binary learn about the limits of a machine, whether it
//! is their own or that of an agent. The limit on open files is one that a test
//! can choose for a process.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};

use netanvil_test_servers::recording;
use serde_json::Value;

/// Every test has a spinning timer thread at real-time priority. If there are few
/// CPUs, tests that ran at the same time would starve each other.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// The binary, in a process that may only have this many open files.
fn limited(files: u32, log: &str, args: &[&str]) -> Command {
    let mut command = Command::new("sh");
    command
        .args(["-c", "ulimit -n $0 && exec \"$@\""])
        .arg(files.to_string())
        .arg(env!("CARGO_BIN_EXE_netanvil-cli"))
        .args(args)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", log)
        .stdin(Stdio::null());
    command
}

fn run(files: u32, log: &str, args: &[&str]) -> (Output, String) {
    let output = limited(files, log, args).output().unwrap();
    let said = [&output.stdout[..], &output.stderr[..]].concat();
    let said = String::from_utf8(said).unwrap();
    (output, said)
}

struct Agent {
    process: Child,
    addr: String,
}

impl Agent {
    fn start(files: u32, cores: &str) -> Self {
        let args = ["agent", "--listen", "127.0.0.1:0", "--cores", cores];
        let mut command = limited(files, "info", &args);
        let (log, writer) = std::io::pipe().unwrap();
        command.stdout(writer.try_clone().unwrap()).stderr(writer);
        let process = command.spawn().unwrap();
        // It keeps the other end of the pipe.
        drop(command);
        let mut lines = BufReader::new(log).lines().map_while(Result::ok);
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

/// More connections than files, all of which stay open.
const ABANDON: &str = "--connection-policy no-reuse --rps 200 --duration 1s --drain-timeout 1s";

#[test]
fn a_test_without_files_for_connections_is_refused() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let load = "--rps 20 --duration 500ms";
    let args = |cores| {
        let mut args = vec!["test", "--url", &url, "--cores", cores];
        args.extend(load.split(' '));
        args
    };
    let (output, said) = run(16, "off", &args("8"));
    assert!(!output.status.success());
    for part in ["may have 16 open files", "8 workers need 2 each", "--cores"] {
        assert!(said.contains(part), "{said}");
    }
    assert_eq!(server.connections(), 0);
    // The remedy helps.
    let (output, said) = run(16, "off", &args("1"));
    assert!(output.status.success(), "{said}");
    assert!(server.connections() > 0);
}

#[test]
fn a_warning_is_part_of_the_result() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let mut args = vec!["test", "--url", &url, "--cores", "1"];
    args.extend(ABANDON.split(' '));
    let expected = "the policy no-reuse keeps the connection of every request open";

    let (_, said) = run(100, "off", &args);
    assert!(said.contains(&format!("Warning: {expected}")), "{said}");
    // And before the test, in the log.
    let (_, said) = run(100, "warn", &args);
    let warning = said.find(expected).unwrap();
    assert!(warning < said.find("Warning:").unwrap(), "{said}");

    args.extend(["--output", "json"]);
    let (output, said) = run(100, "off", &args);
    let result: Value = serde_json::from_slice(&output.stdout).expect(&said);
    let [warning] = &result["warnings"].as_array().unwrap()[..] else {
        panic!("{said}");
    };
    assert!(warning.as_str().unwrap().contains(expected), "{said}");

    // Nothing to say: no field.
    let (output, said) = run(2_000, "off", &args);
    let result: Value = serde_json::from_slice(&output.stdout).expect(&said);
    assert_eq!(result.get("warnings"), None, "{said}");
}

#[test]
fn a_leader_passes_on_what_an_agent_says_about_its_machine() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let leader = |workers: &str, more: &[&str]| {
        let mut args = vec!["leader", "--workers", workers, "--url", &url];
        args.extend([
            "--rps",
            "10",
            "--duration",
            "1s",
            "--max-connections",
            "5000",
        ]);
        args.extend(more);
        run(2_000, "off", &args)
    };

    // Ten per second for up to 30 s each. The rate is not in the configuration
    // that the agent gets.
    let agent = Agent::start(100, "1");
    let expected = "the test may have 300 connections";
    let (output, said) = leader(&agent.addr, &["--output", "json"]);
    let result: Value = serde_json::from_slice(&output.stdout).expect(&said);
    let warning = &result["nodes"][0]["warnings"][0];
    assert!(warning.as_str().unwrap().contains(expected), "{said}");
    let (_, said) = leader(&agent.addr, &[]);
    assert!(said.contains(&format!("warning: {expected}")), "{said}");

    // Half of it each, which is still too much for one of them.
    let other = Agent::start(2_000, "1");
    let both = format!("{},{}", agent.addr, other.addr);
    let (output, said) = leader(&both, &["--output", "json"]);
    let result: Value = serde_json::from_slice(&output.stdout).expect(&said);
    let nodes = result["nodes"].as_array().unwrap();
    let warned = nodes.iter().filter_map(|node| node["warnings"][0].as_str());
    let [warning] = warned.collect::<Vec<_>>()[..] else {
        panic!("{said}");
    };
    assert!(warning.contains("may have 150 connections"), "{said}");
}

#[test]
fn a_leader_says_why_an_agent_refuses_a_test() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let agent = Agent::start(40, "1");
    let mut args = vec!["leader", "--workers", &agent.addr, "--url", &url];
    args.extend(["--rps", "20", "--duration", "1s"]);
    let (output, said) = run(2_000, "off", &args);
    assert!(output.status.success(), "{said}");
    let served = server.connections();
    args.extend(["--cores", "20"]);
    let (output, said) = run(2_000, "off", &args);
    assert!(!output.status.success());
    for part in ["1 of 1 agents", &agent.addr, "may have 40 open files"] {
        assert!(said.contains(part), "{said}");
    }
    assert_eq!(server.connections(), served);
}
