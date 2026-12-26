//! Draws made-up tests into a buffer, and compares it with what is in `screens/`.
//!
//! After a change that is meant to be, `UPDATE_SCREENS=1 cargo test -p
//! netanvil-dashboard --test screens` writes these files again. Look at the
//! differences before you commit them.

mod made_up;

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use made_up::{MadeUp, TESTS};
use netanvil_dashboard::app::Screen;
use netanvil_dashboard::model::Place;
use netanvil_dashboard::{view, Action, App, Command, Key, Look};
use netanvil_proto::log::{Level, Line};
use netanvil_proto::watch::*;
use netanvil_types::{ControllerType, ServerSignal};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};

fn draw_with(app: &mut App, look: Look, width: u16, height: u16) -> Buffer {
    let area = Rect::new(0, 0, width, height);
    let mut buf = Buffer::empty(area);
    view::draw(app, look, area, &mut buf);
    buf
}

fn draw(app: &mut App, width: u16, height: u16) -> Buffer {
    draw_with(app, Look::default(), width, height)
}

fn text(buf: &Buffer) -> String {
    let rows = buf.content().chunks(buf.area.width.into());
    let rows = rows.map(|row| {
        let row: String = row.iter().map(|cell| cell.symbol()).collect();
        row.trim_end().to_string() + "\n"
    });
    rows.collect()
}

/// Compare the screen with the file of this name.
fn compare(name: &str, app: &mut App, width: u16, height: u16) {
    let drawn = text(&draw(app, width, height));
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/screens");
    let file = dir.join(format!("{name}.txt"));
    if std::env::var_os("UPDATE_SCREENS").is_some() {
        fs::create_dir_all(&dir).unwrap();
        fs::write(&file, &drawn).unwrap();
        return;
    }
    let expected = fs::read_to_string(&file).unwrap_or_default();
    if drawn != expected {
        let lines = drawn
            .lines()
            .zip(expected.lines().chain(std::iter::repeat("")));
        let first = lines.enumerate().find(|(_, (a, b))| a != b);
        panic!(
            "{} is not what is drawn. First difference: {first:#?}\n\n{drawn}",
            file.display()
        );
    }
}

/// The lines of the screen that start with one of these.
fn lines(app: &mut App, starts: &[&str]) -> String {
    let screen = text(&draw(app, 100, 30));
    let of_these = |line: &&str| starts.iter().any(|start| line.starts_with(start));
    let lines: Vec<_> = screen.lines().filter(of_these).collect();
    lines.join("\n")
}

fn keys(app: &mut App, keys: &str) {
    for key in keys.split_whitespace() {
        let key = match key {
            "enter" => Key::Enter,
            "esc" => Key::Esc,
            "down" => Key::Down,
            "left" => Key::Left,
            "space" => Key::Char(' '),
            key => Key::Char(key.chars().next().unwrap()),
        };
        assert_eq!(app.key(key), None);
    }
}

fn app(which: &str) -> App {
    MadeUp::at_its_point(which).1
}

#[test]
fn one_worker_in_trouble_from_the_cluster_to_its_log() {
    let mut app = app("worker");
    compare("worker_1_test", &mut app, 80, 24);
    keys(&mut app, "enter");
    compare("worker_2_thread", &mut app, 80, 24);
    keys(&mut app, "l");
    compare("worker_3_log", &mut app, 80, 24);
    keys(&mut app, "esc esc");
    compare("worker_4_agent", &mut app, 80, 24);
}

#[test]
fn the_readme_shows_what_is_drawn() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let read = |file: &str| fs::read_to_string(root.join(file)).unwrap();
    let drawing = format!("```text\n{}```\n", read("tests/screens/worker_1_test.txt"));
    let is_there = read("../../README.md").contains(&drawing);
    assert!(
        is_there,
        "copy tests/screens/worker_1_test.txt to README.md"
    );
}

#[test]
fn before_there_are_figures() {
    // Nothing at all, agents that get ready, and the first second.
    let mut test = MadeUp::new("start", Instant::now());
    compare("start_1_nothing", &mut test.app(0), 80, 24);
    for (seconds, name) in [(4, "start_2_ready"), (7, "start_3_begins")] {
        let mut test = MadeUp::new("start", Instant::now());
        compare(name, &mut test.app(seconds), 80, 24);
    }
}

#[test]
fn all_is_well() {
    compare("fine", &mut app("fine"), 80, 24);
}

/// Such numbers are those of the result, which does not count the warm-up.
#[test]
fn nothing_is_counted_during_the_warm_up() {
    let rejected = |phase| {
        let mut app = with("target", |now| {
            now.phase = phase;
            let failed = Failed {
                per_sec: 5_000.0,
                total: if phase == Phase::Warmup { 0 } else { 71 },
            };
            now.figures.failed = Some([(Kind::Rejected, failed)].into_iter().collect());
        });
        keys(&mut app, "4");
        let screen = text(&draw(&mut app, 80, 24));
        let row = screen.lines().find(|row| row.contains("rejected"));
        let row = row.unwrap().split_whitespace().map(String::from);
        assert!(screen.contains("in total: after warm-up"), "{screen}");
        row.skip_while(|word| word != "rejected").nth(3).unwrap()
    };
    assert_eq!(rejected(Phase::Warmup), "–");
    assert_eq!(rejected(Phase::Running), "71");
}

#[test]
fn a_target_that_gives_up() {
    let mut app = app("target");
    compare("target_1_test", &mut app, 80, 24);
    for (key, name) in [("3", "latency"), ("4", "failures"), ("5", "control")] {
        keys(&mut app, key);
        compare(&format!("target_{key}_{name}"), &mut app, 80, 24);
    }
}

#[test]
fn a_large_terminal_shows_more_at_once() {
    let mut agents = app("agents");
    compare("agents_1_test", &mut agents, 160, 50);
    let mut worker = app("worker");
    keys(&mut worker, "enter");
    compare("worker_2_thread_large", &mut worker, 160, 50);
}

#[test]
fn a_test_without_agents_begins_at_its_machine() {
    let mut app = app("machine");
    compare("machine_1_overview", &mut app, 80, 24);
    keys(&mut app, "2");
    compare("machine_2_threads", &mut app, 80, 24);
}

/// Requests that wait in the client for a connection are about neither side.
#[test]
fn too_few_connections_are_not_a_slow_target() {
    let [response, service] = [[2_810.0, 3_004.0, 3_071.0], [197.0, 208.0, 226.0]].map(|q| {
        let [p50, p90, p99] = q.map(Some);
        Quantiles { p50, p90, p99 }
    });
    let few = |figures: &mut Figures, agents: u64| {
        let per_sec = 4_000.0 * agents as f64;
        (figures.sent, figures.done) = (Some(per_sec), Some(per_sec));
        (figures.response, figures.service) = (response, service);
        figures.delays.as_mut().unwrap().connection = Some(2_600.0);
        // Each agent has 800 connections, and the target needs one for 200 ms.
        figures.in_flight = Some(12_000 * agents);
        figures.waiting = Some(11_200 * agents);
        figures.busy_connections = Some(800 * agents);
        figures.unanswered = Some(211.0 * agents as f64);
    };
    let mut app = with("fine", |now| {
        few(&mut now.figures, 12);
        for node in &mut now.nodes {
            few(&mut node.figures, 1);
        }
    });
    compare("connections_1_test", &mut app, 80, 24);
    keys(&mut app, "enter");
    compare("connections_3_latency", &mut app, 80, 24);
}

/// If nothing is answered and there are too few connections, most requests time out before
/// they have one. The target gets far fewer than it seems.
#[test]
fn the_load_is_not_ok_if_nobody_knows_what_was_sent() {
    let load = |sent: f64, timed_out: f64| {
        let mut app = with("target", |now| {
            now.nodes.truncate(1);
            now.control = None;
            let failed = Failed {
                per_sec: timed_out,
                total: 1_000,
            };
            let figures = [&mut now.figures, &mut now.nodes[0].figures];
            for figures in figures {
                (figures.asked, figures.sent) = (Some(20_000.0), Some(sent));
                figures.done = Some(sent);
                (figures.in_flight, figures.waiting) = (Some(4_000), Some(3_800));
                figures.failed = Some([(Kind::TimedOut, failed)].into_iter().collect());
            }
        });
        let screen = text(&draw(&mut app, 100, 24));
        let line = screen.lines().find(|line| line.starts_with(" Load"));
        line.expect("the load").to_string()
    };
    let expected =
        " Load     WAITS  at most 20,000 of 20,000 requests/s, 3,800 wait for a connection";
    assert_eq!(load(20_000.0, 20_000.0), expected);
    assert_eq!(
        load(10_000.0, 5_000.0),
        " Load     WAITS  at most 10,000 of 20,000 requests/s, 3,800 wait for a connection"
    );
    assert_eq!(
        load(20_000.0, 100.0),
        " Load     WAITS  20,000 of 20,000 requests/s, 3,800 wait for a connection"
    );
}

/// The client gives up requests that wait for a socket for too long, and also those that
/// have one but no answer, if others need it.
#[test]
fn a_target_does_not_get_what_waits_for_a_socket() {
    let first_lines = |given_up: f64| {
        let mut app = with("fine", |now| {
            now.nodes.truncate(1);
            now.control = None;
            let failed = Failed {
                per_sec: given_up,
                total: 1_000,
            };
            for figures in [&mut now.figures, &mut now.nodes[0].figures] {
                (figures.asked, figures.sent) = (Some(200.0), Some(200.0));
                (figures.done, figures.busy_connections) = (Some(200.0), None);
                (figures.in_flight, figures.waiting) = (Some(340), Some(290));
                figures.failed = Some([(Kind::FailedHere, failed)].into_iter().collect());
            }
        });
        app.model.about.needs = Needs::UdpSocket;
        lines(&mut app, &[" Load", " Target"])
    };
    assert_eq!(
        first_lines(150.0),
        " Load     WAITS  at most 200 of 200 requests/s, 290 wait for a socket\n \
         Target   ok     gets at most 200/s, p99 is 40 ms at the target, none fail"
    );
    assert_eq!(
        first_lines(0.0),
        " Load     WAITS  200 of 200 requests/s, 290 wait for a socket\n \
         Target   ok     gets 200/s, p99 is 40 ms at the target, none fail"
    );
}

/// How many requests wait for a stream of HTTP/2 is not known, and that they do makes the
/// target look slow.
#[test]
fn the_load_is_not_ok_if_requests_may_wait_for_a_stream() {
    let load = |p99: f64| {
        let mut app = with("fine", |now| {
            now.nodes.truncate(1);
            now.control = None;
            for figures in [&mut now.figures, &mut now.nodes[0].figures] {
                (figures.asked, figures.sent) = (Some(100.0), Some(100.0));
                (figures.done, figures.waiting) = (Some(100.0), None);
                figures.service.p99 = Some(p99);
            }
            if p99 > 5_000.0 {
                now.nodes[0].signals.target = vec![ServerSignal::SlowResponses];
            }
        });
        app.model.about.needs = Needs::Stream;
        lines(&mut app, &[" Load"])
    };
    assert_eq!(load(500.0), " Load     ok     100 of 100 requests/s");
    assert_eq!(
        load(6_000.0),
        " Load     ?      at most 100 of 100 requests/s, as some may wait unsent"
    );
}

/// If a test does not wait for answers, nobody knows how the target copes.
#[test]
fn a_target_that_does_not_answer_is_not_called_ok() {
    let mut app = with("fine", |now| {
        now.nodes.truncate(1);
        now.control = None;
        for figures in [&mut now.figures, &mut now.nodes[0].figures] {
            figures.failed = Some([].into_iter().collect());
        }
    });
    let target = |app: &mut App| lines(app, &[" Target"]);
    assert!(target(&mut app).starts_with(" Target   ok "));
    let latency = |app: &mut App| {
        app.go(Place::Test, Screen::Latency);
        let screen = text(&draw(app, 80, 24));
        app.go(Place::Test, Screen::Overview);
        screen
    };
    assert!(latency(&mut app).contains("█ target ░ late"));
    app.model.about.no_answers = true;
    assert_eq!(
        target(&mut app),
        " Target   ?      the test does not wait for answers"
    );
    let screen = latency(&mut app);
    assert!(!screen.contains("target"), "{screen}");
    assert!(screen.contains("█ from start ░ late"), "{screen}");
}

/// What waits for a connection when somebody pauses the test is sent as soon as there is one.
#[test]
fn a_pause_is_not_called_silent_while_something_is_sent() {
    let mut app = with("fine", |now| now.nodes.truncate(1));
    let mut first_lines = |sent: f64, waiting: u64| {
        let mut now = app.now().unwrap().clone();
        (now.interval, now.number, now.at) = (3.0, now.number + 1, now.at + 3.0);
        (now.held, now.control) = (Some(0.0), None);
        for figures in [&mut now.figures, &mut now.nodes[0].figures] {
            (figures.asked, figures.sent, figures.done) = (Some(0.0), Some(sent), Some(sent));
            (figures.in_flight, figures.waiting) = (Some(waiting + 5), Some(waiting));
            figures.busy_connections = (waiting > 0).then_some(5);
            figures.service.p99 = (sent > 0.0).then_some(4_000.0);
            figures.failed = Some([].into_iter().collect());
        }
        app.clock += Duration::from_secs(3);
        app.model.push(now, app.clock);
        lines(&mut app, &[" Load", " Target"])
    };
    let load = |lines: String| lines.lines().next().map(String::from);
    // They can be from before the pause.
    assert_eq!(
        load(first_lines(10.0, 230)).as_deref(),
        Some(" Load     ok     paused by hand")
    );
    assert_eq!(
        first_lines(10.0, 200),
        " Load     LATE   paused by hand, but 10/s that had to wait are still sent\n \
         Target   ok     gets 10/s, p99 is 4,000 ms at the target, none fail"
    );
    assert_eq!(
        first_lines(10.0, 0),
        " Load     LATE   paused by hand, but 10/s that had to wait are still sent\n \
         Target   ok     p99 is 4,000 ms at the target, none fail"
    );
    assert_eq!(
        load(first_lines(0.0, 0)).as_deref(),
        Some(" Load     ok     paused by hand: nothing is sent")
    );
}

/// With one agent, there is nobody to tell it from.
#[test]
fn a_single_agent_is_not_called_the_only_one() {
    let mut app = with("fine", |now| {
        now.nodes.truncate(1);
        now.nodes[0].figures.service.p99 = Some(6_000.0);
        now.nodes[0].signals.target = vec![ServerSignal::SlowResponses];
    });
    let screen = text(&draw(&mut app, 100, 30));
    let expected = " Target   SLOW   lg-01: p99 is 6,000 ms at the target";
    assert!(screen.contains(expected), "{screen}");
    keys(&mut app, "p");
    let question = text(&draw(&mut app, 100, 30));
    assert!(
        question.contains("The rate of the whole test goes to 0."),
        "{question}"
    );
}

/// Whoever watches a test on a leader stays until they leave, also after its end.
#[test]
fn a_test_that_is_over() {
    let mut app = app("agents");
    let (now, number) = (app.clock, app.latest().unwrap().number);
    app.end(
        "the test failed: 1 of 24 agents failed: lg-11 (10.0.0.11:9090)",
        now,
    );
    compare("over", &mut app, 80, 24);
    compare("over_tiny", &mut app, 39, 7);
    // Everything before is still there.
    keys(&mut app, "left");
    assert_eq!(app.now().unwrap().number, number);
    // It ends once.
    app.end("the test is completed", now);
    assert_eq!(app.latest().unwrap().number, number + 1);
}

/// It is not the test that is in trouble, so this is where the keys are.
#[test]
fn a_leader_that_does_not_answer() {
    let mut app = app("fine");
    app.fall_silent("No answer from the leader\x1b[2J: connection refused. Trying again.");
    compare("silent", &mut app, 80, 24);
    let last = |app: &mut App, width, height| {
        let screen = text(&draw(app, width, height));
        screen.lines().last().unwrap().to_string()
    };
    assert!(last(&mut app, 40, 8).ends_with("? help  q leave"));
    assert!(text(&draw(&mut app, 30, 4)).starts_with("No answer from the leader"));
    // An answer to a key, and what is typed, come first.
    keys(&mut app, "r");
    assert!(last(&mut app, 80, 24).contains("Nobody holds the rate"));
    keys(&mut app, "/ l g");
    assert!(last(&mut app, 80, 24).contains("lg▏"));
}

/// Nothing is fine that nobody knows, and the clock does not go on by itself.
#[test]
fn figures_that_are_too_old() {
    for which in ["fine", "worker"] {
        let mut app = app(which);
        let is_fine = |app: &mut App| {
            let screen = text(&draw(app, 80, 24));
            let is_known = screen.contains(" RUNNING ") && screen.contains(" Load     ok ");
            assert_eq!(is_known, !screen.contains(" NO NEWS "), "{screen}");
            is_known
        };
        app.fall_silent("No answer from the leader: it says nothing for 5 s. Trying again.");
        app.clock += Duration::from_secs(3);
        assert!(is_fine(&mut app));
        app.clock += Duration::from_secs(10);
        assert!(!is_fine(&mut app));
        compare(&format!("old_1_{which}"), &mut app, 80, 24);
        let tiny = text(&draw(&mut app, 60, 4));
        assert!(tiny.contains("No answer from the leader"), "{tiny}");
        // It is so on the other screens as well.
        let list = |app: &mut App, place, title: &str| {
            app.go(place, Screen::Members);
            let screen = text(&draw(app, 80, 24));
            assert!(
                screen.contains(title) && !screen.contains(" ok "),
                "{screen}"
            );
        };
        list(&mut app, Place::Test, "─ Agents 14 s ago 12 ─");
        let agent = Place::Node("lg-03".into());
        list(&mut app, agent, "─ Threads 14 s ago ");
        let thread = Place::Thread("lg-03".into(), Role::Worker(1));
        app.go(thread, Screen::Overview);
        let screen = text(&draw(&mut app, 80, 24));
        let expected = "?      14 s ago it kept up. There is no news since.";
        assert!(screen.contains(expected), "{screen}");
        // How it was is known.
        app.go(Place::Test, Screen::Overview);
        app.back = Some(app.latest().unwrap().number);
        let screen = text(&draw(&mut app, 80, 24));
        assert!(
            screen.contains(" Load     ok ") && !screen.contains("NO NEWS"),
            "{screen}"
        );
    }
}

/// With agents, one that does not answer takes the leader up to two seconds, and the
/// figures of the others are older then.
#[test]
fn a_leader_that_waits_for_an_agent_has_news() {
    for (which, longest) in [("fine", 6.0), ("machine", 4.0)] {
        let mut app = with(which, |now| (now.interval, now.lag) = (1.0, 0.0));
        let begin = app.clock;
        for (age, is_known) in [(longest - 0.5, true), (longest + 0.5, false)] {
            app.clock = begin + Duration::from_secs_f64(age);
            let screen = text(&draw(&mut app, 80, 24));
            assert_eq!(screen.contains(" NO NEWS "), !is_known, "{which}: {screen}");
        }
    }
}

/// While it gets ready, and at its end, there is not always something new.
#[test]
fn silence_is_only_strange_if_there_should_be_news() {
    for (which, seconds, is_ended) in [("start", 2, false), ("fine", 5, true)] {
        let mut test = MadeUp::new(which, Instant::now());
        let mut app = test.app(seconds);
        if is_ended {
            test.apply(Command::Stop);
            test.step(&mut app);
        }
        app.clock += Duration::from_secs(60);
        let shows = |app: &mut App| text(&draw(app, 80, 24)).contains(" NO NEWS ");
        assert!(!shows(&mut app), "{which}");
        app.fall_silent("No answer from the leader.");
        assert!(shows(&mut app), "{which}");
    }
}

#[test]
fn an_agent_without_news() {
    let mut test = MadeUp::new("agents", Instant::now());
    let mut app = test.app(206);
    compare("no_news_1_test", &mut app, 80, 24);
    app.go(Place::Node("lg-11".into()), Screen::Overview);
    compare("no_news_2_agent", &mut app, 80, 24);
    // As soon as it is lost, the others do its work, and the log does not say that it was
    // well in between.
    (0..14).for_each(|_| test.step(&mut app));
    compare("no_news_3_lost", &mut app, 80, 24);
    let log = app.model.log.iter().filter(|line| line.noticed.is_some());
    let log = log.filter(|line| line.node.as_deref() == Some("lg-11"));
    let log: Vec<_> = log.map(|line| (line.at, line.text.as_str())).collect();
    let expected = [(205.0, "no news for 1 s"), (215.0, "no answer for 11 s")];
    assert_eq!(log, expected);
}

#[test]
fn looking_back() {
    let mut app = app("worker");
    keys(&mut app, "b");
    compare("back_1_to_the_beginning", &mut app, 80, 24);
}

/// What nobody knows is not called fine.
#[test]
fn threads_of_long_ago() {
    let mut app = app("fine");
    let number = app.model.history[10].now.number;
    let (agent, thread) = (
        Place::Node("lg-03".into()),
        Place::Thread("lg-03".into(), Role::Worker(2)),
    );
    let shows = |app: &mut App, place: &Place, what: &str| {
        app.go(place.clone(), Screen::Members);
        app.back = Some(number);
        let screen = text(&draw(app, 80, 24));
        assert!(screen.contains(what), "{screen}");
        screen
    };
    shows(&mut app, &thread, "It had no trouble.");
    shows(&mut app, &agent, "only threads in trouble are kept.");
    // Nobody looked at them then, or too many were in trouble to keep them.
    for node in &mut app.model.history.iter_mut().nth(10).unwrap().now.nodes {
        node.busy.fill(None);
    }
    shows(
        &mut app,
        &thread,
        "Nothing is known about it from this time.",
    );
    let screen = shows(&mut app, &agent, "nothing is known about them");
    assert!(!screen.contains("only threads in trouble"), "{screen}");
}

#[test]
fn questions_and_help() {
    // Whoever goes on after a pause knows with what.
    let of_all = "The rate of the whole test (all 12 agents)";
    for (which, begin, expected) in [
        ("fine", "p y", "is again what the test asks for."),
        (
            "target",
            "p y",
            "goes on from 70,409/s, as before the pause.",
        ),
        (
            "fine",
            "h 7 0 0 enter p y",
            "is held at 700/s again, as before the pause.",
        ),
    ] {
        let (mut test, mut app) = MadeUp::at_its_point(which);
        for key in begin.split(' ') {
            app.clock += Duration::from_millis(400);
            let key = match key {
                "enter" => Key::Enter,
                key => Key::Char(key.chars().next().unwrap()),
            };
            if let Some(Action::Tell(commands)) = app.key(key) {
                commands.into_iter().for_each(|command| test.apply(command));
            }
        }
        test.step(&mut app);
        keys(&mut app, "p");
        let screen = text(&draw(&mut app, 80, 24));
        let within = screen.lines().filter_map(|line| line.split('│').nth(1));
        let within: Vec<_> = within.map(str::trim).collect();
        let expected = format!("{of_all} {expected}");
        assert!(within.join(" ").contains(&expected), "{screen}");
    }
    let mut app = app("worker");
    keys(&mut app, "s");
    compare("question", &mut app, 80, 24);
    keys(&mut app, "?");
    app.clock += Duration::from_secs(1);
    keys(&mut app, "n ?");
    compare("help", &mut app, 80, 24);
}

/// Everything that the help names has an entry in the manual page, too.
#[test]
fn the_manual_page_knows_what_the_help_knows() {
    let page = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../man/netanvil-dashboard.7.scd"
    );
    let page = fs::read_to_string(page).unwrap();
    let entries: Vec<_> = page.lines().filter(|line| line.starts_with('*')).collect();
    let mut app = app("worker");
    keys(&mut app, "?");
    let help = text(&draw(&mut app, 80, 30));
    let mut rows = help.lines();
    let top = rows.find(|row| row.contains("╭ Help")).unwrap();
    let left = top.chars().position(|c| c == '╭');
    let lines = rows.map_while(|row| {
        let is_inside = row.chars().position(|c| c == '│') == left;
        is_inside.then(|| row.split('│').nth(1).unwrap())
    });
    let mut found = 0;
    for line in lines {
        let (names, _) = line.trim().split_once("  ").unwrap();
        // The first and the last of the screens are enough.
        for name in names.split([' ', ',']).filter(|name| !name.is_empty()) {
            let name = match name {
                "to" | "░" | "▒" => continue,
                "↑" => "Up",
                "↓" => "Down",
                "←" => "Left",
                "→" => "Right",
                name => name,
            };
            let entry = format!("*{name}*");
            assert!(
                entries.iter().any(|e| e.contains(&entry)),
                "no entry for {name}"
            );
            found += 1;
        }
    }
    assert!(found > 30, "{help}");
}

/// No panic, and nothing outside of the screen, whatever the size.
#[test]
fn every_size_works() {
    let sizes = [
        (1, 1),
        (10, 3),
        (39, 7),
        (40, 8),
        (41, 14),
        (60, 12),
        (75, 40),
        (76, 13),
        (80, 24),
        (119, 60),
        (120, 30),
        (300, 9),
        (500, 200),
    ];
    for (which, ..) in TESTS {
        let mut app = app(which);
        for path in ["", "enter", "enter enter"] {
            let mut app = App::new(app.model.about.clone(), app.clock);
            let mut test = MadeUp::new(which, app.clock);
            (0..40).for_each(|_| test.step(&mut app));
            keys(&mut app, path);
            for screen in ["1", "2", "3", "4", "5", "6"] {
                keys(&mut app, screen);
                for (width, height) in sizes {
                    draw(&mut app, width, height);
                }
            }
        }
        for (width, height) in sizes {
            draw(&mut app, width, height);
        }
    }
    let line = text(&draw(&mut app("worker"), 30, 3));
    assert!(line.starts_with("LATE 99.7k/s p99 "), "{line}");
}

/// The keys work there as well, so whoever presses one has to see what it asks.
#[test]
fn a_tiny_terminal_has_questions_too() {
    let mut app = app("worker");
    let line = |app: &mut App| {
        let line = text(&draw(app, 39, 20));
        assert_eq!(line.trim_end().lines().count(), 1, "{line}");
        line.trim_end().to_string()
    };
    for (key, question) in [
        ("p", "Pause? y/n"),
        ("s", "Stop? y/n"),
        ("S", "Stop at once? y/n"),
        ("h 1 2", "Hold at 12_/s"),
        ("h 1 x", "No rate: 1x_"),
    ] {
        keys(&mut app, key);
        assert_eq!(line(&mut app), question);
        // Longer than it takes to read it, and not until the figures are old.
        app.clock += Duration::from_millis(400);
        keys(&mut app, "esc");
    }
    keys(&mut app, "r");
    assert!(line(&mut app).starts_with("Nobody holds the rate"));
    keys(&mut app, "?");
    assert_eq!(line(&mut app), "Help needs 40 columns and 8 lines");
    keys(&mut app, "esc / l g");
    assert_eq!(line(&mut app), "/ lg▏");
    app.paste("-1234567890-1234567890-1234567890-1234567890");
    assert_eq!(line(&mut app), "/ 890-1234567890-1234567890-1234567890▏");
    keys(&mut app, "esc esc");
    app.model.set_control(None, Some(0.0));
    assert!(line(&mut app).starts_with("PAUSED LATE 99.7k/s"));
    let number = app.latest().unwrap().number;
    let snapshot = |more, phase| Snapshot {
        number: number + more,
        phase,
        // Somebody can stop a test that they have paused.
        held: Some(0.0),
        ..Default::default()
    };
    app.model.push(snapshot(1, Phase::Draining), app.clock);
    assert_eq!(line(&mut app), "STOPPING");
    let mut nothing = App::new(About::default(), app.clock);
    assert_eq!(line(&mut nothing), "STARTING");
}

#[test]
fn everything_important_is_there_in_a_small_terminal() {
    compare("small_40x8", &mut app("agents"), 40, 8);
    compare("small_60x16", &mut app("agents"), 60, 16);
}

fn with(which: &str, change: impl Fn(&mut Snapshot)) -> App {
    let app = app(which);
    let mut now = app.model.history.back().unwrap().now.clone();
    now.number += 1;
    now.at += 1.0;
    change(&mut now);
    let mut app = app;
    let arrived = app.clock + Duration::from_millis(100);
    app.model.push(now, arrived);
    app.clock = arrived;
    app
}

/// Of many thousands of steps, a snapshot only has those near the current one, and which
/// one that is does not follow from the time: somebody can have jumped to it.
#[test]
fn a_long_plan_shows_where_it_is() {
    let of = |plan: Plan| {
        let mut app = with("fine", |now| {
            now.control = Some(Control {
                kind: ControllerType::Step,
                wants: 1_500.0,
                before_pause: None,
                least: None,
                most: None,
                is_exploring: false,
                limits: Vec::new(),
                other_limits: 0,
                held_back_by: None,
                no_increase_for: None,
                plan: Some(plan.clone()),
            });
        });
        keys(&mut app, "5");
        app
    };
    let near = (43_150..43_250).map(|n| (Some(n as f64), 1_000.0 + (n % 10) as f64 * 100.0));
    let mut app = of(Plan {
        count: 86_400,
        current: 43_205,
        most: 2_000.0,
        first: 43_150,
        near: near.collect(),
    });
    compare("plan_1_near", &mut app, 80, 24);
    // All of a short one, after somebody has jumped to its second step.
    let steps = vec![(None, 500.0), (Some(190.0), 1_500.0), (Some(250.0), 0.0)];
    let mut app = of(Plan {
        count: 3,
        current: 1,
        most: 1_500.0,
        first: 0,
        near: steps,
    });
    compare("plan_2_jumped", &mut app, 80, 24);
}

/// Somebody looks for what holds the rate back, and not for what there is room for.
#[test]
fn many_limits_do_not_hide_the_one_that_matters() {
    let shows = |count: usize, others: usize, holder: Option<usize>, height: u16| {
        let limit = |n: usize| Limit {
            name: format!("limit-{n:02}"),
            metric: String::new(),
            unit: "ms".into(),
            now: Some(n as f64),
            allowed: Some(100.0),
            is_goal: false,
            is_lowest: false,
        };
        let mut app = with("fine", |now| {
            now.control = Some(Control {
                kind: ControllerType::Arbiter,
                wants: 100.0,
                before_pause: None,
                least: Some(20.0),
                most: Some(1000.0),
                is_exploring: false,
                limits: (0..count).map(limit).collect(),
                other_limits: others as u64,
                held_back_by: holder.map(|n| format!("limit-{n:02}")),
                no_increase_for: None,
                plan: None,
            });
        });
        keys(&mut app, "5");
        let screen = text(&draw(&mut app, 80, height));
        let shown = screen.lines().filter(|line| line.contains(" limit-"));
        let of = |line: &str| {
            line[line.find("limit-").unwrap() + 6..][..2]
                .parse()
                .unwrap()
        };
        let shown: Vec<usize> = shown.map(of).collect();
        let held = screen.lines().find(|line| line.contains("holds it back"));
        assert_eq!(held.map(of), holder, "{screen}");
        let more = screen
            .lines()
            .find(|line| line.contains(" more, which do not"));
        let more = more.map(|line| line.split_whitespace().nth(1).unwrap().to_string());
        let left_out = count + others - shown.len();
        let expected = (left_out > 0).then(|| left_out.to_string());
        assert_eq!(more, expected, "{screen}");
        // What the controller does now is there, too.
        assert!(
            screen.contains("The rate") || screen.contains("There is room"),
            "{screen}"
        );
        shown
    };
    assert_eq!(shows(3, 0, Some(2), 24), [0, 1, 2]);
    let all = shows(20, 0, Some(1), 60);
    assert_eq!(all.len(), 20);
    let first = shows(20, 0, None, 24);
    assert!(first.len() > 2 && first[0] == 0, "{first:?}");
    let around = shows(20, 0, Some(15), 24);
    assert!(around.len() > 2 && around.ends_with(&[15]), "{around:?}");
    assert_eq!(shows(20, 700, Some(19), 60).len(), 20);
}

/// Nobody has to guess what was understood.
#[test]
fn the_question_for_a_rate_says_what_it_takes() {
    let mut app = app("fine");
    let mut says = |typed: &str| {
        keys(&mut app, typed);
        let screen = text(&draw(&mut app, 80, 24));
        keys(&mut app, "esc");
        let line = screen.split('│').find(|part| part.contains("Esc no"));
        line.expect("the last line").trim().to_string()
    };
    assert_eq!(says("h"), "▏/s     Enter holds it   Esc no");
    assert_eq!(says("h 1 , 5 0 0"), "1,500▏/s     Enter holds it   Esc no");
    let meant = "1.5k▏ = 1,500/s     Enter holds it   Esc no";
    assert_eq!(says("h 1 . 5 k"), meant);
    let refused = "1,5▏  is not a rate like 1500 or 1.5k   Esc no";
    assert_eq!(says("h 1 , 5"), refused);
}

/// One request in a few seconds is a test as well.
#[test]
fn a_low_rate_is_not_none() {
    let mut app = with("fine", |now| {
        let few = |figures: &mut Figures| {
            figures.asked = Some(0.4);
            (figures.sent, figures.done) = (Some(1.0 / 3.0), Some(1.0 / 3.0));
        };
        few(&mut now.figures);
        now.nodes.iter_mut().for_each(|node| few(&mut node.figures));
    });
    let screen = text(&draw(&mut app, 100, 30));
    assert!(screen.contains("0.33 of 0.4 requests/s"), "{screen}");
    app.model.set_control(None, Some(0.5));
    let screen = text(&draw(&mut app, 100, 30));
    assert!(screen.contains("HELD at 0.5/s"), "{screen}");
}

/// After a time without this client, it sends all at once that was due meanwhile. That
/// is not the load that somebody asked for.
#[test]
fn more_than_was_asked_for_is_not_ok() {
    let falls = |before: f64, asked, sent| {
        let mut app = with("fine", |now| {
            (now.figures.asked, now.figures.sent) = (Some(before), Some(before));
        });
        let mut now = app.now().unwrap().clone();
        now.number += 1;
        now.at += 1.0;
        (now.figures.asked, now.figures.sent) = (Some(asked), Some(sent));
        app.clock += Duration::from_secs(1);
        app.model.push(now, app.clock);
        let screen = text(&draw(&mut app, 100, 30));
        let line = screen.lines().find(|line| line.starts_with(" Load"));
        line.expect("the load").trim_end().to_string()
    };
    let load = |asked, sent| falls(asked, asked, sent);
    let late = " Load     LATE   804 of 200 requests/s, to make up for lost time";
    assert_eq!(load(200.0, 804.0), late);
    // That can be chance, or a few milliseconds.
    assert_eq!(load(5.0, 9.0), " Load     ok     9 of 5 requests/s");
    let few = " Load     ok     20,400 of 20,000 requests/s";
    assert_eq!(load(20_000.0, 20_400.0), few);
    // Somebody has paused the test, and some are from right before that.
    let paused = " Load     ok     8 of 2.8 requests/s";
    assert_eq!(falls(100.0, 2.8, 8.0), paused);
    assert!(falls(100.0, 2.8, 90.0).contains(" LATE "));
}

/// The part of an agent that is not known is not left out as if it was not there, and
/// whatever is too little without it is still that.
#[test]
fn the_load_has_no_silent_gaps() {
    let load = |states: &[(State, Option<f64>, Option<f64>)], asked: Option<f64>| {
        let mut test = MadeUp::new("fine", Instant::now());
        let mut app = test.app(20);
        let nodes = states.iter().zip(["lg-01", "lg-02", "lg-03"]);
        let nodes = nodes.map(|(&(state, asked, sent), name)| Node {
            name: name.into(),
            state,
            figures: Figures {
                asked,
                sent,
                done: sent,
                ..Default::default()
            },
            ..Default::default()
        });
        let nodes: Vec<_> = nodes.collect();
        let told = nodes.iter().filter_map(|node| node.figures.sent);
        let is_known = !states.iter().any(|(state, _, sent)| {
            let is_running = *state == State::Running;
            is_running && sent.is_none()
        });
        let sent = Some(told.sum()).filter(|sent| *sent > 0.0 && is_known);
        let latest = app.latest().unwrap();
        let now = Snapshot {
            number: latest.number + 1,
            figures: Figures {
                asked,
                sent,
                done: sent,
                ..Default::default()
            },
            nodes,
            ..latest.clone()
        };
        app.model.push(now, app.clock);
        let screen = text(&draw(&mut app, 100, 30));
        let line = screen.lines().find(|line| line.starts_with(" Load"));
        line.expect("the load").to_string()
    };
    let (well, slow) = (
        (State::Running, Some(100.0), Some(100.0)),
        (State::Running, Some(100.0), Some(50.0)),
    );
    let silent = (State::Silent, Some(100.0), None);
    let new = (State::Running, None, None);
    for (states, asked, expected) in [
        (
            &[well, well, well][..],
            Some(300.0),
            "ok     300 of 300 requests/s",
        ),
        (
            &[well, well, new],
            None,
            "?      known of only 2 of 3 agents",
        ),
        (&[new, new, new], None, "?      no figures yet"),
        (
            &[silent, silent, silent],
            None,
            "?      no news of any agent",
        ),
        (
            &[well, well, silent],
            Some(300.0),
            "?      200 of 300 requests/s, and no news of lg-03",
        ),
        (
            &[well, silent, silent],
            Some(300.0),
            "?      100 of 300 requests/s, and no news of 2 agents",
        ),
        (
            &[slow, slow, silent],
            Some(300.0),
            "LOW    100 of 300 requests/s, 33%, and no news of lg-03",
        ),
        (
            &[well, well, well],
            None,
            "?      300 requests/s, of an unknown number",
        ),
    ] {
        assert_eq!(load(states, asked), format!(" Load     {expected}"));
    }
}

/// The first interval of a test began before anybody looked at its threads.
#[test]
fn what_was_not_measured_is_not_called_a_mystery() {
    let advice = |is_measured: bool| {
        let mut app = with("worker", |now| {
            let threads = now.nodes.iter_mut().flat_map(|node| &mut node.threads);
            for thread in threads.filter(|thread| thread.cause.is_some()) {
                thread.cause = Some(Cause::Unclear);
                if !is_measured {
                    (thread.time, thread.others) = (None, None);
                }
            }
        });
        keys(&mut app, "enter");
        let screen = text(&draw(&mut app, 200, 40));
        let line = screen
            .lines()
            .find(|line| line.contains("reason is not known"));
        line.expect("the reason").to_string()
    };
    assert!(advice(true).contains("Neither its own work nor other"));
    let unknown = advice(false);
    assert!(unknown.contains("was not measured"), "{unknown}");
}

/// The controller waits before it acts, so the view says what it has done, and does not
/// promise what it only may do.
#[test]
fn what_the_controller_does_is_what_it_has_done() {
    let says = |limit: Limit, wants: [f64; 2], change: &dyn Fn(&mut Control)| {
        let mut app = with("fine", |now| {
            now.control = Some(Control {
                kind: ControllerType::Arbiter,
                wants: wants[0],
                before_pause: None,
                least: Some(20.0),
                most: Some(1000.0),
                is_exploring: false,
                limits: vec![limit.clone()],
                other_limits: 0,
                held_back_by: Some("latency".into()),
                no_increase_for: None,
                plan: None,
            });
        });
        let mut now = app.now().unwrap().clone();
        now.number += 1;
        now.at += 1.0;
        let control = now.control.as_mut().unwrap();
        control.wants = wants[1];
        change(control);
        app.clock += Duration::from_secs(1);
        app.model.push(now, app.clock);
        let overview = text(&draw(&mut app, 100, 30));
        let load = overview.lines().find(|line| line.starts_with(" Load "));
        let rises = load.expect("the load").contains(", and rising");
        let held_back = app.now().unwrap().control.clone().unwrap().held_back_by;
        let expected = wants[1] > wants[0] && held_back.is_none();
        assert_eq!(rises, expected, "{overview}");
        keys(&mut app, "5");
        let screen = text(&draw(&mut app, 100, 30));
        let rest = screen
            .lines()
            .skip_while(|line| !line.contains(" latency "));
        let said: Vec<_> = rest.skip(2).take(2).map(|l| l.trim().to_string()).collect();
        said.join(" ").trim().to_string()
    };
    let latency = Limit {
        name: "latency".into(),
        metric: "p99 response time".into(),
        unit: "ms".into(),
        now: Some(52.0),
        allowed: Some(50.0),
        is_goal: false,
        is_lowest: false,
    };
    let same = |_: &mut Control| ();
    let over = says(latency.clone(), [133.1, 133.1], &same);
    assert_eq!(
        over,
        "That is more than allowed. If it lasts, the rate falls."
    );
    let waits = |control: &mut Control| control.no_increase_for = Some(6.0);
    let fell = says(latency.clone(), [133.1, 119.8], &waits);
    let expected = "It has lowered the rate from 133 to 120/s. That is more than allowed. If it \
                    lasts, the rate falls again.";
    assert_eq!(fell, expected);
    let lowest = says(latency.clone(), [20.0, 20.0], &same);
    let expected = "That is more than allowed. The rate cannot get any lower.";
    assert_eq!(lowest, expected);

    let fine = Limit {
        now: Some(20.0),
        ..latency.clone()
    };
    let waiting = says(fine.clone(), [119.8, 119.8], &waits);
    let expected = "No increase for another 6 s, to see what the last change does.";
    assert_eq!(waiting, expected);
    let free = |control: &mut Control| control.held_back_by = None;
    let rose = says(fine.clone(), [119.8, 131.8], &free);
    let expected = "It has raised the rate from 120 to 132/s. There is room under every limit.";
    assert_eq!(rose, expected);
    // Nobody can see a difference between these two.
    let as_good_as = says(fine.clone(), [119.8, 120.2], &free);
    assert_eq!(as_good_as, "There is room under every limit.");
    // It does not stop as soon as a limit is near.
    let slows = says(fine.clone(), [151.0, 154.0], &same);
    let expected = "It has raised the rate from 151 to 154/s. The closer it gets to that limit, \
                    the slower it rises.";
    assert_eq!(slows, expected);
    let stays = says(fine.clone(), [154.0, 154.0], &same);
    let expected = "The rate rises again when there is more room under that limit.";
    assert_eq!(stays, expected);
    let silent = |control: &mut Control| {
        control.held_back_by = Some("no request is answered".into());
    };
    let unanswered = says(fine, [119.8, 119.8], &silent);
    let expected = "No request is answered. If it lasts, the rate falls.";
    assert_eq!(unanswered, expected);

    // Twice as much as has to be free.
    let idle = Limit {
        now: Some(40.0),
        allowed: Some(20.0),
        unit: String::new(),
        is_lowest: true,
        ..latency
    };
    let enough = says(idle.clone(), [100.0, 100.0], &free);
    assert_eq!(enough, "There is room under every limit.");
    let mut app = with("fine", |now| {
        now.control.as_mut().unwrap().kind = ControllerType::Arbiter;
        now.control.as_mut().unwrap().limits = vec![idle.clone()];
    });
    keys(&mut app, "5");
    let screen = text(&draw(&mut app, 100, 30));
    let row = screen.lines().find(|line| line.contains(" latency "));
    let row: Vec<_> = row.unwrap().split_whitespace().collect();
    assert_eq!(row[1..4], ["40", "from", "20"]);
    assert_eq!(row.last(), Some(&"50%"));
}

/// The kernel took that time, so the worker could not have used it.
#[test]
fn the_time_of_interrupts_is_not_free() {
    let mut app = with("worker", |now| {
        for thread in now.nodes.iter_mut().flat_map(|node| &mut node.threads) {
            thread.time = Some(Time {
                works: 0.9,
                waits: 0.01,
            });
            let others = thread.others.as_mut().unwrap();
            (others.interrupts, others.stolen) = (0.05, 0.02);
        }
    });
    keys(&mut app, "enter");
    let screen = text(&draw(&mut app, 80, 24));
    let free = screen.lines().find(|line| line.starts_with(" free "));
    let free = free.expect("the free time").split_whitespace().nth(1);
    assert_eq!(free, Some("2.0%"), "{screen}");
}

/// The rate before was that of whoever held it, and not that of the controller.
#[test]
fn what_somebody_did_is_not_told_of_the_controller() {
    let mut app = with("fine", |now| {
        now.held = Some(50.0);
        let control = now.control.as_mut().unwrap();
        (control.kind, control.wants) = (ControllerType::Arbiter, 50.0);
        control.held_back_by = None;
    });
    let mut push = |held, wants| {
        let mut now = app.latest().unwrap().clone();
        (now.number, now.at) = (now.number + 1, now.at + 1.0);
        now.held = held;
        now.control.as_mut().unwrap().wants = wants;
        app.clock += Duration::from_secs(1);
        app.model.push(now, app.clock);
        keys(&mut app, "5");
        let screen = text(&draw(&mut app, 100, 30));
        screen.contains("It has raised the rate")
    };
    assert!(!push(None, 80.0), "that is where it went on");
    assert!(push(None, 90.0));
}

/// What a test does not take any more is not offered.
#[test]
fn a_test_that_stops_offers_no_keys_for_its_rate() {
    for kind in [ControllerType::Static, ControllerType::Arbiter] {
        let screen = |phase, held| {
            let mut app = with("fine", |now| {
                (now.phase, now.held) = (phase, held);
                now.control.as_mut().unwrap().kind = kind;
            });
            keys(&mut app, "5");
            text(&draw(&mut app, 100, 30))
        };
        let offers = |phase, held, what| screen(phase, held).contains(what);
        let holds = "h holds it at another rate, p pauses the test.";
        let releases = "r releases it.";
        let is_static = kind == ControllerType::Static;
        assert_eq!(offers(Phase::Running, None, holds), is_static);
        assert!(!offers(Phase::Draining, None, holds));
        assert!(offers(Phase::Running, Some(0.0), releases));
        assert!(!offers(Phase::Draining, Some(0.0), releases));
        // It is still worth knowing why nothing was sent.
        assert!(offers(Phase::Draining, Some(0.0), "The test is paused"));
    }
}

/// A target that takes requests and does not answer them has not done them. The chart
/// shows that at once.
#[test]
fn what_is_not_answered_is_not_done() {
    let mut app = with("fine", |now| {
        let silent = |figures: &mut Figures| {
            figures.sent = figures.asked;
            figures.done = Some(0.0);
        };
        silent(&mut now.figures);
        now.nodes
            .iter_mut()
            .for_each(|node| silent(&mut node.figures));
    });
    let screen = text(&draw(&mut app, 80, 24));
    let agent = screen.lines().find(|line| line.contains(" lg-01 "));
    let agent: Vec<_> = agent.expect("an agent").split_whitespace().collect();
    assert_eq!(agent[1..5], ["lg-01", "ok", "8,333", "0%"], "{screen}");
    let target = " Target   ?      nothing was answered in the last interval\n";
    assert!(screen.contains(target), "{screen}");
    // Here, the chart is alone.
    keys(&mut app, "5");
    let screen = text(&draw(&mut app, 80, 24));
    assert!(screen.contains("█ done ░ not done"), "{screen}");
    let chart = screen.lines().filter(|line| line.contains('┤'));
    let last: Vec<_> = chart.filter_map(|line| line.chars().nth(79)).collect();
    assert!(last.contains(&'░') && !last.contains(&'█'), "{screen}");
}

#[test]
fn very_large_numbers_do_not_break_the_columns() {
    let mut app = with("worker", |now| {
        let huge = |figures: &mut Figures| {
            figures.asked = Some(9.876e14);
            figures.sent = Some(1e300);
            figures.done = Some(9.7e14);
            figures.response.p99 = Some(1.23e14);
            figures.in_flight = Some(u64::MAX);
            let failed = Failed {
                per_sec: 1.9e14,
                total: u64::MAX,
            };
            figures.failed = Some(Kind::ALL.map(|kind| (kind, failed)).into_iter().collect());
        };
        huge(&mut now.figures);
        now.held = Some(9.99e14);
        for node in &mut now.nodes {
            huge(&mut node.figures);
            node.threads.iter_mut().for_each(|t| huge(&mut t.figures));
        }
    });
    compare("huge_1_test", &mut app, 80, 24);
    keys(&mut app, "4");
    compare("huge_2_failures", &mut app, 80, 24);
}

/// What agents, targets and plugins say can contain anything.
#[test]
fn hostile_text_stays_text() {
    let hostile = "\x1b[2J\x1b]0;x\x07\r\nroot# \u{202e}\u{9b}31m";
    let mut app = with("worker", |now| {
        now.nodes[1].name = hostile.into();
        now.nodes[2].name = "北京".repeat(300);
        now.nodes[3].name = "e\u{301}\u{200d}\u{200b}".repeat(9);
        now.nodes[4].name = String::new();
        now.nodes[5].state = State::Failed;
        now.nodes[5].error = Some(hostile.repeat(3));
        let others = now.nodes[6].threads[4].others.as_mut().unwrap();
        others.users[0].name = hostile.into();
        now.nodes[6].threads[4].cpus = Some(hostile.into());
        now.control.as_mut().unwrap().held_back_by = Some(hostile.into());
    });
    let mut about = app.model.about.clone();
    about.name = hostile.into();
    app.model.describe(about);
    let line = |node: Option<&str>| Line {
        number: 1,
        age_ms: u64::MAX,
        level: Level::Error,
        node: node.map(Into::into),
        thread: None,
        text: hostile.repeat(2),
    };
    app.model.write(line(Some(hostile)), app.clock);
    app.model.write(line(None), app.clock);
    let mut seen = String::new();
    for screen in ["1", "2", "3", "4", "5", "6"] {
        keys(&mut app, screen);
        for (width, height) in [(80, 24), (160, 50), (200, 200)] {
            seen += &text(&draw(&mut app, width, height));
        }
    }
    let odd = |c: char| c != '\n' && (c.is_control() || c == '\u{202e}');
    assert!(!seen.contains(odd), "{seen:?}");
    // It is shown, so that somebody can see what it is.
    assert!(
        seen.contains("\\u{1b}[2J\\u{1b}]0;x\\u{7}\\r\\nroot#"),
        "{seen}"
    );
    // The second cell of a wide sign is empty.
    assert!(seen.contains("北 京 北 京"), "{seen}");
}

/// One name would look as if the others had no trouble, or as if it was always the same.
#[test]
fn a_line_about_several_agents_does_not_name_one_of_them() {
    let mut app = app("fine");
    let mut say = |text: &str| {
        let line = Line {
            number: 1,
            age_ms: 0,
            level: Level::Error,
            node: None,
            thread: None,
            text: text.into(),
        };
        app.model.write(line, app.clock);
    };
    say("lg-01: a request failed: 1");
    say("lg-02: a request failed: 2");
    say("lg-02: a request failed: 3");
    say("lg-03: no answer for 5s");
    say("lg-03: no answer for 6s");
    // Nobody has this name.
    say("a request failed: 4");
    keys(&mut app, "6");
    let folded = text(&draw(&mut app, 100, 30));
    for (row, times) in [
        ("  2 agents: a request failed: 1 ×3", 1),
        ("  lg-03: no answer for 5s ×2", 1),
        ("  a request failed: 4", 1),
    ] {
        assert_eq!(folded.matches(row).count(), times, "{row}\n{folded}");
    }
    keys(&mut app, "f");
    let all = text(&draw(&mut app, 100, 30));
    for row in ["lg-01: a request failed: 1", "lg-02: a request failed: 3"] {
        assert!(all.contains(row), "{row}\n{all}");
    }
}

/// Both can have trouble with a certificate, and not on the same machine.
#[test]
fn the_log_tells_whoever_watches_from_the_leader() {
    let now = Instant::now();
    let about = About {
        on_agents: true,
        ..Default::default()
    };
    let mut app = App::new(about, now);
    let line = || Line {
        number: 1,
        age_ms: 0,
        level: Level::Warn,
        node: None,
        thread: None,
        text: "the certificate ends soon".into(),
    };
    app.model.write(line(), now);
    app.model.write_of_watch(line(), now);
    keys(&mut app, "6");
    let said = |app: &mut App| -> Vec<String> {
        let screen = text(&draw(app, 100, 30));
        let lines = screen.lines().filter(|line| line.contains("0:00 "));
        let words = |line: &str| {
            line.split_whitespace()
                .take(4)
                .collect::<Vec<_>>()
                .join(" ")
        };
        lines.map(words).collect()
    };
    let both = ["0:00 WARN leader the", "0:00 WARN watch the"];
    assert_eq!(said(&mut app), both);
    keys(&mut app, "/ w a t c h enter");
    assert_eq!(said(&mut app), both[1..]);
    // And below the others, in full.
    keys(&mut app, "k");
    assert_eq!(said(&mut app), [both[1], "─ 0:00 WARN watch"]);
}

#[test]
fn colour_only_repeats_what_is_there_without_it() {
    for (which, ..) in TESTS {
        let mut app = app(which);
        for screen in ["1", "2", "3", "4", "5", "6"] {
            keys(&mut app, screen);
            let look = Look {
                colour: false,
                unicode: true,
            };
            let plain = draw_with(&mut app, look, 120, 40);
            assert_eq!(text(&plain), text(&draw(&mut app, 120, 40)));
            let has_colour = plain
                .content()
                .iter()
                .any(|cell| cell.fg != Color::Reset || cell.bg != Color::Reset);
            assert!(!has_colour);
        }
    }
}

#[test]
fn everything_can_be_read_on_a_light_and_on_a_dark_background() {
    // Which one the terminal has is not known. So the colours are those that people
    // choose for their terminal, and those that can be light are never bold, because
    // many terminals show a brighter colour then. Only a badge has a background of
    // its own, with a text that fits.
    let known = [
        Color::Reset,
        Color::Red,
        Color::Green,
        Color::Yellow,
        Color::Cyan,
        Color::Magenta,
    ];
    for (which, ..) in TESTS {
        let mut app = app(which);
        for screen in ["1", "2", "3", "4", "5", "6", "?", "esc h", "esc s"] {
            keys(&mut app, screen);
            for cell in draw(&mut app, 160, 50).content() {
                match (cell.fg, cell.bg) {
                    (Color::Black, Color::Yellow | Color::Cyan) => {}
                    (colour, Color::Reset) => {
                        assert!(known.contains(&colour), "{cell:?}");
                        let is_light = matches!(colour, Color::Yellow | Color::Cyan);
                        let is_brighter = cell.modifier.contains(Modifier::BOLD);
                        assert!(!(is_light && is_brighter), "{cell:?}");
                    }
                    _ => panic!("{cell:?}"),
                }
            }
        }
    }
}

#[test]
fn without_unicode_there_is_a_sign_of_ascii_for_all() {
    let look = Look {
        colour: true,
        unicode: false,
    };
    for (which, ..) in TESTS {
        let mut app = app(which);
        for screen in ["1", "2", "3", "4", "5", "6", "?"] {
            keys(&mut app, screen);
            let whole = draw(&mut app, 160, 50);
            let plain = draw_with(&mut app, look, 160, 50);
            for (whole, plain) in whole.content().iter().zip(plain.content()) {
                let (whole, plain) = (whole.symbol(), plain.symbol());
                assert!(plain.is_ascii());
                assert!(plain != "?" || whole == "?", "no sign for {whole:?}");
            }
        }
    }
    let mut app = app("worker");
    let drawn = text(&draw_with(&mut app, look, 80, 24));
    assert!(drawn.contains("lg-07 > worker 3"), "{drawn}");
}

#[test]
fn the_chosen_row_is_marked_without_turning_bars_around() {
    let mut app = app("machine");
    keys(&mut app, "2 down");
    let drawn = draw(&mut app, 80, 24);
    let chosen: Vec<_> = (0..80).map(|x| &drawn[(x, 5)]).collect();
    let row: String = chosen.iter().map(|cell| cell.symbol()).collect();
    assert!(row.starts_with("▶ worker 1"), "{row}");
    for cell in chosen {
        let is_bar = cell.symbol() == "▆";
        // A badge has a background of its own, whichever row is chosen.
        if cell.bg != Color::Reset {
            continue;
        }
        let is_reversed = cell.modifier.contains(Modifier::REVERSED);
        assert_ne!(is_bar, is_reversed, "{cell:?} in {row}");
    }
}
