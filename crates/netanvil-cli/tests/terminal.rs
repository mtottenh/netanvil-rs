//! Runs the real binary in a terminal, the way a person does.

mod clients;
mod common;
mod logins;
mod running;

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use clients::https;
use common::OutputInTime;
use logins::Logins;
use netanvil_certs::testing::machine;
use netanvil_certs::LoginDir;
use netanvil_dashboard::testing::{Screen, Terminal};
use netanvil_serve::Kind;
use netanvil_test_servers::json;
use netanvil_test_servers::recording::{self, Recording};
use netanvil_topology::{affinity, Thread};
use running::Running;
use serde_json::{json, Value};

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
        json::read(&text).unwrap_or_else(|e| panic!("{e}: {text:?}"))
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

const CTRL_C: &str = "\x03";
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

/// A test of this server with the view, and with new figures every second.
fn view(server: &Recording, more: &str) -> Command {
    let addr = server.addr;
    let args = "--dashboard --cores 1 --control-interval 1s";
    cli(&format!("test --url http://{addr}/cart {args} {more}"))
}

const SIZE: (usize, usize) = (100, 30);

/// With "l", it is the log of whoever is in trouble, and on a busy machine somebody is late.
const WHOLE_LOG: &str = "6";

/// For the list of agents or threads, in which whoever is in trouble comes first otherwise.
const BY_NAME: &str = "o";

/// What the log says about the first signal, and about the second one.
const STOPPING: &str = "stopping the test, waiting for its last requests";
const NOT_WAITING: &str = "not waiting for the last requests any longer";

#[track_caller]
fn assert_in_order(text: &str, expected: &[&str]) {
    let mut rest = text;
    for part in expected {
        let at = rest.find(part);
        let at = at.unwrap_or_else(|| panic!("no {part:?}, or not here:\n{text}"));
        rest = &rest[at + part.len()..];
    }
}

/// Another press of Ctrl-C, after one that was seen. Earlier than this, it could be the
/// same one, by somebody who holds the key down.
fn interrupt_again(terminal: &mut Terminal) {
    std::thread::sleep(Duration::from_millis(800));
    terminal.send(CTRL_C);
}

/// Say yes to this question, which wants to be read first.
fn answer(terminal: &mut Terminal, key: &str, question: &str) {
    terminal.send(key);
    terminal.wait_for_text(question);
    std::thread::sleep(Duration::from_millis(400));
    terminal.send("y");
}

#[test]
fn the_view_comes_first_and_then_the_usual_output() {
    let _alone = alone();
    let server = recording::http();
    let mut command = view(&server, "--rps 100 --duration 4s --warmup 1s");
    let mut terminal = Terminal::run(&mut command, SIZE, None, None);
    terminal.wait_for_text("of 100 requests/s");
    let seen = terminal.screen.text();
    for text in ["RUNNING", "http://127.0.0.1:", "worker 0", "timer"] {
        assert!(seen.contains(text), "no {text:?}:\n{seen}");
    }
    assert!(terminal.end().success());
    assert!(terminal.is_restored());
    let expected = [
        "Running load test",
        "test started",
        "test completed",
        "Total requests",
    ];
    assert_in_order(&terminal.screen.normal(), &expected);
}

/// A test is refused if it could have no connections, and the view needs some files, too.
#[test]
fn whoever_checks_the_limit_on_open_files_knows_of_those_of_the_view() {
    let _alone = alone();
    let server = recording::http();
    let has_already = |more: &str| -> usize {
        let addr = server.addr;
        let load = "--rps 20 --duration 1s --cores 8 --output json";
        let test = cli(&format!("test --url http://{addr}/ {load} {more}"));
        let mut script = in_script(r#"ulimit -n 25; exec "$0" "$@""#, &test);
        let result = Output::new();
        let mut terminal = Terminal::run(&mut script, SIZE, Some(result.file()), None);
        assert_eq!(terminal.end().code(), Some(2));
        let error = result.json()["error"].as_str().unwrap().to_string();
        let number = error.split("may have 25 and has or needs ").nth(1);
        let number = number.unwrap_or_else(|| panic!("{error}"));
        number.split(' ').next().unwrap().parse().unwrap()
    };
    // The terminal and a pipe.
    assert_eq!(has_already("--dashboard"), has_already("") + 3);
}

#[test]
fn keys_change_the_test() {
    let _alone = alone();
    let (server, result) = (recording::http(), Output::new());
    let mut command = view(&server, "--rps 200 --duration 10m --output json");
    let mut terminal = Terminal::run(&mut command, SIZE, Some(result.file()), None);
    terminal.wait_for_text("of 200 requests/s");
    answer(&mut terminal, "p", "Pause the test?");
    terminal.wait_for_text("PAUSED");
    let last = || server.times().last().map(Instant::elapsed);
    wait_until("a pause", || last() > Some(Duration::from_millis(500)));
    terminal.send("h");
    terminal.wait_for_text("Hold");
    terminal.send("20\r");
    terminal.wait_for_text("HELD at 20/s");
    wait_until("requests", || last() < Some(Duration::from_millis(500)));
    answer(&mut terminal, "r", "Release the rate?");
    // That rate can still be on the screen from before.
    terminal.wait_for_text("RUNNING");
    terminal.wait_for_text("of 200 requests/s");
    answer(&mut terminal, "s", "Stop the test?");
    assert_eq!(terminal.end().code(), Some(1));
    assert!(terminal.is_restored());
    let missing = "the test was stopped before its end";
    assert_eq!(result.json()["error"], missing);
}

/// Four connections, and each request needs one for half a second.
#[test]
fn requests_that_wait_for_a_connection_are_not_the_fault_of_the_target() {
    let _alone = alone();
    let server = recording::http_after(Duration::from_millis(500));
    let mut command = view(&server, "--rps 100 --max-connections 4 --duration 10m");
    let mut terminal = Terminal::run(&mut command, SIZE, None, None);
    terminal.wait_for_text(" requests wait for a connection");
    let seen = terminal.screen.text();
    // Nor that of the client, which has as many as it was told to have.
    let load = seen.lines().find(|line| line.starts_with(" Load"));
    assert!(load.unwrap().contains(" WAITS "), "{seen}");
    assert!(!seen.contains(" SLOW "), "{seen}");
    terminal.send("3");
    terminal.wait_for_text("in flight wait for a connection");
    terminal.wait_for_text("█ target ▒ waited ░ late");
    // The page of the worker says so, too.
    terminal.send("2");
    terminal.wait_for_text("worker 0");
    terminal.send(BY_NAME);
    terminal.send("\x1b[B\r");
    terminal.wait_for_text("of these, wait for a connection");
    terminal.signal(libc::SIGTERM);
    terminal.end();
}

/// While nothing is answered, no request can tell how long it has waited.
#[test]
fn a_target_that_hangs_shows_how_many_requests_wait() {
    let _alone = alone();
    let server = recording::http_after(Duration::from_secs(3600));
    let options = "--rps 50 --max-connections 4 --duration 10m --timeout 5m";
    let (_agents, places) = agents(&["lg-one"]);
    for mut command in [
        view(&server, options),
        view_of_leader(&server, &places, options),
    ] {
        let mut terminal = Terminal::run(&mut command, SIZE, None, None);
        terminal.wait_for_text(" requests wait for a connection");
        terminal.signal(libc::SIGKILL);
        terminal.end();
    }
}

/// The view asks for the plan with each new figure, so it only gets the steps of now.
#[test]
fn a_long_plan_shows_the_step_of_now() {
    let _alone = alone();
    let server = recording::http();
    let steps = (0..5_000).map(|n| format!("{}ms:{}", 100 * n, 20 + n % 2));
    let steps = steps.collect::<Vec<_>>().join(",");
    let more = format!("--duration 10m --rate-mode step --steps {steps}");
    let mut terminal = Terminal::run(&mut view(&server, &more), SIZE, None, None);
    terminal.wait_for_text(" of 20");
    terminal.send("5");
    terminal.wait_for_text("5,000 steps");
    let now = |screen: &Screen| {
        let text = screen.text();
        let mut lines = text.lines();
        let line = lines.find(|line| line.starts_with(" ► ") && line.contains('▆'))?;
        line.split_whitespace().nth(1).map(String::from)
    };
    // However long it took to get here, it goes on from there.
    terminal.wait_for("the step of now", |screen| now(screen).is_some());
    let first = now(&terminal.screen);
    terminal.wait_for("a later one", |screen| {
        now(screen).is_some() && now(screen) != first
    });
    terminal.send(CTRL_C);
    assert_eq!(terminal.end().signal(), Some(libc::SIGINT));
}

#[test]
fn leaving_the_view_does_not_end_the_test() {
    let _alone = alone();
    let (server, result) = (recording::http(), Output::new());
    let mut command = view(&server, "--rps 100 --duration 10m --output json");
    let mut terminal = Terminal::run(&mut command, SIZE, Some(result.file()), None);
    terminal.wait_for_text("of 100 requests/s");
    terminal.send("q");
    terminal.wait_for("the usual line", |screen| {
        !screen.is_other() && screen.text().contains(" remaining]")
    });
    assert!(terminal.is_restored());
    let before = server.times().len();
    wait_until("more requests", || server.times().len() > before + 10);
    // Now, the terminal makes a signal of it.
    terminal.send(CTRL_C);
    assert_eq!(terminal.end().signal(), Some(libc::SIGINT));
    let requests = result.json()["total_requests"].as_u64().unwrap();
    assert!(requests > before as u64, "{requests}, {before}");
    let normal = terminal.screen.normal();
    let expected = ["test started", "goes on without the view", STOPPING];
    assert_in_order(&normal, &expected);
}

#[test]
fn ctrl_c_waits_for_the_last_requests_and_again_it_does_not() {
    let _alone = alone();
    // It never answers.
    let server = recording::http_after(Duration::from_secs(3600));
    let result = Output::new();
    let mut command = view(
        &server,
        "--rps 20 --duration 10m --output json --timeout 1h --drain-timeout 1h",
    );
    let mut terminal = Terminal::run(&mut command, SIZE, Some(result.file()), None);
    terminal.wait_for_text("of 20 requests/s");
    terminal.send(CTRL_C);
    terminal.wait_for_text("STOPPING");
    assert!(terminal.screen.is_other());
    interrupt_again(&mut terminal);
    // As without the view, so that a shell leaves a loop of tests.
    assert_eq!(terminal.end().signal(), Some(libc::SIGINT));
    assert!(terminal.is_restored());
    let result = result.json();
    assert!(result["abandoned_requests"].as_u64() > Some(10), "{result}");
    assert_was_stopped_by_a_signal(&result);
    let expected = [STOPPING, NOT_WAITING, "unfinished"];
    assert_in_order(&terminal.screen.normal(), &expected);
}

#[track_caller]
fn assert_was_stopped_by_a_signal(result: &Value) {
    let error = result["error"].as_str().unwrap_or_default();
    let expected = "the test was stopped by a signal";
    assert!(error.starts_with(expected), "{result}");
}

/// A script that runs this test with `"$0" "$@"`.
fn in_script(script: &str, test: &Command) -> Command {
    let mut shell = Command::new("sh");
    shell.args(["-c", script]).arg(test.get_program());
    shell.args(test.get_args());
    for (name, value) in test.get_envs() {
        match value {
            Some(value) => shell.env(name, value),
            None => shell.env_remove(name),
        };
    }
    shell
}

/// A script ends as well. Whoever else is in front of the terminal only learns of Ctrl-C
/// when the result is there, so one that reads it from a pipe has all of it, even if it
/// waits for the end.
#[test]
fn ctrl_c_in_the_view_ends_a_script_that_runs_one_test_after_the_other() {
    let _alone = alone();
    for script in [
        r#""$0" "$@"; echo "the next one" >&2; "$0" "$@""#,
        r#""$0" "$@" | (all=$(cat); echo "$all"); echo "the next one" >&2"#,
        r#""$0" "$@" 2>&1 | (all=$(cat); printf "%s\n" "$all" | sed -n "/^{/,/^}/p")
            echo "the next one" >&2"#,
    ] {
        let (server, result) = (recording::http(), Output::new());
        let test = view(&server, "--rps 20 --duration 10m --output json");
        let mut script = in_script(script, &test);
        let mut terminal = Terminal::run(&mut script, SIZE, Some(result.file()), None);
        terminal.wait_for_text("of 20 requests/s");
        terminal.send(CTRL_C);
        assert_eq!(terminal.end().signal(), Some(libc::SIGINT));
        assert!(terminal.is_restored());
        assert_was_stopped_by_a_signal(&result.json());
        let normal = terminal.screen.normal();
        assert!(!normal.contains("the next one"), "{normal}");
    }
}

/// The same if something else ends the program while others still read its result, such as
/// `timeout`.
#[test]
fn sigterm_right_after_ctrl_c_in_the_view_ends_a_script_too() {
    let _alone = alone();
    let (server, process) = (recording::http(), Output::new());
    let test = view(&server, "--rps 20 --duration 10m --output json");
    // By then, the program has long decided how signals end it.
    let script = r#"sh -c 'echo $$ > PROCESS; exec "$0" "$@"' "$0" "$@" |
            (cat > /dev/null; sleep 0.3; kill $(cat PROCESS))
        echo "the next one" >&2"#;
    let script = script.replace("PROCESS", process.path.to_str().unwrap());
    let mut script = in_script(&script, &test);
    let mut terminal = Terminal::run(&mut script, SIZE, None, None);
    terminal.wait_for_text("of 20 requests/s");
    terminal.send(CTRL_C);
    assert_eq!(terminal.end().signal(), Some(libc::SIGINT));
    assert!(terminal.is_restored());
    let normal = terminal.screen.normal();
    assert!(!normal.contains("the next one"), "{normal}");
}

/// Whoever starts it like that, for example in the background of a script, wants that.
#[test]
fn a_test_that_ignores_ctrl_c_says_how_to_stop_it() {
    let _alone = alone();
    let (server, result) = (recording::http(), Output::new());
    let test = view(&server, "--rps 20 --duration 10m --output json");
    let mut script = in_script(r#"trap "" INT; exec "$0" "$@""#, &test);
    let mut terminal = Terminal::run(&mut script, SIZE, Some(result.file()), None);
    terminal.wait_for_text("of 20 requests/s");
    terminal.send(CTRL_C);
    terminal.send("?");
    terminal.wait_for_text("this was started to ignore it");
    assert!(terminal.screen.text().contains("RUNNING"));
    terminal.send("\x1b");
    terminal.send("q");
    let kill = format!(
        "it ignores Ctrl-C, but 'kill {}' stops it",
        terminal.process()
    );
    terminal.wait_for("the normal screen", |screen| {
        !screen.is_other() && screen.normal().contains(&kill)
    });
    terminal.send(CTRL_C);
    terminal.signal(libc::SIGTERM);
    assert_eq!(terminal.end().signal(), Some(libc::SIGTERM));
    assert_was_stopped_by_a_signal(&result.json());
}

/// In an emergency, nobody looks at what the screen says after the first press.
#[test]
fn quick_presses_of_ctrl_c_end_a_test_that_would_wait_for_an_hour() {
    let _alone = alone();
    let server = recording::http_after(Duration::from_secs(3600));
    let mut command = view(
        &server,
        "--rps 20 --duration 10m --timeout 1h --drain-timeout 1h",
    );
    let mut terminal = Terminal::run(&mut command, SIZE, None, None);
    terminal.wait_for_text("of 20 requests/s");
    let begin = Instant::now();
    while !terminal.has_ended() {
        assert!(begin.elapsed() < LIMIT, "it goes on");
        terminal.send(CTRL_C);
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(terminal.end().signal(), Some(libc::SIGINT));
    assert!(terminal.is_restored());
    assert_in_order(&terminal.screen.normal(), &[STOPPING, NOT_WAITING]);
}

/// Whoever leaves the view then must not think that the load goes on.
#[test]
fn leaving_a_test_that_was_stopped_says_that_it_ends() {
    let _alone = alone();
    let server = recording::http_after(Duration::from_secs(3600));
    let mut command = view(
        &server,
        "--rps 20 --duration 10m --timeout 1h --drain-timeout 1h",
    );
    let mut terminal = Terminal::run(&mut command, SIZE, None, None);
    terminal.wait_for_text("of 20 requests/s");
    answer(&mut terminal, "s", "Stop the test?");
    terminal.wait_for_text("STOPPING");
    terminal.send("q");
    terminal.wait_for("the normal screen", |screen| {
        !screen.is_other() && screen.normal().contains("the view is closed")
    });
    // In the terminal, this is a signal now, and the first one.
    terminal.send(CTRL_C);
    let is_over = "the test is over, waiting for its last requests";
    terminal.wait_for("an answer", |screen| screen.normal().contains(is_over));
    std::thread::sleep(Duration::from_millis(300));
    terminal.send(CTRL_C);
    assert_eq!(terminal.end().signal(), Some(libc::SIGINT));
    let normal = terminal.screen.normal();
    assert_in_order(&normal, &[NOT_WAITING]);
    assert!(!normal.contains("goes on without the view"), "{normal}");
}

#[test]
fn ctrl_c_at_the_very_beginning_counts() {
    let _alone = alone();
    let (server, result) = (recording::http(), Output::new());
    let mut command = view(&server, "--rps 10 --duration 10m --output json");
    let mut terminal = Terminal::run(&mut command, SIZE, Some(result.file()), None);
    terminal.wait_for("view", |screen| screen.is_other());
    terminal.send(CTRL_C);
    assert_eq!(terminal.end().signal(), Some(libc::SIGINT));
    assert!(terminal.is_restored());
    assert_was_stopped_by_a_signal(&result.json());
    assert_in_order(&terminal.screen.normal(), &[STOPPING]);
}

/// Whoever sends it may kill the program soon, and nobody could restore the terminal then.
#[test]
fn sigterm_closes_the_view_at_once_and_the_test_has_a_result() {
    let _alone = alone();
    let server = recording::http_after(Duration::from_secs(3600));
    let result = Output::new();
    let more = "--rps 10 --duration 10m --output json --timeout 1h --drain-timeout 1h";
    let mut command = view(&server, more);
    let mut terminal = Terminal::run(&mut command, SIZE, Some(result.file()), None);
    terminal.wait_for_text("of 10 requests/s");
    terminal.signal(libc::SIGTERM);
    terminal.wait_for("the normal screen", |screen| {
        let text = screen.normal();
        !screen.is_other() && text.contains("the view is closed, and the test comes to its end")
    });
    assert!(terminal.is_restored());
    std::thread::sleep(Duration::from_millis(300));
    terminal.signal(libc::SIGTERM);
    // As without the view.
    assert_eq!(terminal.end().signal(), Some(libc::SIGTERM));
    let expected = ["test started", STOPPING, NOT_WAITING, "unfinished"];
    assert_in_order(&terminal.screen.normal(), &expected);
    let result = result.json();
    assert_was_stopped_by_a_signal(&result);
    assert!(result["abandoned_requests"].as_u64() > Some(0), "{result}");
}

/// The first two signals ask the threads that run the test, and one of those may hang in a
/// plugin. The third one does not.
#[test]
fn the_third_interrupt_leaves_a_test_that_hangs_and_restores_the_terminal() {
    let _alone = alone();
    let (server, result) = (recording::http(), Output::new());
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("hangs.lua");
    let script = r#"
        local n = 0
        function init(targets)
            url = targets[1]
        end
        function generate(ctx)
            n = n + 1
            if n > 40 then
                print("it hangs")
                while true do end
            end
            return { method = "GET", url = url }
        end
    "#;
    std::fs::write(&plugin, script).unwrap();
    let more = format!(
        "--rps 20 --duration 10m --output json --plugin {} --plugin-call-timeout 10s",
        plugin.display()
    );
    let mut terminal = Terminal::run(&mut view(&server, &more), SIZE, Some(result.file()), None);
    terminal.wait_for_text("of 20 requests/s");
    terminal.send(WHOLE_LOG);
    terminal.wait_for_text("it hangs");
    terminal.send(CTRL_C);
    terminal.wait_for_text("Stopping, waiting");
    interrupt_again(&mut terminal);
    terminal.wait_for_text("Stopping at once");
    interrupt_again(&mut terminal);
    assert_eq!(terminal.end().signal(), Some(libc::SIGINT));
    assert!(terminal.is_restored());
    let last_words = "interrupted; the test ended at once, without a result";
    assert_eq!(result.json()["error"], last_words);
    assert_in_order(&terminal.screen.normal(), &["test started", last_words]);
}

#[test]
fn the_test_does_not_wait_for_a_terminal_that_nobody_reads() {
    let _alone = alone();
    let normal = stall(None);
    assert!(normal.contains("test completed"), "{normal}");
    let log = Output::new();
    assert_eq!(stall(Some(log.file())), "", "nothing was meant for it");
    assert!(log.text().contains("test completed"));
}

/// Read nothing from the terminal from the middle of the test until its result is
/// there. Returns what is on the normal screen afterwards.
fn stall(log: Option<File>) -> String {
    let (server, result) = (recording::http(), Output::new());
    let mut command = view(&server, "--rps 100 --duration 4s --output json");
    let mut terminal = Terminal::run(&mut command, SIZE, Some(result.file()), log);
    terminal.wait_for_text("of 100 requests/s");
    terminal.is_stalled = true;
    // Many pictures, far more than there is room for.
    let (mut keys, is_over) = ("123456?".chars().cycle(), || result.text().ends_with("}\n"));
    let begin = Instant::now();
    while !is_over() {
        assert!(begin.elapsed() < LIMIT, "never: a result");
        terminal.send(&keys.next().unwrap().to_string());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(result.json()["verdict"]["passed"], true);
    let times = server.times();
    let gaps = times.windows(2).map(|pair| pair[1] - pair[0]);
    // It would have stood still until now.
    assert!(gaps.max() < Some(Duration::from_secs(1)));
    terminal.is_stalled = false;
    assert!(terminal.end().success());
    assert!(terminal.is_restored());
    terminal.screen.normal()
}

/// Systemd gives one to a service, and node to each program that it starts. The usual output
/// must not hold up a test there either.
#[test]
fn the_test_does_not_wait_for_a_socket_that_nobody_reads() {
    let _alone = alone();
    let (server, result) = (recording::http(), Output::new());
    let (mut log, theirs) = UnixStream::pair().unwrap();
    theirs.set_nonblocking(true).unwrap();
    while (&theirs).write(b"nothing fits in after this").is_ok() {}
    theirs.set_nonblocking(false).unwrap();
    let load = "--rps 100 --duration 2s --cores 1 --output json";
    let mut test = cli(&format!("test --url http://{}/ {load}", server.addr));
    test.stdin(Stdio::null()).stdout(result.file());
    let mut running = test.stderr(OwnedFd::from(theirs)).spawn().unwrap();
    // Only the program has the other end now.
    drop(test);
    let begin = Instant::now();
    while !result.text().ends_with("}\n") {
        assert!(begin.elapsed() < LIMIT, "never: a result");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(result.json()["verdict"]["passed"], true);
    // What it had to say is still to come.
    let mut said = String::new();
    log.read_to_string(&mut said).unwrap();
    assert!(running.wait().unwrap().success());
    assert!(said.contains("test completed"), "{said}");
}

#[test]
fn the_log_can_go_to_a_file_meanwhile() {
    let _alone = alone();
    let (server, result, log) = (recording::http(), Output::new(), Output::new());
    let mut command = view(&server, "--rps 100 --duration 3s --output json");
    let files = (Some(result.file()), Some(log.file()));
    let mut terminal = Terminal::run(&mut command, SIZE, files.0, files.1);
    terminal.wait_for_text("of 100 requests/s");
    assert!(log.text().contains("test started"), "{}", log.text());
    // It is in the view all the same.
    terminal.send(WHOLE_LOG);
    terminal.wait_for_text("test started");
    assert!(terminal.end().success());
    assert!(result.json()["total_requests"].as_u64() > Some(200));
    assert_eq!(terminal.screen.normal(), "", "nothing was meant for it");
}

#[test]
fn what_a_plugin_prints_cannot_disturb_the_view() {
    let _alone = alone();
    let (server, dir) = (recording::http(), tempfile::tempdir().unwrap());
    let plugin = dir.path().join("evil.lua");
    let script = r#"
        function init(targets)
            url = targets[1]
        end
        function generate(ctx)
            print("\27[2J\27]0;owned\7 \r\n gotcha " .. ctx.request_id)
            return { method = "GET", url = url }
        end
    "#;
    std::fs::write(&plugin, script).unwrap();
    let more = format!("--rps 5 --duration 10m --plugin {}", plugin.display());
    let mut terminal = Terminal::run(&mut view(&server, &more), SIZE, None, None);
    terminal.wait_for_text("of 5 requests/s");
    terminal.send(WHOLE_LOG);
    terminal.wait_for_text("gotcha");
    answer(&mut terminal, "s", "Stop the test?");
    assert_eq!(terminal.end().code(), Some(1));
    assert!(terminal.is_restored());
    assert_eq!(terminal.screen.unknown, [""; 0]);
}

#[test]
fn without_a_terminal_for_it_there_is_the_usual_output() {
    let _alone = alone();
    let server = recording::http();
    let mut command = view(&server, "--rps 100 --duration 2s");
    let mut terminal = Terminal::run(command.env("TERM", "dumb"), SIZE, None, None);
    terminal.wait_for_text(" remaining]");
    assert!(terminal.end().success());
    let normal = terminal.screen.normal();
    assert_in_order(&normal, &["no dashboard", "TERM=dumb", "Total requests"]);
}

#[test]
fn without_any_terminal_there_is_the_usual_output_too() {
    let _alone = alone();
    let server = recording::http();
    let mut command = view(&server, "--rps 100 --duration 2s");
    // SAFETY: this may be called after a fork.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let output = command.output_in_time().unwrap();
    assert!(output.status.success());
    let log = String::from_utf8(output.stderr).unwrap();
    assert_in_order(&log, &["no dashboard", "no terminal", "test completed"]);
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(report.contains("Total requests"), "{report}");
}

#[test]
fn the_view_and_the_control_api_change_the_same_test() {
    let _alone = alone();
    let (server, log) = (recording::http(), Output::new());
    let more = "--rps 100 --duration 10m --api-port 0";
    let mut command = view(&server, more);
    let mut terminal = Terminal::run(&mut command, SIZE, None, Some(log.file()));
    terminal.wait_for_text("of 100 requests/s");
    let text = log.text();
    let addr = text.split("addr=").nth(1).unwrap().split_whitespace();
    let port = addr.clone().next().unwrap().rsplit(':').next().unwrap();
    let client = https(&machine().dir().files(Kind::Operator));
    let hold = format!("https://127.0.0.1:{port}/hold");
    let answer_of = |request: reqwest::blocking::RequestBuilder| {
        let answer = request.send().unwrap();
        let status = answer.status();
        let text = answer.text().unwrap();
        assert!(status.is_success(), "{status}: {text}");
        text
    };
    // What the API does can be seen, and undone here.
    answer_of(client.put(&hold).json(&json!({ "rps": 30 })));
    terminal.wait_for_text("HELD at 30/s");
    answer(&mut terminal, "r", "Release the rate?");
    terminal.wait_for_text("of 100 requests/s");
    // And the other way around.
    answer(&mut terminal, "p", "Pause the test?");
    terminal.wait_for_text("PAUSED");
    let metrics = format!("https://127.0.0.1:{port}/metrics");
    wait_until("no target", || {
        let metrics: Value = serde_json::from_str(&answer_of(client.get(&metrics))).unwrap();
        metrics["target_rps"] == 0.0
    });
    answer_of(client.delete(&hold));
    terminal.wait_for_text("of 100 requests/s");
    answer(&mut terminal, "S", "Stop at once?");
    assert_eq!(terminal.end().code(), Some(1));
    // The result does not look like that of an undisturbed test.
    let note = "Note: somebody held the rate at 0 to 30 requests/s, for ";
    assert_in_order(&terminal.screen.normal(), &[note]);
}

/// The CPUs of the threads with this name in a process, and their nice value.
fn threads(process: i32, name: &str) -> Vec<(Vec<usize>, i64)> {
    let tasks = std::fs::read_dir(format!("/proc/{process}/task")).unwrap();
    let mut found = Vec::new();
    for task in tasks {
        let task = task.unwrap().path();
        let read = |file| std::fs::read_to_string(task.join(file)).unwrap();
        if read("comm").trim() == name {
            let id = task.file_name().unwrap().to_str().unwrap().parse();
            let cpus = affinity(Thread::Id(id.unwrap())).unwrap();
            let stat = read("stat");
            let after_name = stat.rsplit(')').next().unwrap();
            let nice = after_name.split_whitespace().nth(16).unwrap();
            found.push((
                cpus.iter().map(|cpu| cpu.0).collect(),
                nice.parse().unwrap(),
            ));
        }
    }
    found
}

#[test]
fn the_view_stays_away_from_the_threads_that_measure() {
    let _alone = alone();
    let server = recording::http();
    let mut command = view(&server, "--rps 100 --duration 10m");
    let mut terminal = Terminal::run(&mut command, SIZE, None, None);
    terminal.wait_for_text("of 100 requests/s");
    let process = terminal.process();
    let [(cpus, nice)] = &threads(process, "netanvil-view")[..] else {
        panic!("not one thread");
    };
    assert_eq!(*nice, 19);
    // With fewer CPUs, some have to share one.
    if std::thread::available_parallelism().unwrap().get() >= 3 {
        for other in ["netanvil-timer", "netanvil-io-0"] {
            let [(others, _)] = &threads(process, other)[..] else {
                panic!("no {other}");
            };
            assert_eq!(others.len(), 1, "{other} has a CPU of its own");
            assert!(
                !cpus.contains(&others[0]),
                "{other}: {others:?} and {cpus:?}"
            );
        }
    }
    terminal.signal(libc::SIGTERM);
    terminal.end();
}

/// Agents with these names, and where each of them is.
fn agents(names: &[&str]) -> (Vec<Running>, String) {
    let agents = names.iter().map(|name| {
        let args = format!("agent --listen 127.0.0.1:0 --cores 1 --node-id {name}");
        Running::start(&mut cli(&args))
    });
    let agents: Vec<_> = agents.collect();
    let places: Vec<_> = agents.iter().map(|agent| agent.addr("agent")).collect();
    (agents, places.join(","))
}

/// A test of this server by way of these agents, with the view of their leader.
fn view_of_leader(server: &Recording, agents: &str, more: &str) -> Command {
    let addr = server.addr;
    let args = "--dashboard --cores 1 --control-interval 1s";
    cli(&format!(
        "leader --workers {agents} --url http://{addr}/cart {args} {more}"
    ))
}

#[test]
fn a_leader_shows_its_agents_and_what_their_threads_do() {
    let _alone = alone();
    let (server, result) = (recording::http(), Output::new());
    let (_agents, places) = agents(&["lg-one", "lg-two"]);
    let more = "--rps 100 --duration 10m --output json";
    let mut command = view_of_leader(&server, &places, more);
    let mut terminal = Terminal::run(&mut command, SIZE, Some(result.file()), None);
    terminal.wait_for_text("of 100 requests/s");
    // The test is called like its target, because nobody knows its ID.
    terminal.wait_for_text(&format!("http://{}/...  GET", server.addr));
    terminal.send("2");
    terminal.wait_for("both agents", |screen| {
        let text = screen.text();
        text.contains("lg-one") && text.contains("lg-two")
    });
    terminal.send(BY_NAME);
    terminal.send("\x1b[B\r");
    terminal.wait_for_text("› lg-two");
    terminal.send("2");
    terminal.wait_for_text("worker 0");
    terminal.send("\x1b[B\r");
    terminal.wait_for_text("Who else is on CPU");
    // That is what the agent has said, not the leader.
    terminal.send("\x1b\x1b");
    std::thread::sleep(Duration::from_millis(100));
    terminal.send("l");
    terminal.wait_for_text("test started initial_rps=");
    answer(&mut terminal, "s", "Stop the test?");
    assert_eq!(terminal.end().code(), Some(1));
    assert!(terminal.is_restored());
    assert_in_order(
        &terminal.screen.normal(),
        &["starting distributed test", "stopped before its end"],
    );
    let result = result.json();
    assert_eq!(result["error"], "the test was stopped before its end");
    assert!(result["total_requests"].as_u64().unwrap() > 0, "{result}");
}

#[test]
fn a_leader_obeys_keys() {
    let _alone = alone();
    let server = recording::http();
    let (_agents, places) = agents(&["lg-one"]);
    let mut command = view_of_leader(&server, &places, "--rps 100 --duration 10m");
    let mut terminal = Terminal::run(&mut command, SIZE, None, None);
    terminal.wait_for_text("of 100 requests/s");
    answer(&mut terminal, "p", "Pause the test?");
    terminal.wait_for_text("PAUSED");
    terminal.wait_for_text("paused by hand: nothing is sent");
    let sent = server.requests().len();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(server.requests().len(), sent, "it is paused");
    answer(&mut terminal, "p", "Go on?");
    terminal.wait_for_text("of 100 requests/s");
    terminal.send("h40\r");
    terminal.wait_for_text("HELD at 40/s");
    answer(&mut terminal, "r", "Release the rate?");
    terminal.wait_for_text("RUNNING");
    // After that, it is an ordinary test again.
    terminal.send("q");
    terminal.wait_for("the usual output", |screen| {
        !screen.is_other() && screen.text().contains("100 RPS target")
    });
    terminal.send("\x03");
    assert_eq!(terminal.end().signal(), Some(libc::SIGINT));
    assert_in_order(
        &terminal.screen.normal(),
        &[
            "goes on without the view",
            STOPPING,
            "Note: somebody held the rate at 0 to 40 requests/s, for ",
        ],
    );
}

/// An agent that does not even answer is waited for, but not against the will of
/// whoever asks three times.
#[test]
fn a_leader_ends_after_the_third_interrupt() {
    let _alone = alone();
    let server = recording::http_after(Duration::from_secs(50));
    let (agents, places) = agents(&["lg-one"]);
    let more = "--rps 20 --duration 10m --timeout 60s --drain-timeout 1h";
    let mut command = view_of_leader(&server, &places, more);
    let mut terminal = Terminal::run(&mut command, SIZE, None, None);
    wait_until("a request", || !server.requests().is_empty());
    terminal.send(CTRL_C);
    terminal.wait_for_text("STOPPING");
    let agent = agents[0].process.id() as i32;
    // SAFETY: this only sends a signal to a process that is still there.
    unsafe { libc::kill(agent, libc::SIGSTOP) };
    interrupt_again(&mut terminal);
    terminal.wait_for_text("Stopping at once");
    interrupt_again(&mut terminal);
    assert_eq!(terminal.end().signal(), Some(libc::SIGINT));
    assert!(terminal.is_restored());
    let text = terminal.screen.normal();
    assert!(text.contains("may still be busy"), "{text}");
    // SAFETY: as above.
    unsafe { libc::kill(agent, libc::SIGCONT) };
}

#[test]
fn sigterm_lets_a_leader_write_its_result() {
    let _alone = alone();
    let (server, result) = (recording::http(), Output::new());
    let (_agents, places) = agents(&["lg-one"]);
    let more = "--rps 100 --duration 10m --output json";
    let mut command = view_of_leader(&server, &places, more);
    let mut terminal = Terminal::run(&mut command, SIZE, Some(result.file()), None);
    terminal.wait_for_text("of 100 requests/s");
    terminal.signal(libc::SIGTERM);
    assert_eq!(terminal.end().signal(), Some(libc::SIGTERM));
    assert!(terminal.is_restored());
    let error = &result.json()["error"];
    assert_eq!(error, "the test was stopped by a signal");
}

/// A leader with an API, and whoever uses that.
struct Daemon {
    running: Running,
    addr: String,
    logins: Logins,
    operator: reqwest::blocking::Client,
    _results: tempfile::TempDir,
}

impl Daemon {
    fn start(agents: &str) -> Self {
        let results = tempfile::tempdir().unwrap();
        let logins = Logins::at(results.path());
        let dir = results.path().display();
        let args = format!("--workers {agents} --results-dir {dir} --listen 127.0.0.1:0");
        let running = Running::start(&mut cli(&format!("leader-server {args}")));
        Self {
            addr: running.addr("leader API"),
            running,
            operator: https(&logins.files(Kind::Operator)),
            logins,
            _results: results,
        }
    }

    /// 100 requests per second for that long. Returns the ID.
    fn submit(&self, server: &Recording, duration: &str) -> String {
        let test = json!({
            "targets": [format!("http://{}/cart", server.addr)],
            "duration": duration,
            "cores": 1,
            "control_interval": "1s",
            "rate": {"type": "Static", "rps": 100.0},
        });
        let request = self.operator.post(format!("https://{}/tests", self.addr));
        let answer: Value = request.json(&test).send().unwrap().json().unwrap();
        answer["test"]["id"].as_str().unwrap().into()
    }

    fn get(&self, id: &str, what: &str) -> Value {
        let url = format!("https://{}/tests/{id}{what}", self.addr);
        self.operator.get(url).send().unwrap().json().unwrap()
    }

    fn hold(&self, id: &str, rate: f64) {
        let url = format!("https://{}/tests/{id}/hold", self.addr);
        let request = self.operator.put(url).json(&json!({"rps": rate}));
        request.send().unwrap().error_for_status().unwrap();
    }

    /// Whoever looks at a test. Certificates of the machine are of no use for that.
    fn watch_as(&self, user: Kind, more: &str) -> Command {
        let mut command = cli(&format!("watch --leader {} {more}", self.addr));
        command.arg("--login").arg(self.logins.dir(user));
        command
    }

    fn watch(&self, more: &str) -> Command {
        self.watch_as(Kind::Operator, more)
    }
}

#[test]
fn a_test_can_be_watched_from_elsewhere() {
    let _alone = alone();
    let server = recording::http();
    let (_agents, places) = agents(&["lg-one", "lg-two"]);
    let leader = Daemon::start(&places);
    let id = leader.submit(&server, "10m");
    let mut terminal = Terminal::run(&mut leader.watch(""), SIZE, None, None);
    terminal.wait_for_text("of 100 requests/s");
    terminal.send("2");
    terminal.wait_for("both agents", |screen| {
        let text = screen.text();
        text.contains("lg-one") && text.contains("lg-two")
    });
    terminal.send(BY_NAME);
    terminal.send("\x1b[B\r");
    terminal.wait_for_text("› lg-two");
    terminal.send("2");
    terminal.wait_for_text("worker 0");
    terminal.send("\x1b[B\r");
    terminal.wait_for_text("Who else is on CPU");
    // What the agent has said, and then the leader.
    terminal.send("\x1b\x1b");
    std::thread::sleep(Duration::from_millis(100));
    terminal.send("l");
    terminal.wait_for_text("test started initial_rps=");
    terminal.send("\x1b\x1b");
    std::thread::sleep(Duration::from_millis(100));
    terminal.send("\x1b6");
    terminal.wait_for_text("leader               found agent at");

    terminal.wait_for_text("p pause");
    answer(&mut terminal, "p", "Pause the test?");
    terminal.wait_for_text("PAUSED");
    assert_eq!(leader.get(&id, "/controller")["held_rps"], 0.0);
    answer(&mut terminal, "p", "Go on?");
    terminal.wait_for_text("RUNNING");
    terminal.send(CTRL_C);
    assert!(terminal.end().success());
    assert!(terminal.is_restored());
    let last_words = format!("{id}: the test goes on.");
    assert_in_order(&terminal.screen.normal(), &[&last_words]);
    assert_eq!(leader.get(&id, "")["status"], "running");

    // No snapshot shows the rate just before this pause.
    leader.hold(&id, 40.0);
    leader.hold(&id, 0.0);
    let watch = &mut leader.watch(&format!("--test {id}"));
    let mut terminal = Terminal::run(watch, SIZE, None, None);
    terminal.wait_for_text("PAUSED");
    answer(&mut terminal, "p", "40/s again, as before the pause");
    terminal.wait_for_text("HELD at 40/s");
    // Whoever leaves at once has said it nevertheless.
    answer(&mut terminal, "s", "Stop the test?");
    terminal.send("q");
    assert!(terminal.end().success());
    let last_words = format!("{id}: the test comes to its end.");
    assert_in_order(&terminal.screen.normal(), &[&last_words]);
    wait_until("the end", || leader.get(&id, "")["status"] == "cancelled");
}

/// Neither do they see what is only for whoever runs the services.
#[test]
fn whoever_may_only_look_changes_nothing() {
    let _alone = alone();
    let server = recording::http();
    let (agents, places) = agents(&["lg-one"]);
    let leader = Daemon::start(&places);
    let id = leader.submit(&server, "10m");
    let watch = &mut leader.watch_as(Kind::Viewer, "");
    let mut terminal = Terminal::run(watch, SIZE, None, None);
    terminal.wait_for_text("of 100 requests/s");
    terminal.wait_for("its keys", |screen| {
        let text = screen.text();
        text.contains("l log") && !text.contains("p pause")
    });
    for key in ["p", "s", "S"] {
        terminal.send("6");
        terminal.wait_for_text("follows the end");
        terminal.send(key);
        terminal.wait_for_text("Your certificate may look at this test, but not change it.");
        terminal.send("1");
        terminal.wait_for_text("of 100 requests/s");
    }

    // Both services write down who uses them.
    let hold = format!("https://{}/tests/{id}/hold", leader.addr);
    let hold = leader.operator.put(hold).json(&json!({ "rps": 50.0 }));
    assert!(hold.send().unwrap().status().is_success());
    let of_cluster = https(&machine().dir().files(Kind::Operator));
    let info = of_cluster.get(format!("https://{places}/info"));
    assert_eq!(info.send().unwrap().status(), 403);
    leader.running.says("/hold");
    agents[0].says("audit: ");
    terminal.wait_for_text("HELD at 50/s");
    terminal.send("q");
    assert!(terminal.end().success());
    assert_eq!(leader.get(&id, "")["status"], "running");
    let test = format!("https://{}/tests/{id}", leader.addr);
    let look = || leader.get(&id, "/live?agent=lg-one&lines_after=0");
    let lines = || {
        let live = look();
        let lines = live["news"]["lines"].as_array().unwrap().iter();
        let texts = lines.map(|l| (l["node"].is_null(), l["text"].as_str().unwrap().to_string()));
        texts.collect::<Vec<_>>()
    };
    wait_until("what the agent says", || {
        lines().iter().any(|(is_leader, _)| !is_leader)
    });
    assert!(leader
        .operator
        .delete(test)
        .send()
        .unwrap()
        .status()
        .is_success());
    wait_until("the end", || leader.get(&id, "")["status"] == "cancelled");
    let lines = lines();
    for is_leader in [true, false] {
        assert!(lines.iter().any(|line| line.0 == is_leader), "{lines:?}");
    }
    assert!(
        !lines.iter().any(|(_, text)| text.contains("audit")),
        "{lines:?}"
    );
}

#[test]
fn whoever_watches_waits_for_the_next_test_and_stays_until_they_leave() {
    let _alone = alone();
    let server = recording::http();
    let (_agents, places) = agents(&["lg-one"]);
    let leader = Daemon::start(&places);
    let mut terminal = Terminal::run(&mut leader.watch(""), SIZE, None, None);
    terminal.wait_for_text(&format!("no test runs at {}, waiting", leader.addr));
    let id = leader.submit(&server, "7s");
    terminal.wait_for_text("of 100 requests/s");
    terminal.wait_for_text("the test is completed");
    terminal.send("\x1b[D\x1b[D");
    terminal.wait_for_text("LOOKING BACK");
    terminal.wait_for_text("of 100 requests/s");
    terminal.send(" ");
    terminal.wait_for_text(" OVER ");
    terminal.send("q");
    assert!(terminal.end().success());
    let text = terminal.screen.normal();
    let result = format!("https://{}/tests/{id}/result", leader.addr);
    assert_in_order(&text, &[&id, "the test is completed", &result]);
    assert_eq!(leader.get(&id, "/result")["status"], "completed");

    // Nobody has to be there in time.
    let mut terminal = Terminal::run(&mut leader.watch(""), (200, 30), None, None);
    terminal.wait_for_text(&format!("how the last one was: --test {id}"));
    terminal.signal(libc::SIGINT);
    assert_eq!(terminal.end().signal(), Some(libc::SIGINT));
    let watch = &mut leader.watch(&format!("--test {id}"));
    let mut terminal = Terminal::run(watch, SIZE, None, None);
    terminal.wait_for_text("the test is completed");
    terminal.signal(libc::SIGTERM);
    assert_eq!(terminal.end().signal(), Some(libc::SIGTERM));
    assert!(terminal.is_restored());
}

/// It is the next one, and whoever waits for it wants to know that it failed.
#[test]
fn a_test_that_fails_at_once_is_shown_to_whoever_waits_for_it() {
    let _alone = alone();
    let server = recording::http();
    let (agents, places) = agents(&["lg-one"]);
    let leader = Daemon::start(&places);
    drop(agents);
    let first = leader.submit(&server, "7s");
    wait_until("its end", || leader.get(&first, "")["status"] == "failed");
    let mut terminal = Terminal::run(&mut leader.watch(""), (200, 30), None, None);
    terminal.wait_for_text("waiting for the next one");
    let second = leader.submit(&server, "7s");
    terminal.wait_for_text(&second);
    terminal.wait_for_text("the test failed: ");
    terminal.wait_for_text(" OVER ");
    terminal.send("q");
    assert!(terminal.end().success());
    let text = terminal.screen.normal();
    assert_in_order(&text, &["waiting", &second, "the test failed: ", "/result"]);
}

/// Whoever sends it: the test belongs to somebody else.
#[test]
fn a_signal_ends_the_view_and_not_the_test() {
    let _alone = alone();
    let server = recording::http();
    let (_agents, places) = agents(&["lg-one"]);
    let leader = Daemon::start(&places);
    let id = leader.submit(&server, "10m");
    let watch = || {
        // Wide enough for the longest line.
        let mut terminal = Terminal::run(&mut leader.watch(""), (200, 30), None, None);
        terminal.wait_for_text("of 100 requests/s");
        terminal
    };
    for signal in [libc::SIGINT, libc::SIGQUIT] {
        let mut terminal = watch();
        terminal.signal(signal);
        assert_eq!(terminal.end().signal(), Some(signal));
        assert!(terminal.is_restored());
        let text = terminal.screen.normal();
        assert!(!text.contains("stop"), "{text}");
    }
    assert_eq!(leader.get(&id, "")["status"], "running");

    // Nor does it wait for a leader that does not answer.
    let (mut patient, mut impatient) = (watch(), watch());
    let of_leader = |signal| {
        let process = leader.running.process.id() as i32;
        // SAFETY: this only sends a signal.
        assert_eq!(unsafe { libc::kill(process, signal) }, 0);
    };
    of_leader(libc::SIGSTOP);
    // Both have given up their connection by then, and what they want gets no other one.
    for terminal in [&mut patient, &mut impatient] {
        terminal.wait_for_text("No answer from the leader: it says nothing for");
    }
    let begin = Instant::now();
    for terminal in [&mut patient, &mut impatient] {
        answer(terminal, "p", "Pause the test?");
        terminal.send("q");
    }
    let waits = "waiting until the leader knows this wish: pause. To leave without that: Ctrl-C";
    impatient.wait_for("the reason", |screen| screen.normal().contains(waits));
    impatient.send(CTRL_C);
    assert_eq!(impatient.end().signal(), Some(libc::SIGINT));
    assert!(impatient.is_restored());
    assert!(patient.end().success());
    assert!(begin.elapsed() < Duration::from_secs(20));
    let last_words = format!("{id}: the leader does not answer, so nobody knows how");
    let not_sent = "pause: No effect: it says nothing for 10 s.";
    assert_in_order(&patient.screen.normal(), &[waits, not_sent, &last_words]);
    of_leader(libc::SIGCONT);
}

#[test]
fn a_leader_that_is_gone_does_not_end_the_view() {
    let _alone = alone();
    let server = recording::http();
    let (_agents, places) = agents(&["lg-one"]);
    let mut leader = Daemon::start(&places);
    let id = leader.submit(&server, "10m");
    let mut terminal = Terminal::run(&mut leader.watch(""), SIZE, None, None);
    terminal.wait_for_text("of 100 requests/s");
    leader.running.process.kill().unwrap();
    terminal.wait_for_text("No answer from the leader: Connection refused");
    answer(&mut terminal, "s", "Stop the test?");
    terminal.wait_for_text("No effect: Connection refused");
    terminal.send("q");
    assert!(terminal.end().success());
    let last_words = format!("{id}: the leader does not answer");
    assert_in_order(&terminal.screen.normal(), &["stop: No effect", &last_words]);
}

/// The view goes on with the next login. Nobody has to start it again, nor the leader.
#[test]
fn a_login_can_end_while_somebody_watches() {
    let _alone = alone();
    let server = recording::http();
    let (_agents, places) = agents(&["lg-one"]);
    let leader = Daemon::start(&places);
    leader.submit(&server, "10m");
    let ends_in = |seconds| Some((SystemTime::now() + Duration::from_secs(seconds)).into());
    leader.logins.change(Kind::Viewer, |viewer| {
        viewer.until = ends_in(8);
        Ok(())
    });
    leader.logins.log_in_again(Kind::Viewer);
    let watch = &mut leader.watch_as(Kind::Viewer, "");
    // Wide enough for all of it.
    let mut terminal = Terminal::run(watch, (300, 30), None, None);
    terminal.wait_for_text("of 100 requests/s");
    let dir = leader.logins.dir(Kind::Viewer);
    let again = format!("netanvil-cli login --out {}", dir.display());
    let ended = format!("your login has ended, so log in again: {again}. It was good until 20");
    terminal.wait_for_text(&format!("No answer from the leader: {ended}"));
    // The log has it as well, for whoever has less room.
    terminal.send(WHOLE_LOG);
    terminal.wait_for_text(&format!("To log in again: {again}"));
    let (code, said) = refusal(&mut leader.watch_as(Kind::Viewer, ""));
    assert_eq!(code, Some(2), "{said}");
    let expected = format!("your login at {} ended at 20", leader.addr);
    assert!(said.contains(&expected), "{said}");
    assert!(
        said.contains(&format!("so log in again: {again}")),
        "{said}"
    );

    // The rest of the screen is the same without an answer.
    let goes_on = |terminal: &mut Terminal| {
        terminal.wait_for("an answer", |screen| !screen.text().contains("No answer"));
    };
    leader.logins.change(Kind::Viewer, |viewer| {
        viewer.until = None;
        Ok(())
    });
    leader.logins.log_in_again(Kind::Viewer);
    goes_on(&mut terminal);

    leader
        .logins
        .change(Kind::Viewer, |viewer| viewer.end_logins());
    let ended = "a change in the list of users has ended this login of viewer. To log in again: ";
    terminal.wait_for_text(&format!("No answer from the leader: {ended}"));
    leader.logins.log_in_again(Kind::Viewer);
    goes_on(&mut terminal);

    // Somebody else may do more now.
    terminal.send("1");
    assert!(!terminal.screen.text().contains("p pause"));
    leader.logins.change(Kind::Viewer, |viewer| {
        viewer.role = Kind::Operator;
        Ok(())
    });
    terminal.wait_for_text("No answer from the leader: viewer viewer is now operator viewer");
    leader.logins.log_in_again(Kind::Viewer);
    terminal.wait_for_text("p pause");
    leader.logins.remove(Kind::Viewer);
    let gone = "No answer from the leader: viewer was removed from the list of users";
    terminal.wait_for_text(gone);
    terminal.send("q");
    assert!(terminal.end().success());
}

/// What `watch` says that cannot show anything, and how it ends.
fn refusal(command: &mut Command) -> (Option<i32>, String) {
    let mut terminal = Terminal::run(command, (300, 30), None, None);
    let code = terminal.end().code();
    (code, terminal.screen.normal())
}

#[test]
fn whoever_cannot_watch_is_told_why() {
    let _alone = alone();
    let leader = Daemon::start("127.0.0.1:1");
    let server = recording::http();
    let id = leader.submit(&server, "10m");
    wait_until("the end", || leader.get(&id, "")["status"] == "failed");
    // There were no agents, but it says so.
    let watch = &mut leader.watch(&format!("--test {id}"));
    let mut terminal = Terminal::run(watch, SIZE, None, None);
    terminal.wait_for_text("the test failed: ");
    terminal.send("q");
    assert!(terminal.end().success());

    let (code, said) = refusal(leader.watch("--test").arg(""));
    assert_eq!(code, Some(2), "{said}");
    let (code, said) = refusal(&mut leader.watch("--test nonsense"));
    let expected = format!("the leader at {} knows no test nonsense", leader.addr);
    assert!(said.contains(&expected), "{said}");
    assert_eq!(code, Some(1));
    let nobody_there = &mut cli("watch --leader 127.0.0.1:1 --login");
    let (code, said) = refusal(nobody_there.arg(leader.logins.dir(Kind::Viewer)));
    let expected = "no answer from the leader at 127.0.0.1:1";
    assert_in_order(&said, &[expected, "Connection refused"]);
    assert_eq!(code, Some(1));
    let (code, said) = refusal(leader.watch("").env("TERM", "dumb"));
    assert!(said.contains("cannot show a test here: "), "{said}");
    assert_eq!(code, Some(1));

    // Only a login says who somebody is.
    let home = tempfile::tempdir().unwrap();
    let watch = |more: &str| {
        let line = format!("watch --leader {} {more}", leader.addr);
        let (code, said) = refusal(cli(&line).env("HOME", home.path()));
        assert_eq!(code, Some(2), "{said}");
        said
    };
    let not_logged_in = format!("you have not logged in at {}", leader.addr);
    let how = "On its machine, 'netanvil-cli users add' shows the whole command";
    assert_in_order(&watch(""), &[&not_logged_in, " yet. ", how, "--login"]);
    let other = home.path().join(LoginDir::PLACE).join("leader1_8080");
    std::fs::create_dir_all(&other).unwrap();
    let only_there = format!(", only at {}. ", other.display());
    assert_in_order(&watch(""), &[&not_logged_in, &only_there, how]);
    let said = watch(&format!("--login {}", other.display()));
    let no_login = format!("there is no login in {}", other.display());
    assert_in_order(&said, &[&no_login, "netanvil-cli login --out"]);
}
