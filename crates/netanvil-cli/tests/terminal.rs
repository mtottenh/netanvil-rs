//! Runs the real binary in a terminal, the way a person does.

use std::fs::File;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use netanvil_certs::testing::machine;
use netanvil_dashboard::testing::Terminal;
use netanvil_test_servers::recording;
use serde_json::Value;

/// Every test has a spinning timer thread, so tests that ran at the same time
/// would starve each other.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// `args` are separated by spaces. The certificates are those of the running test.
fn cli(args: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"));
    command
        .args(args.split_whitespace())
        .env("NETANVIL_CERTS", machine().dir().path())
        .env("TERM", "xterm-256color")
        .env("LANG", "C.UTF-8")
        .env_remove("LC_ALL")
        .env_remove("NO_COLOR")
        .env_remove("RUST_LOG");
    command
}

/// Where the output goes that is not for the terminal.
struct Output {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Output {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("output");
        Self { _dir: dir, path }
    }

    fn file(&self) -> File {
        let file = File::options().create(true).append(true).open(&self.path);
        file.unwrap()
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.path).unwrap()
    }

    /// The one document that has to be there.
    fn json(&self) -> Value {
        let text = self.text();
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text:?}"))
    }
}

/// Nothing here takes that long, unless it never happens.
const LIMIT: Duration = Duration::from_secs(60);

#[track_caller]
fn wait_until(what: &str, is_it: impl Fn() -> bool) {
    let begin = Instant::now();
    while !is_it() {
        assert!(begin.elapsed() < LIMIT, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

const CTRL_S: &str = "\x13";
const CTRL_Q: &str = "\x11";

#[test]
fn a_test_goes_on_while_the_terminal_takes_nothing() {
    let _alone = alone();
    let (server, result) = (recording::http(), Output::new());
    let args = format!(
        "test --url http://{}/ --rps 50 --duration 4s --control-interval 1s --cores 1 --output json",
        server.addr
    );
    let mut terminal = Terminal::run(&mut cli(&args), (100, 24), Some(result.file()), None);
    terminal.wait_for_text("requests");
    terminal.send(CTRL_S);
    // The whole result is there while nobody can see anything.
    wait_until("a result", || result.text().ends_with("}\n"));
    assert_eq!(result.json()["verdict"]["passed"], true);
    let before = terminal.screen.text();
    terminal.send(CTRL_Q);
    assert!(terminal.end().success());
    let after = terminal.screen.text();
    assert_ne!(before, after, "what was said meanwhile");
    assert!(!after.contains("missing"), "{after}");
}
