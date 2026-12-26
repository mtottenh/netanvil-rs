//! The view in a real terminal: a program is started in one, somebody types, and the
//! terminal has to be in order afterwards, whatever has happened.

#![cfg(target_os = "linux")]

mod made_up;

use std::fs::File;
use std::io::{IsTerminal, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use made_up::live::{handle, Event, Live};
use netanvil_dashboard::testing::{Screen, Terminal};
use netanvil_dashboard::{is_gone, is_shown, wait_until_gone};
use netanvil_dashboard::{App, CtrlC, Dashboard, Look, Setup, Source};

const PLAN: &str = "NETANVIL_TEST_OF_THE_VIEW";

/// No test, but the program that the others run: this file once more, with a plan of
/// what it does when somebody pauses the rate.
#[test]
fn the_program() {
    let Ok(plan) = std::env::var(PLAN) else {
        return;
    };
    let note = |text: &str| {
        let _ = std::io::stderr().write_all(format!("{text}\n").as_bytes());
    };
    let (events, happens) = channel();
    // What would be printed at once without the view.
    let log = Arc::new(Mutex::new(String::from("a line of the log\n")));
    let test = Live::new("worker", events);
    let setup = Setup {
        about: test.test.about(),
        look: Look::detect(),
        ctrl_c: match &plan[..] {
            "leave" => CtrlC::Leave,
            _ => CtrlC::Interrupt,
        },
        ends: match &plan[..] {
            "handle signals" => vec![libc::SIGHUP],
            _ => vec![libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT],
        },
        on_panic: {
            let log = log.clone();
            Box::new(move |panic| log.lock().unwrap().push_str(&format!("{panic}\n")))
        },
    };
    let source = Program {
        test,
        log: log.clone(),
        plan: plan.clone(),
        is_told: false,
    };
    let view = match Dashboard::start(setup, source) {
        Ok(view) => view,
        Err(why) => return note(&format!("no view: {why}")),
    };
    if plan != "ignore ctrl-c" {
        handle(libc::SIGINT);
    }
    if plan == "handle signals" {
        handle(libc::SIGTERM);
    }
    let is_seen = std::io::stderr().is_terminal();
    for event in happens {
        let text = format!("event: {event:?}");
        match is_shown() && is_seen {
            true => log.lock().unwrap().push_str(&format!("{text}\n")),
            false => note(&text),
        }
        match event {
            Event::Told(netanvil_dashboard::Command::Hold(_)) => match &plan[..] {
                "end while the view is busy" => break,
                "panic" => panic!("everything is lost"),
                "panic elsewhere" => {
                    let thread = std::thread::spawn(|| panic!("a part is lost"));
                    assert!(thread.join().is_err());
                }
                "abort" => std::process::abort(),
                _ => {}
            },
            Event::Told(netanvil_dashboard::Command::StopNow) => break,
            Event::Interrupted(2) if plan != "handle signals" => break,
            Event::Interrupted(4) => break,
            _ => {}
        }
    }
    let is_patient = plan == "be patient at the end";
    if is_patient {
        // Whatever is left of its buffer would do for the little that the view needs.
        let mut tty = File::options();
        let tty = tty.write(true).custom_flags(libc::O_NONBLOCK);
        let mut tty = tty.open("/dev/tty").unwrap();
        while tty.write(b" ").is_ok() {}
    }
    drop(view);
    if is_patient {
        assert!(!is_shown() && !is_gone());
        wait_until_gone(Some(Duration::from_millis(1)));
        assert!(!is_gone());
        note("no view, but the terminal does not know that");
        wait_until_gone(None);
        assert!(is_gone());
    }
    note("the report");
    netanvil_dashboard::interrupt_others(|| {
        if plan == "wait for readers" {
            note("time for readers");
            std::thread::sleep(Duration::from_secs(3600));
        }
    });
}

struct Program {
    test: Live,
    log: Arc<Mutex<String>>,
    plan: String,
    is_told: bool,
}

/// Say something while the view is there. The cursor can be at the end of a line, where
/// the text would be cut off.
fn say(text: &str) {
    let _ = std::io::stderr().write_all(format!("\r{text}\n").as_bytes());
}

/// The view takes nothing in any more.
fn hang() -> ! {
    say("it hangs");
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

/// The view is busy until somebody has pressed a key.
fn wait_for_a_key() {
    say("it is busy");
    let tty = File::open("/dev/tty").unwrap();
    let mut waiting = 0;
    while waiting == 0 {
        std::thread::sleep(Duration::from_millis(20));
        // SAFETY: there is room for the number.
        if unsafe { libc::ioctl(tty.as_raw_fd(), libc::FIONREAD, &mut waiting) } < 0 {
            // The terminal is gone, as the test has failed.
            break;
        }
    }
    // Then the end of the test comes before it looks for keys again.
    std::thread::sleep(Duration::from_millis(200));
}

impl Source for Program {
    fn update(&mut self, app: &mut App) -> bool {
        if std::mem::take(&mut self.is_told) {
            match &self.plan[..] {
                "break the view" => panic!("the view is lost"),
                "hang" => hang(),
                _ => {}
            }
        }
        self.test.update(app)
    }

    fn tell(&mut self, command: netanvil_dashboard::Command) {
        self.is_told = true;
        self.test.tell(command);
        if self.plan == "end while the view is busy" {
            wait_for_a_key();
        }
    }

    fn interrupted(&mut self) {
        self.test.interrupted();
    }

    fn left(&mut self) {
        self.test.left();
    }

    fn stood_still(&mut self, time: Duration) {
        self.test.stood_still(time);
    }

    fn uncover(&mut self) {
        if self.plan == "hang at the end" {
            hang();
        }
        let kept = std::mem::take(&mut *self.log.lock().unwrap());
        // As far as the terminal takes it.
        let _ = std::io::stderr().write_all(kept.as_bytes());
    }
}

/// How to start the program, with more in front of it.
fn command(plan: &str, wrapper: &[&str]) -> Command {
    let this = std::env::current_exe().unwrap();
    let mut parts = wrapper.iter().map(std::ffi::OsString::from);
    let mut command = match parts.next() {
        Some(first) => Command::new(first),
        None => Command::new(&this),
    };
    command.args(parts);
    if !wrapper.is_empty() {
        command.arg(&this);
    }
    command.args(["the_program", "--exact", "--nocapture"]);
    command.env(PLAN, plan).env("TERM", "xterm-256color");
    command.env("LC_ALL", "C.UTF-8").env_remove("NO_COLOR");
    command
}

fn start(plan: &str) -> Terminal {
    let mut terminal = Terminal::run(&mut command(plan, &[]), (80, 24), None, None);
    terminal.wait_for_text("checkout-soak");
    terminal
}

/// Answer a question, which wants to be read first.
fn answer(terminal: &mut Terminal, key: &str, question: &str) {
    terminal.send(key);
    terminal.wait_for_text(question);
    std::thread::sleep(Duration::from_millis(400));
    terminal.send("y");
}

/// Another press of Ctrl-C, after one that was seen. Earlier than this, it would be the
/// same one.
fn interrupt_again(terminal: &mut Terminal) {
    std::thread::sleep(Duration::from_millis(800));
    terminal.send("\x03");
}

fn pause(terminal: &mut Terminal) {
    answer(terminal, "p", "Pause");
}

/// Everything after the end is on the normal screen, below what was there before.
fn assert_in_order(terminal: &Terminal, expected: &[&str]) {
    let text = terminal.screen.normal();
    assert!(terminal.is_restored(), "{text}");
    assert!(terminal.screen.unknown.is_empty(), "{:?}", terminal.screen);
    let mut rest = &text[..];
    for part in expected {
        let at = rest.find(part);
        rest = &rest[at.unwrap_or_else(|| panic!("no {part:?} in\n{text}"))..];
    }
    let is_of_view = |c: char| ('\u{2500}'..='\u{25ff}').contains(&c);
    assert!(!text.contains(is_of_view), "{text}");
}

fn wait_for_text_in(file: &tempfile::NamedTempFile, expected: &str) {
    let begin = Instant::now();
    loop {
        let text = std::fs::read_to_string(file.path()).unwrap();
        if text.contains(expected) {
            return;
        }
        assert!(begin.elapsed() < Duration::from_secs(60), "{text}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn it_shows_the_test_and_obeys_keys() {
    let mut terminal = start("run");
    assert!(terminal.screen.is_other());
    assert!(!terminal.is_restored());
    // The keys of a menu, an arrow, and a key with a longer code.
    terminal.wait_for_text("↑↓ choose");
    terminal.send("2");
    terminal.wait_for_text("lg-07");
    terminal.send("\x1b[B\x1b[B\r");
    terminal.wait_for_text("checkout-soak › ");
    terminal.send("\x1b");
    let is_back = |screen: &Screen| !screen.text().contains("checkout-soak › ");
    terminal.wait_for("way back", is_back);
    // Time passes without any key.
    let time = |screen: &Screen| screen.text().lines().next().unwrap().to_owned();
    let before = time(&terminal.screen);
    terminal.wait_for("progress", |screen| time(screen) != before);
    // Leave it. The test goes on, and Ctrl-C still belongs to it.
    terminal.send("q");
    terminal.wait_for_text("event: Left");
    assert_in_order(&terminal, &["a line of the log", "event: Left"]);
    terminal.send("\x03");
    terminal.wait_for_text("event: Interrupted(1)");
    terminal.send("\x03");
    assert!(terminal.end().success());
    let expected = ["Interrupted(1)", "Interrupted(2)", "the report"];
    assert_in_order(&terminal, &expected);
}

#[test]
fn it_follows_the_size_of_the_terminal() {
    let mut terminal = start("run");
    for (width, height) in [(140, 45), (60, 16), (1, 1), (100, 30)] {
        terminal.resize(width, height);
        let is_drawn = |screen: &Screen| {
            let text = screen.text();
            // Its last line is that of the keys, which begins at the left.
            let keys = text.lines().nth(height - 1).unwrap_or_default();
            height == 1 || keys.starts_with(" ↑↓") && !text.contains("┃\n\n")
        };
        terminal.wait_for(&format!("picture of {width}x{height}"), is_drawn);
    }
    terminal.send("\x03");
    terminal.wait_for_text("Stopping");
    interrupt_again(&mut terminal);
    assert!(terminal.end().success());
    assert_in_order(&terminal, &["a line of the log", "the report"]);
}

#[test]
fn ctrl_l_repairs_what_others_have_written() {
    let mut terminal = start("run");
    terminal.wait_for_text("↑↓ choose");
    // Somebody writes to the terminal, as `wall` does.
    terminal
        .screen
        .feed(b"\x1b[1;1HBroadcast message\x1b[5;1Hfrom root");
    assert!(terminal.screen.text().contains("from root"));
    terminal.send("\x0c");
    let is_repaired = |screen: &Screen| {
        let text = screen.text();
        !text.contains("Broadcast") && !text.contains("root") && text.contains("checkout-soak")
    };
    terminal.wait_for("repaired picture", is_repaired);
    terminal.signal(libc::SIGTERM);
    terminal.end();
}

/// The program stops its test for both. Something worse can follow `kill`, which nobody
/// can handle.
#[test]
fn whoever_presses_ctrl_c_sees_the_end_and_kill_takes_the_view_away() {
    let mut terminal = start("handle signals");
    terminal.send("\x03");
    terminal.wait_for_text("waiting for the last requests");
    interrupt_again(&mut terminal);
    terminal.wait_for_text("Ctrl-C again ends without");
    assert!(terminal.screen.is_other());
    terminal.signal(libc::SIGTERM);
    terminal.wait_for_text("event: Left");
    let expected = ["a line of the log", "Interrupted(2)", "event: Left"];
    assert_in_order(&terminal, &expected);
    // It hears of them all the same.
    terminal.signal(libc::SIGTERM);
    assert!(terminal.end().success());
    assert_in_order(&terminal, &["Left", "Interrupted(4)", "the report"]);
}

/// Without the view, the terminal sends it to all of them at once. But some would not wait
/// for the end then, and kill the program.
#[test]
fn ctrl_c_is_for_a_script_as_well_but_only_at_the_end() {
    let script = r#"
        trap 'echo "the script, too"' INT
        "$0" "$@" | (trap 'echo "whoever reads its output" >&2' INT; cat)
        echo "the next one"
    "#;
    let mut command = command("run", &["sh", "-c", script]);
    let mut terminal = Terminal::run(&mut command, (80, 24), None, None);
    terminal.wait_for_text("checkout-soak");
    terminal.send("\x03");
    terminal.wait_for_text("waiting for the last requests");
    interrupt_again(&mut terminal);
    assert!(terminal.end().success());
    let expected = [
        "the report",
        "whoever reads its output",
        "the script, too",
        "the next one",
    ];
    assert_in_order(&terminal, &expected);
}

/// Nobody can know that the test ends by itself just then.
#[test]
fn ctrl_c_is_for_a_script_as_well_when_the_view_does_not_read_it_any_more() {
    let script = r#"trap 'echo "the script, too"' INT; "$0" "$@""#;
    let mut command = command("end while the view is busy", &["sh", "-c", script]);
    let mut terminal = Terminal::run(&mut command, (80, 24), None, None);
    terminal.wait_for_text("checkout-soak");
    pause(&mut terminal);
    terminal.wait_for_text("it is busy");
    terminal.send("\x03");
    assert!(terminal.end().success());
    assert_in_order(&terminal, &["the report", "the script, too"]);
}

/// Its end comes at once then, but the script has to know of Ctrl-C all the same.
#[test]
fn ctrl_c_is_for_a_script_as_well_if_something_else_ends_the_program() {
    ctrl_c_and_then("run", "waiting for the last requests", libc::SIGHUP);
    for signal in [libc::SIGHUP, libc::SIGQUIT, libc::SIGTERM] {
        ctrl_c_and_then("wait for readers", "time for readers", signal);
    }
}

/// The signal is only for the program, when it has said `text`.
fn ctrl_c_and_then(plan: &str, text: &str, signal: libc::c_int) {
    let id = tempfile::NamedTempFile::new().unwrap();
    let script = r#"
        trap 'echo "the script, too"' INT
        sh -c 'echo $$ > "$ID"; exec "$0" "$@"' "$0" "$@"
        echo "the next one"
    "#;
    let mut command = command(plan, &["sh", "-c", script]);
    command.env("ID", id.path());
    let mut terminal = Terminal::run(&mut command, (80, 24), None, None);
    terminal.wait_for_text("checkout-soak");
    terminal.send("\x03");
    terminal.wait_for_text("waiting for the last requests");
    if plan == "wait for readers" {
        interrupt_again(&mut terminal);
    }
    terminal.wait_for_text(text);
    let id = std::fs::read_to_string(id.path()).unwrap();
    // SAFETY: this only sends a signal.
    unsafe { libc::kill(id.trim().parse().unwrap(), signal) };
    terminal.end();
    let expected = ["a line of the log", "the script, too", "the next one"];
    assert_in_order(&terminal, &expected);
    let has_report = terminal.screen.normal().contains("the report");
    assert_eq!(has_report, plan == "wait for readers");
}

/// Then the end of the program has nothing to do with it.
#[test]
fn a_program_that_ignores_ctrl_c_does_not_keep_it_from_others() {
    let told = tempfile::NamedTempFile::new().unwrap();
    let script = r#"
        (trap "" INT; exec "$0" "$@") | (trap 'echo "interrupted" > "$TOLD"' INT; cat)
    "#;
    let mut command = command("ignore ctrl-c", &["sh", "-c", script]);
    command.env("TOLD", told.path());
    let mut terminal = Terminal::run(&mut command, (80, 24), None, None);
    terminal.wait_for_text("checkout-soak");
    terminal.send("\x03");
    wait_for_text_in(&told, "interrupted");
    assert!(terminal.screen.is_other());
    answer(&mut terminal, "S", "at once");
    terminal.end();
    assert_in_order(&terminal, &["the report"]);
}

#[test]
fn the_terminal_is_restored_when_a_signal_ends_the_program() {
    for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT, libc::SIGABRT] {
        let mut terminal = start("run");
        match signal {
            // This is a key.
            libc::SIGQUIT => terminal.send("\x1c"),
            signal => terminal.signal(signal),
        }
        assert_eq!(terminal.end().signal(), Some(signal));
        let log: &[&str] = match signal {
            // Nobody can say anything any more.
            libc::SIGABRT => &[],
            _ => &["a line of the log"],
        };
        assert_in_order(&terminal, log);
        assert!(!terminal.screen.normal().contains("report"));
    }
}

#[test]
fn the_terminal_is_restored_after_a_panic() {
    let mut terminal = start("panic");
    pause(&mut terminal);
    assert!(!terminal.end().success());
    assert_in_order(&terminal, &["a line of the log", "everything is lost"]);
}

#[test]
fn a_panic_elsewhere_is_reported_but_not_on_the_view() {
    let mut terminal = start("panic elsewhere");
    pause(&mut terminal);
    terminal.wait_for_text("PAUSED");
    assert!(!terminal.screen.text().contains("a part is lost"));
    terminal.send("\x03");
    terminal.wait_for_text("Stopping");
    interrupt_again(&mut terminal);
    assert!(terminal.end().success());
    let expected = ["a line of the log", "a part is lost", "the report"];
    assert_in_order(&terminal, &expected);
}

#[test]
fn if_the_view_breaks_the_test_goes_on() {
    let mut terminal = start("break the view");
    pause(&mut terminal);
    terminal.wait_for_text("event: Left");
    let expected = ["the view is lost", "a line of the log", "event: Left"];
    assert_in_order(&terminal, &expected);
    terminal.send("\x03");
    terminal.wait_for_text("Interrupted(1)");
    terminal.send("\x03");
    assert!(terminal.end().success());
    assert_in_order(&terminal, &["Interrupted(2)", "the report"]);
}

#[test]
fn abort_leaves_the_terminal_in_order() {
    let mut terminal = start("abort");
    pause(&mut terminal);
    assert_eq!(terminal.end().signal(), Some(libc::SIGABRT));
    assert!(terminal.is_restored());
}

/// A shell with job control, which goes on when the program is stopped.
const SHELL: [&str; 3] = [
    "sh",
    "-c",
    r#"set -m; "$0" "$@"; echo "stopped with $?"; read line; fg > /dev/null; echo "ended with $?""#,
];

#[test]
fn ctrl_z_gives_the_terminal_to_the_shell_and_fg_brings_the_view_back() {
    for by_key in [true, false] {
        let mut command = command("run", &SHELL);
        let mut terminal = Terminal::run(&mut command, (80, 24), None, None);
        terminal.wait_for_text("checkout-soak");
        match by_key {
            true => terminal.send("\x1a"),
            false => terminal.signal(libc::SIGTSTP),
        }
        // The shell reads a line, with the settings that it knows.
        terminal.wait_for_text("stopped with 148");
        assert_in_order(&terminal, &["a line of the log", "stopped with 148"]);
        std::thread::sleep(Duration::from_millis(1_500));
        terminal.send("\n");
        terminal.wait_for("view after fg", |screen| {
            screen.is_other() && screen.text().contains("checkout-soak")
        });
        terminal.send("q");
        terminal.wait_for_text("event: Left");
        // It was told how long that took.
        let text = terminal.screen.normal();
        let still = text.split("event: StoodStill(").nth(1).unwrap_or_default();
        let still = still.split('s').next().unwrap_or_default();
        assert!(still.parse::<f64>().is_ok_and(|s| s >= 1.0), "{text}");
        terminal.signal(libc::SIGINT);
        terminal.wait_for_text("Interrupted(1)");
        terminal.signal(libc::SIGINT);
        terminal.end();
        assert_in_order(&terminal, &["Interrupted(2)", "the report", "ended with 0"]);
    }
}

/// As `kill %1` does it in many shells: a stopped program only notices the first signal
/// after the second one.
#[test]
fn a_stopped_program_can_be_ended() {
    for (signal, name) in [(libc::SIGTERM, "TERM"), (libc::SIGHUP, "HUP")] {
        let script = format!(
            r#"set -m; "$0" "$@"; echo "stopped with $?"
            kill -{name} %1; kill -CONT %1
            for i in $(seq 200); do kill -0 %1 2>/dev/null && sleep 0.05; done
            wait %1; echo "ended with $?""#
        );
        let mut command = command("run", &["sh", "-c", &script]);
        let mut terminal = Terminal::run(&mut command, (80, 24), None, None);
        terminal.wait_for_text("checkout-soak");
        terminal.send("\x1a");
        assert!(terminal.end().success());
        let expected = format!("ended with {}", 128 + signal);
        assert_in_order(&terminal, &["stopped with 148", &expected]);
        assert!(!terminal.screen.normal().contains("the report"));
    }
}

#[test]
fn nobody_waits_for_a_terminal_that_takes_nothing() {
    // What the program itself has to say goes to a file. It would wait else, as it
    // does without a view.
    let file = tempfile::NamedTempFile::new().unwrap();
    let errors = || File::options().append(true).open(file.path()).ok();
    let mut command = command("run", &[]);
    let mut terminal = Terminal::run(&mut command, (80, 24), errors(), errors());
    terminal.wait_for_text("checkout-soak");
    stall(&mut terminal);
    // It still obeys, and ends, although nobody reads what it writes.
    terminal.send("\x03");
    wait_for_text_in(&file, "Interrupted(1)");
    interrupt_again(&mut terminal);
    assert!(terminal.end().success());
    wait_for_text_in(&file, "the report");
}

#[test]
fn a_terminal_that_takes_nothing_at_the_end_is_restored_later() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let errors = || File::options().append(true).open(file.path()).ok();
    let mut command = command("be patient at the end", &[]);
    let mut terminal = Terminal::run(&mut command, (80, 24), errors(), errors());
    terminal.wait_for_text("checkout-soak");
    stall(&mut terminal);
    terminal.send("\x03");
    wait_for_text_in(&file, "Interrupted(1)");
    interrupt_again(&mut terminal);
    wait_for_text_in(&file, "does not know that");
    std::thread::sleep(Duration::from_millis(200));
    assert!(!std::fs::read_to_string(&file).unwrap().contains("report"));
    terminal.is_stalled = false;
    assert!(terminal.end().success());
    assert!(terminal.is_restored(), "{:?}", terminal.screen);
}

/// Whoever sends a second signal does not wait for such a terminal. When it takes
/// something again, the shell gets lines as before.
#[test]
fn a_second_signal_leaves_the_settings_in_order() {
    let mut terminal = start("run");
    terminal.fill();
    terminal.signal(libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(200));
    terminal.signal(libc::SIGTERM);
    assert_eq!(terminal.end().signal(), Some(libc::SIGTERM));
    assert!(terminal.has_its_settings());
}

/// What the view still has to print can take as long as it likes.
#[test]
fn a_second_signal_waits_for_nothing() {
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        let mut terminal = start("hang at the end");
        terminal.signal(signal);
        terminal.wait_for_text("it hangs");
        terminal.signal(signal);
        assert_eq!(terminal.end().signal(), Some(signal));
        assert!(terminal.is_restored());
    }
}

/// Keys that the view has not read any more are no command for the shell.
#[test]
fn the_shell_does_not_get_what_was_typed_for_the_view() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let errors = File::options().append(true).open(file.path()).ok();
    let shell = r#"set -m; "$0" "$@"; read line; echo "the line is $line""#;
    let mut command = command("hang", &["sh", "-c", shell]);
    let mut terminal = Terminal::run(&mut command, (80, 24), None, errors);
    terminal.wait_for_text("checkout-soak");
    pause(&mut terminal);
    wait_for_text_in(&file, "it hangs");
    terminal.send("for the view\r");
    // The first one is for the thread that hangs, whichever that is.
    terminal.signal(libc::SIGTERM);
    terminal.signal(libc::SIGHUP);
    terminal.wait_for("the normal screen", |screen| !screen.is_other());
    terminal.send("for the shell\n");
    terminal.wait_for_text("the line is for the shell");
    terminal.end();
}

/// A handler that interrupts the thread of the view may find it in the middle of what
/// it writes.
#[test]
fn signals_are_for_other_threads_than_that_of_the_view() {
    let mut terminal = start("run");
    let threads = format!("/proc/{}/task", terminal.process());
    let threads = std::fs::read_dir(threads).unwrap();
    let statuses = threads.map(|thread| {
        let file = thread.unwrap().path().join("status");
        std::fs::read_to_string(file).unwrap()
    });
    let status = statuses
        .into_iter()
        .find(|status| status.starts_with("Name:\tnetanvil-view\n"))
        .unwrap();
    let blocked = status
        .lines()
        .find_map(|line| line.strip_prefix("SigBlk:\t"));
    let blocked = u64::from_str_radix(blocked.unwrap(), 16).unwrap();
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGTSTP, libc::SIGCONT] {
        assert_ne!(blocked & 1 << (signal - 1), 0, "{signal}: {blocked:x}");
    }
    terminal.signal(libc::SIGTERM);
    terminal.end();
}

/// Read nothing any more, until its buffer is full. That takes a few pictures.
fn stall(terminal: &mut Terminal) {
    terminal.is_stalled = true;
    for _ in 0..40 {
        terminal.send("\x0c");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_terminal_that_takes_more_again_gets_the_latest_picture() {
    let mut terminal = start("run");
    stall(&mut terminal);
    terminal.send("2");
    std::thread::sleep(Duration::from_millis(100));
    terminal.is_stalled = false;
    let is_complete = |screen: &Screen| {
        let text = screen.text();
        text.contains("Agents 12") && text.lines().count() == 24 && text.contains("? help")
    };
    terminal.wait_for("complete picture", is_complete);
    assert!(terminal.screen.unknown.is_empty(), "{:?}", terminal.screen);
    terminal.signal(libc::SIGTERM);
    terminal.end();
}

#[test]
fn the_test_goes_on_when_the_terminal_is_gone() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let errors = || File::options().append(true).open(file.path()).ok();
    // As with `nohup`. Otherwise, the program would end like any other.
    let ignores = r#"trap "" HUP; exec "$0" "$@""#;
    let mut command = command("run", &["sh", "-c", ignores]);
    let mut terminal = Terminal::run(&mut command, (80, 24), errors(), errors());
    terminal.wait_for_text("checkout-soak");
    terminal.hang_up();
    wait_for_text_in(&file, "event: Left");
    terminal.signal(libc::SIGTERM);
    assert_eq!(terminal.end().signal(), Some(libc::SIGTERM));
}

#[test]
fn it_says_why_there_is_no_view() {
    let run = |command: &mut Command| {
        let mut terminal = Terminal::run(command, (80, 24), None, None);
        assert!(terminal.end().success());
        assert!(terminal.is_restored());
        terminal.screen.normal()
    };
    let mut dumb = command("run", &[]);
    let text = run(dumb.env("TERM", "dumb"));
    assert!(
        text.contains("no view: this terminal cannot show it"),
        "{text}"
    );
    let text = run(command("run", &[]).env_remove("TERM"));
    assert!(text.contains("no view: TERM is not set"), "{text}");
    // Nobody could see it, and touching the terminal would stop the program.
    let background = r#"set -m; "$0" "$@" & wait; true"#;
    let text = run(&mut command("run", &["sh", "-c", background]));
    assert!(
        text.contains("no view: this runs in the background"),
        "{text}"
    );
    // A program without any terminal, as in a script that somebody else runs.
    let text = run(&mut command("run", &["setsid", "--wait"]));
    assert!(text.contains("no view: there is no terminal"), "{text}");
}

#[test]
fn colours_and_signs_are_those_that_the_terminal_has() {
    let colours = |screen: &Screen| screen.styles.iter().any(|n| (30..50).contains(n));
    for (name, value, has_colours, has_signs) in [
        ("LC_ALL", "C.UTF-8", true, true),
        ("NO_COLOR", "1", false, true),
        ("LC_ALL", "C", true, false),
        ("TERM", "linux", true, false),
    ] {
        let mut command = command("run", &[]);
        let mut terminal = Terminal::run(command.env(name, value), (80, 24), None, None);
        terminal.wait_for_text("? help");
        let screen = &terminal.screen;
        assert_eq!(colours(screen), has_colours, "{name}={value}");
        let text = screen.text();
        assert_eq!(!text.is_ascii(), has_signs, "{name}={value}\n{text}");
        terminal.signal(libc::SIGTERM);
        terminal.end();
    }
}
