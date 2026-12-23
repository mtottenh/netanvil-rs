//! `--cpu-layout`, with the real binary.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use netanvil_test_servers::recording;
use netanvil_topology::{affinity, CpuId, Thread};

/// The exit code and the log. All commands here have to end by themselves.
fn cli(args: &str) -> (i32, String) {
    let mut process = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"))
        .args(args.split_whitespace())
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while process.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            process.kill().unwrap();
            panic!("{args}: still running");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = process.wait_with_output().unwrap();
    let log = String::from_utf8(output.stderr).unwrap();
    (output.status.code().unwrap(), log)
}

fn usable_cpus() -> Vec<CpuId> {
    affinity(Thread::Current).unwrap().iter().collect()
}

#[test]
fn a_test_uses_and_logs_the_layout() {
    let [timer, worker, ..] = usable_cpus()[..] else {
        return; // one CPU cannot have a layout
    };
    let server = recording::http();
    let test = format!("test --url http://{}/ --duration 300ms", server.addr);
    let layout = format!("timer={timer}:workers={worker}");

    let (code, log) = cli(&format!("{test} --cpu-layout {layout}"));
    assert_eq!(code, 0, "{log}");
    assert!(log.contains(&format!("CPU layout: {layout}\n")), "{log}");
    let requests = server.requests().len();
    assert!(requests > 0);

    // Not what the layout has CPUs for.
    let (code, log) = cli(&format!("{test} --cpu-layout {layout} --cores 2"));
    assert_eq!(code, 2, "{log}");
    assert!(log.contains("--cores 2 needs more CPUs"), "{log}");
    assert_eq!(server.requests().len(), requests);
}

#[test]
fn impossible_layouts_are_errors() {
    let usable = usable_cpus();
    let missing = usable.last().unwrap().0 + 1;
    let [test, agent, leader] = [
        "test --url http://127.0.0.1:9/",
        "agent --listen 127.0.0.1:0",
        "leader --workers 127.0.0.1:9 --url http://127.0.0.1:9/",
    ];
    let mut cases = Vec::new();
    for command in [test, agent] {
        for (layout, expected) in [
            (format!("timer=0:workers={missing}"), "is not among those"),
            ("timer=0:workers=0".into(), "CPU 0 has more than one thread"),
            ("timer=0".into(), "the CPUs of the workers are missing"),
            (
                "timer=0:workers=1 --cores 2".into(),
                "--cores 2 needs more CPUs",
            ),
        ] {
            cases.push((command, layout, expected));
        }
    }
    let layout = "timer=0:workers=1".to_string();
    cases.push((leader, layout, "start each agent with its own"));
    cases.push((leader, String::new(), "start each agent with its own"));
    if let [timer, worker, ..] = usable[..] {
        // Without a coordinator, there is no CPU to move everything else to.
        let layout = format!("timer={timer}:workers={worker} --isolate-cpus");
        cases.push((agent, layout, "--isolate-cpus has no effect"));
    }
    for (command, layout, expected) in cases {
        let (code, log) = cli(&format!("{command} --cpu-layout {layout}"));
        assert_eq!(code, 2, "{command} {layout}: {log}");
        assert!(log.contains(expected), "{command} {layout}: {log}");
    }
}
