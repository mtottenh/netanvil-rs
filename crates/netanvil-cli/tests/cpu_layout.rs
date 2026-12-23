//! `--cpu-layout`, with the real binary.

use std::process::{Command, Output};

use netanvil_test_servers::recording;
use netanvil_topology::{affinity, CpuId, Thread};

fn cli(args: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_netanvil-cli"))
        .args(args.split(' '))
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

fn usable_cpus() -> Vec<CpuId> {
    affinity(Thread::Current).unwrap().iter().collect()
}

/// The log, wherever it goes, and messages.
fn text(output: &Output) -> String {
    let all = [&output.stdout[..], &output.stderr[..]].concat();
    String::from_utf8(all).unwrap()
}

#[test]
fn a_test_uses_and_logs_the_layout() {
    let [timer, worker, ..] = usable_cpus()[..] else {
        return; // one CPU cannot have a layout
    };
    let server = recording::http();
    let test = format!("test --url http://{}/ --duration 300ms", server.addr);
    let layout = format!("timer={timer}:workers={worker}");

    let output = cli(&format!("{test} --cpu-layout {layout}"));
    assert!(output.status.success(), "{output:?}");
    let expected = format!("CPU layout: {layout}\n");
    assert!(text(&output).contains(&expected), "{}", text(&output));
    let requests = server.requests().len();
    assert!(requests > 0);

    // Not what the layout has CPUs for.
    let output = cli(&format!("{test} --cpu-layout {layout} --cores 2"));
    assert!(!output.status.success());
    assert!(text(&output).contains("for 1 workers, not for 2"));
    assert_eq!(server.requests().len(), requests);
}

#[test]
fn impossible_layouts_are_errors() {
    let missing = usable_cpus().last().unwrap().0 + 1;
    for command in [
        "test --url http://127.0.0.1:9/",
        "agent --listen 127.0.0.1:0",
    ] {
        for (layout, expected) in [
            (format!("timer=0:workers={missing}"), "is not among those"),
            ("timer=0:workers=0".into(), "CPU 0 has more than one thread"),
            ("timer=0".into(), "the CPUs of the workers are missing"),
        ] {
            let output = cli(&format!("{command} --cpu-layout {layout}"));
            assert!(!output.status.success(), "{command} {layout}");
            assert!(text(&output).contains(expected), "{}", text(&output));
        }
    }
}
