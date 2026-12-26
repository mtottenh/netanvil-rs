//! What the keys do, on made-up tests.

mod made_up;

use std::time::{Duration, Instant};

use made_up::MadeUp;
use netanvil_dashboard::app::{matches, Item, Question, Resume, Screen};
use netanvil_dashboard::model::Place;
use netanvil_dashboard::{Action, App, Command, Key};
use netanvil_proto::log::{Level, Line};
use netanvil_proto::watch::{About, Kind, Phase, Role};

fn app(which: &str) -> App {
    MadeUp::at_its_point(which).1
}

/// Press these keys, with time to read before each.
fn press(app: &mut App, keys: &str) -> Vec<Action> {
    let mut actions = Vec::new();
    for key in keys.split_whitespace() {
        let key = match key {
            "enter" => Key::Enter,
            "esc" => Key::Esc,
            "up" => Key::Up,
            "down" => Key::Down,
            "left" => Key::Left,
            "right" => Key::Right,
            "tab" => Key::Tab,
            "backtab" => Key::BackTab,
            "home" => Key::Home,
            "end" => Key::End,
            "pagedown" => Key::PageDown,
            "backspace" => Key::Backspace,
            "space" => Key::Char(' '),
            key => {
                let mut chars = key.chars();
                let key = chars.next().unwrap();
                assert_eq!(chars.next(), None, "{keys}");
                Key::Char(key)
            }
        };
        app.clock += Duration::from_secs(1);
        actions.extend(app.key(key));
    }
    actions
}

fn node(name: &str) -> Place {
    Place::Node(name.into())
}

fn worker(name: &str, number: u16) -> Place {
    Place::Thread(name.into(), Role::Worker(number))
}

fn line(text: &str) -> Line {
    Line {
        number: 1,
        age_ms: 0,
        level: Level::Info,
        node: None,
        thread: None,
        text: text.into(),
    }
}

#[test]
fn the_log_is_that_of_what_is_chosen_or_in_trouble() {
    // Nothing is wrong, and nobody has chosen the first agent.
    let mut fine = app("fine");
    press(&mut fine, "l");
    assert_eq!((fine.screen, &fine.place), (Screen::Log, &Place::Test));
    press(&mut fine, "esc down l");
    assert_eq!((fine.screen, &fine.place), (Screen::Log, &node("lg-02")));
    // The overview begins with what is wrong, several levels down.
    let mut overview = app("worker");
    press(&mut overview, "l");
    assert_eq!(
        (overview.screen, &overview.place),
        (Screen::Log, &worker("lg-07", 3))
    );
    // The first agent in the list is the one in trouble.
    let mut list = app("worker");
    press(&mut list, "2 l");
    assert_eq!((list.screen, &list.place), (Screen::Log, &node("lg-07")));
}

#[test]
fn enter_goes_to_the_trouble_and_escape_comes_back() {
    let mut app = app("worker");
    assert_eq!(press(&mut app, "enter"), []);
    assert_eq!(app.place, worker("lg-07", 3));
    press(&mut app, "l");
    assert_eq!((app.screen, &app.place), (Screen::Log, &worker("lg-07", 3)));
    press(&mut app, "esc");
    assert_eq!(app.screen, Screen::Overview);
    press(&mut app, "esc");
    // Where it came from is chosen, to go on with the next one.
    assert_eq!(app.place, node("lg-07"));
    assert_eq!(app.current(), Some(Item::Member(worker("lg-07", 3))));
    press(&mut app, "esc");
    assert_eq!(app.place, Place::Test);
    assert_eq!(app.current(), Some(Item::Member(node("lg-07"))));
    // Escape never closes the view.
    assert_eq!(press(&mut app, "esc esc esc"), []);
    assert_eq!(press(&mut app, "q"), [Action::Leave]);
}

#[test]
fn a_test_on_one_machine_has_no_level_above_it() {
    let mut app = app("machine");
    let top = node("this machine");
    assert_eq!(app.place, top);
    press(&mut app, "2 enter");
    assert_eq!(app.place, worker("this machine", 0));
    press(&mut app, "esc esc esc esc");
    assert_eq!(app.place, top);
    assert!(app.has(Screen::Control));
}

#[test]
fn screens_belong_to_places() {
    let mut app = app("worker");
    let mut seen = Vec::new();
    for _ in 0..6 {
        press(&mut app, "tab");
        seen.push(app.screen);
    }
    let all = [
        Screen::Members,
        Screen::Latency,
        Screen::Failures,
        Screen::Control,
        Screen::Log,
        Screen::Overview,
    ];
    assert_eq!(seen, all);
    press(&mut app, "backtab");
    assert_eq!(app.screen, Screen::Log);
    // Who changes to another agent stays on the screen.
    press(&mut app, "1 enter esc 3 ]");
    assert_eq!((&app.place, app.screen), (&node("lg-08"), Screen::Latency));
    press(&mut app, "[ [");
    assert_eq!(app.place, node("lg-06"));
    // There is one controller, so an agent has no such screen.
    press(&mut app, "5");
    assert_eq!(app.screen, Screen::Latency);
}

#[test]
fn members_are_found_and_sorted() {
    let mut app = app("agents");
    press(&mut app, "2");
    let first = |app: &App| match app.items().first() {
        Some(Item::Member(place)) => place.name(),
        other => panic!("{other:?}"),
    };
    assert_eq!(first(&app), "lg-11");
    // By name, the lowest rate, the latest, the highest p99.
    let mut order = Vec::new();
    for _ in 0..5 {
        press(&mut app, "o");
        order.push(first(&app));
    }
    assert_eq!(order, ["lg-01", "lg-05", "lg-05", "lg-05", "lg-11"]);
    press(&mut app, "/ s t u c k");
    assert!(app.typing);
    // Keys are text now, also those that would change the test.
    assert_eq!(press(&mut app, "backspace k enter"), []);
    assert_eq!(app.items(), [Item::Member(node("lg-21"))]);
    press(&mut app, "enter");
    assert_eq!(app.place, node("lg-21"));
    press(&mut app, "esc 2 esc");
    assert_eq!(app.filter, "");
    assert_eq!((app.screen, app.items().len()), (Screen::Members, 24));
}

#[test]
fn the_log_is_searched_and_leads_to_a_thread() {
    let mut app = app("worker");
    press(&mut app, "6");
    assert_eq!(app.current(), None);
    let all = app.rows().len();
    press(&mut app, "/ d r o p p e d space ! 5 : 1 1 enter");
    assert_eq!(app.log_filter, "dropped !5:11");
    let rows = app.rows();
    assert_eq!(rows.len(), 6, "of {all}");
    assert!(rows.iter().all(|row| row.lines == 1));
    // The end is followed until a line is chosen.
    assert_eq!(app.current(), None);
    press(&mut app, "up");
    assert_eq!(app.current(), Some(Item::Line(rows[5].line)));
    press(&mut app, "down");
    assert_eq!(app.current(), None);
    // The timer thread wrote it, but it is about a worker.
    press(&mut app, "up enter");
    assert_eq!(app.place, worker("lg-07", 3));
}

#[test]
fn lines_that_say_the_same_take_one_row() {
    let mut app = app("worker");
    press(&mut app, "6 / s t a r t i n g enter home");
    let rows = app.rows();
    let many = rows.iter().find(|row| row.lines == 96).expect("96 workers");
    assert_eq!((many.nodes.len(), many.threads.len()), (12, 8));
    // Enter shows each of them, f folds them again.
    let count = |app: &App| app.rows().len();
    let folded = count(&app);
    while app.current() != Some(Item::Line(many.line)) {
        press(&mut app, "down");
    }
    press(&mut app, "enter");
    assert_eq!(count(&app), 96 + 12);
    assert_eq!(app.place, Place::Test);
    press(&mut app, "f");
    assert_eq!(count(&app), folded);
}

#[test]
fn the_log_of_a_place_has_what_was_said_there() {
    let mut app = app("agents");
    press(&mut app, "enter l");
    assert_eq!(app.place, node("lg-11"));
    let text = |app: &App| -> Vec<String> {
        let rows = app.rows();
        let lines = rows.iter().map(|row| app.model.line(row.line).unwrap());
        lines.map(|line| line.text.clone()).collect()
    };
    // Also what the leader said about it.
    let said = text(&app).join("\n");
    assert!(said.contains("trying again node=lg-11"), "{said}");
    assert!(said.contains("preparing a test"), "{said}");
    assert!(!said.contains("coordinator tick"), "{said}");
    press(&mut app, "d");
    assert!(text(&app).join("\n").contains("coordinator tick"));
    press(&mut app, "w");
    assert_eq!(app.level, Level::Warn);
    assert!(app
        .rows()
        .iter()
        .all(|row| { app.model.line(row.line).unwrap().level <= Level::Warn }));
}

#[test]
fn going_back_in_time() {
    let mut app = app("worker");
    let number = |app: &App| app.now().unwrap().number;
    assert_eq!(number(&app), 252);
    // To where the first problem begins, and to the second before.
    press(&mut app, "b");
    assert_eq!(number(&app), 171);
    assert_eq!(app.problems().len(), 1);
    press(&mut app, "left");
    assert_eq!((number(&app), app.problems().len()), (170, 0));
    press(&mut app, "right right");
    assert_eq!(number(&app), 172);
    // The log ends there, too.
    press(&mut app, "6");
    let last = app.rows().last().map(|row| row.line).unwrap();
    assert!(app.model.line(last).unwrap().at < 173.0);
    // It stands still while the test goes on, and escape goes back to now.
    let mut test = MadeUp::new("worker", app.clock);
    let mut other = test.app(260);
    other.back = Some(172);
    assert_eq!(number(&other), 172);
    press(&mut other, "esc");
    assert_eq!(number(&other), 260);
    press(&mut app, "space");
    assert_eq!(number(&app), 252);
}

/// A plugin that takes long to load has something to say before anything is sent.
#[test]
fn there_is_nothing_to_go_back_to_before_the_test() {
    let now = Instant::now();
    let mut app = App::new(About::default(), now);
    app.model.write(line("loading"), now);
    assert_eq!(press(&mut app, "6 up b left right space home end z b"), []);
    assert_eq!(app.back, None);
}

#[test]
fn nothing_changes_without_an_answer() {
    let hold = |rate| Action::Tell(vec![Command::Hold(rate)]);
    let mut app = app("fine");
    // Any other key is a no, also Enter.
    for keys in ["p n", "p enter", "s esc", "S space", "s s"] {
        assert_eq!(press(&mut app, keys), [], "{keys}");
        assert_eq!(app.question, None, "{keys}");
    }
    assert_eq!(press(&mut app, "p y"), [hold(0.0)]);
    assert_eq!(press(&mut app, "h 5 0 0 enter"), [hold(500.0)]);
    assert_eq!(press(&mut app, "h 1 2 . 5 k enter"), [hold(12_500.0)]);
    assert_eq!(press(&mut app, "h enter"), []);
    assert_eq!(app.question, Some(Question::Hold(String::new())));
    // The rest of what somebody types is not taken as keys: p would be a pause.
    assert_eq!(press(&mut app, "5 x p y enter"), []);
    assert_eq!(app.question, Some(Question::Hold("5xpy".into())));
    assert_eq!(
        press(&mut app, "backspace backspace backspace enter"),
        [hold(5.0)]
    );
    assert_eq!(press(&mut app, "h 5 esc"), []);
    assert_eq!(app.question, None);
    let stop = |command| [Action::Tell(vec![command])];
    assert_eq!(press(&mut app, "s y"), stop(Command::Stop));
    assert_eq!(press(&mut app, "S y"), stop(Command::StopNow));
}

/// Whoever types a command in the wrong window does not answer questions.
#[test]
fn an_answer_that_comes_too_fast_is_none() {
    let mut app = app("fine");
    for c in "systemctl stop py".chars() {
        app.clock += Duration::from_millis(60);
        assert_eq!(app.key(Key::Char(c)), None, "{c}");
    }
    let mut app = self::app("fine");
    app.key(Key::Char('s'));
    app.key(Key::Char('y'));
    // The question is still there.
    assert_eq!(app.question, Some(Question::Stop));
    app.clock += Duration::from_millis(300);
    assert!(app.key(Key::Char('y')).is_some());
    // But no digit of a rate is lost.
    let mut app = self::app("fine");
    "h500"
        .chars()
        .for_each(|c| assert_eq!(app.key(Key::Char(c)), None));
    let hold = Action::Tell(vec![Command::Hold(500.0)]);
    assert_eq!(app.key(Key::Enter), Some(hold));
}

/// The view shows the first digits of this rate.
fn goes_on_from(told: &[Command], rate: f64) -> bool {
    let is_near = |held: f64| (held / rate - 1.0).abs() < 1e-5;
    matches!(told, [Command::Hold(held), Command::Release] if is_near(*held))
}

/// A pause ends with what was there before it.
#[test]
fn going_on_after_a_pause() {
    let tell = |app: &mut App, test: &mut MadeUp, keys: &str| {
        let mut told = Vec::new();
        for action in press(app, keys) {
            let Action::Tell(commands) = action else {
                panic!("{keys}")
            };
            commands.iter().for_each(|command| test.apply(*command));
            told.extend(commands);
        }
        (0..3).for_each(|_| test.step(app));
        told
    };
    // A fixed rate, and one that is held.
    let (mut test, mut app) = MadeUp::at_its_point("fine");
    assert_eq!(tell(&mut app, &mut test, "p y"), [Command::Hold(0.0)]);
    assert_eq!(tell(&mut app, &mut test, "p y"), [Command::Release]);
    assert_eq!(
        tell(&mut app, &mut test, "h 7 0 0 0 enter"),
        [Command::Hold(7000.0)]
    );
    assert_eq!(tell(&mut app, &mut test, "p y"), [Command::Hold(0.0)]);
    assert_eq!(tell(&mut app, &mut test, "p y"), [Command::Hold(7000.0)]);
    assert_eq!(tell(&mut app, &mut test, "r y"), [Command::Release]);

    // An adaptive one would begin again with its lowest rate, so it gets the last.
    let (mut test, mut app) = MadeUp::at_its_point("target");
    let wants = app.latest().unwrap().control.as_ref().unwrap().wants;
    assert_eq!(tell(&mut app, &mut test, "p y"), [Command::Hold(0.0)]);
    let told = tell(&mut app, &mut test, "p y");
    assert!(goes_on_from(&told, wants), "{told:?}, {wants}");
    // Also if somebody else has paused it.
    test.apply(Command::Hold(0.0));
    (0..3).for_each(|_| test.step(&mut app));
    let told = tell(&mut app, &mut test, "p y");
    assert!(
        matches!(told[..], [Command::Hold(rate), Command::Release] if rate > 1_000.0),
        "{told:?}"
    );

    // What was before counts, and not what was here before that.
    let held = [Command::Hold(700.0), Command::Hold(0.0)];
    assert_eq!(tell(&mut app, &mut test, "h 7 0 0 enter p y"), held);
    assert_eq!(app.resume(), Resume::Held(700.0));
    for command in [Command::Release, Command::Hold(90.0), Command::Hold(0.0)] {
        test.apply(command);
        (0..3).for_each(|_| test.step(&mut app));
    }
    assert_eq!(app.resume(), Resume::Held(90.0));
    assert_eq!(tell(&mut app, &mut test, "p y"), [Command::Hold(90.0)]);
    // Nobody waits until the view shows it.
    let paused = [Command::Release, Command::Hold(0.0)];
    assert_eq!(tell(&mut app, &mut test, "r y p y"), paused);
    assert!(
        matches!(app.resume(), Resume::From(_)),
        "{:?}",
        app.resume()
    );
    // A rate of 0 is a pause as well.
    let paused = [Command::Hold(90.0), Command::Hold(0.0)];
    assert_eq!(tell(&mut app, &mut test, "h 9 0 enter h 0 enter"), paused);
    assert_eq!(app.resume(), Resume::Held(90.0));
    // Nor is a second pause what was before the first one.
    for command in [Command::Release, Command::Hold(80.0)] {
        test.apply(command);
        (0..3).for_each(|_| test.step(&mut app));
    }
    assert_eq!(press(&mut app, "p"), []);
    test.apply(Command::Hold(0.0));
    (0..3).for_each(|_| test.step(&mut app));
    assert_eq!(tell(&mut app, &mut test, "y"), [Command::Hold(0.0)]);
    assert_eq!(tell(&mut app, &mut test, "p y"), [Command::Hold(80.0)]);
}

/// Whoever opens the view during a long pause has not seen what was before it, and the
/// history of the leader may not show it any more.
#[test]
fn going_on_after_a_pause_that_somebody_else_began() {
    let commands = |which: &str, before: &[Command]| {
        let (mut test, mut app) = MadeUp::at_its_point(which);
        before.iter().for_each(|command| test.apply(*command));
        test.apply(Command::Hold(0.0));
        test.step(&mut app);
        let wants = app.latest().unwrap().control.as_ref().unwrap().wants;
        let mut later = App::new(app.model.about.clone(), app.clock);
        test.step(&mut later);
        let told = press(&mut later, "p y");
        assert_eq!(told, press(&mut app, "p y"), "{which} {before:?}");
        let [Action::Tell(commands)] = &told[..] else {
            panic!("{told:?}")
        };
        (commands.clone(), wants)
    };
    let held = [Command::Hold(300.0), Command::Hold(100.0)];
    for which in ["fine", "target"] {
        assert_eq!(commands(which, &held).0, [Command::Hold(100.0)]);
    }
    assert_eq!(commands("fine", &[]).0, [Command::Release]);
    let (told, wants) = commands("target", &[]);
    assert!(wants > 1_000.0, "{wants}");
    assert!(goes_on_from(&told, wants), "{told:?}, {wants}");
}

/// It says so only as long as that is true.
#[test]
fn what_nobody_knows_is_known_later() {
    let doubt = "It is not known whether this had an effect: no answer.";
    let commands = [Command::Hold(50.0), Command::Release, Command::Stop];
    for command in commands {
        let (mut test, mut app) = MadeUp::at_its_point("fine");
        test.apply(match command {
            Command::Release => Command::Hold(7.0),
            _ => Command::Hold(50.0 * (1.0 + 1e-15)),
        });
        test.step(&mut app);
        if command == Command::Hold(50.0) {
            // It was done before nobody knew it, and that is no answer.
            app.notify_doubt(command, doubt);
            assert_eq!(app.notice(), Some(doubt));
            test.step(&mut app);
            assert_eq!(app.notice(), None);
            continue;
        }
        app.notify_doubt(command, doubt);
        test.step(&mut app);
        assert_eq!(app.notice(), Some(doubt), "not done yet");
        test.apply(command);
        test.step(&mut app);
        assert_eq!(app.notice(), None, "{command:?}");
    }
    // It was not done, and whoever wants it has read that long ago.
    let (mut test, mut app) = MadeUp::at_its_point("fine");
    app.notify_doubt(Command::Stop, doubt);
    app.clock += Duration::from_secs(20);
    assert_eq!(app.notice(), Some(doubt));
    (0..11).for_each(|_| test.step(&mut app));
    assert_eq!(app.notice(), None);
    // What is sure stays until somebody presses a key.
    app.notify("No effect: nobody holds the rate.");
    (0..60).for_each(|_| test.step(&mut app));
    assert!(app.notice().is_some());
    press(&mut app, "up");
    assert_eq!(app.notice(), None);
}

/// Without an answer, nothing on the screen is as important as that.
#[test]
fn a_notice_does_not_hide_the_silence_for_long() {
    let mut app = app("fine");
    app.notify("No effect: nobody holds the rate.");
    app.fall_silent("No answer from the leader.");
    app.clock += Duration::from_secs(9);
    assert!(app.notice().is_some());
    app.clock += Duration::from_secs(2);
    assert_eq!(app.notice(), None);
}

#[test]
fn keys_that_are_not_allowed_do_nothing_and_say_so() {
    let mut app = app("fine");
    app.may_change = false;
    for key in ["p", "h", "r", "s", "S"] {
        assert_eq!(press(&mut app, key), []);
        assert_eq!(app.question, None);
        assert!(app.notice().unwrap().contains("certificate"));
    }
}

#[test]
fn a_test_that_ends_takes_only_the_last_command() {
    let (mut test, mut app) = MadeUp::at_its_point("fine");
    test.apply(Command::Stop);
    test.step(&mut app);
    assert_eq!(app.latest().unwrap().phase, Phase::Draining);
    assert_eq!(press(&mut app, "p"), []);
    assert_eq!(app.question, None);
    assert_eq!(
        press(&mut app, "S y"),
        [Action::Tell(vec![Command::StopNow])]
    );
    (0..4).for_each(|_| test.step(&mut app));
    assert_eq!(press(&mut app, "S y"), []);
}

/// Agents can take long to get ready, or never do. Without a snapshot, not even they are
/// known.
#[test]
fn a_test_that_has_not_begun_can_only_be_stopped() {
    let now = Instant::now();
    let mut nothing = App::new(About::default(), now);
    for app in [&mut MadeUp::new("start", now).app(4), &mut nothing] {
        for key in ["p", "h", "r"] {
            assert_eq!(press(app, key), []);
            assert_eq!(app.question, None);
            assert_eq!(app.notice(), Some("The test has not started yet."));
        }
        let stop = |command| [Action::Tell(vec![command])];
        assert_eq!(press(app, "s y"), stop(Command::Stop));
        assert_eq!(press(app, "S y"), stop(Command::StopNow));
    }
}

#[test]
fn pasted_text_is_text() {
    let mut app = app("fine");
    app.paste("sy\nSy\n");
    assert_eq!((app.question.clone(), app.filter.as_str()), (None, ""));
    press(&mut app, "2 /");
    app.paste("lg-0\x1b1\n");
    assert_eq!(app.filter, "lg-01");
    // Enter is not part of it, whatever it contains.
    press(&mut app, "enter h");
    app.paste("1.5ky\n");
    assert_eq!(app.question, Some(Question::Hold("1.5ky".into())));
    let pressed = press(&mut app, "backspace enter");
    assert_eq!(pressed, [Action::Tell(vec![Command::Hold(1500.0)])]);
    // Two lines are not one rate, and blanks take no room.
    for text in [
        "150\r170\r",
        "150\n170",
        "\r\n   150\t\r\n",
        "              150",
    ] {
        press(&mut app, "h");
        app.paste(text);
        assert_eq!(app.question, Some(Question::Hold("150".into())), "{text:?}");
        press(&mut app, "esc");
    }
}

#[test]
fn a_kind_of_failure_is_chosen_for_its_chart() {
    let mut app = app("target");
    press(&mut app, "4 down");
    assert_eq!(app.current(), Some(Item::Kind(Kind::TimedOut)));
    press(&mut app, "end enter");
    assert_eq!(app.current(), Some(Item::Kind(Kind::NotGenerated)));
    assert_eq!(app.screen, Screen::Failures);
}

#[test]
fn a_filter_wants_all_words_and_none_with_a_mark() {
    assert!(matches("LG-07 worker 3 LATE", "late lg-07"));
    assert!(!matches("lg-07 worker 3 LATE", "late lg-08"));
    assert!(!matches("lg-07 worker 3 LATE", "lg !late"));
    assert!(matches("lg-07", "  ! "));
}
