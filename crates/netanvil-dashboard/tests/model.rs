//! What the view remembers of a test.

mod made_up;

use std::time::{Duration, Instant};

use made_up::MadeUp;
use netanvil_dashboard::model::{Model, Place};
use netanvil_dashboard::App;
use netanvil_proto::log::{Level, Line};
use netanvil_proto::watch::{
    About, Cause, Failed, Figures, Kind, Needs, Node, Phase, Role, Signals, Snapshot, State, Thread,
};
use netanvil_types::{ClientSignal, ServerSignal};

fn noticed(app: &App) -> Vec<String> {
    let lines = app.model.log.iter().filter(|line| line.noticed.is_some());
    let lines = lines.map(|line| {
        let node = line.node.as_deref().unwrap_or("-");
        let thread = line.of_thread().map(|t| t.to_string()).unwrap_or_default();
        let text = line.text.split(':').next().unwrap_or_default();
        format!("{:.0} {node} {thread} {:?} {text}", line.at, line.level)
    });
    lines.collect()
}

#[test]
fn the_log_says_when_a_problem_begins_and_ends() {
    let mut test = MadeUp::new("worker", Instant::now());
    let mut app = test.app(180);
    let begin = "171 lg-07 worker 3 Warn waits 48% of the time for CPU 5";
    assert_eq!(noticed(&app), [begin]);
    test.heal();
    // It could come back at once, so nothing is said before it is gone for a while.
    (0..2).for_each(|_| test.step(&mut app));
    assert_eq!(noticed(&app), [begin]);
    (0..20).for_each(|_| test.step(&mut app));
    // But then it says when that was.
    let end = "181 lg-07 worker 3 Info no longer LATE, after 0";
    assert_eq!(noticed(&app), [begin, end]);
    let end = app.model.log.iter().rfind(|line| line.noticed.is_some());
    assert_eq!(end.unwrap().text, "no longer LATE, after 0:10");
}

#[test]
fn a_problem_of_most_agents_is_told_once_and_shown_on_each() {
    let (_, mut app) = MadeUp::at_its_point("target");
    let told = noticed(&app);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(
        told[0].starts_with("186 -  Error 15% of the requests"),
        "{told:?}"
    );
    assert_eq!(app.problems().len(), 1);
    app.go(Place::Node("lg-04".into()), app.screen);
    assert_eq!(app.problems().len(), 1);
    assert!(!app.problems()[0].text.contains("seen by"));
}

/// Two agents are late, and later it is known that one worker of each is. That is no end,
/// and neither is an agent that goes from `LOST?` to `LOST`.
#[test]
fn a_problem_that_is_known_better_goes_on() {
    let start = Instant::now();
    let about = About {
        on_agents: true,
        ..Default::default()
    };
    let mut app = App::new(about, start);
    let figures = |late| Figures {
        done: Some(100.0),
        sent: Some(100.0),
        asked: Some(100.0),
        late: Some(late),
        ..Default::default()
    };
    let worker = |number, cause: Option<Cause>| Thread {
        role: Role::Worker(number),
        cpus: None,
        time: None,
        others: None,
        silent: None,
        figures: figures(if cause.is_some() { 0.9 } else { 0.0 }),
        cause,
    };
    for number in 1..=50 {
        let (late, threads) = match number {
            1..=10 => (0.9, vec![]),
            11..=20 => {
                let others = (1..4).map(|number| worker(number, None));
                let late = worker(0, Some(Cause::NoTimeLeft));
                (0.3, others.chain([late]).collect())
            }
            _ => (0.0, vec![]),
        };
        let node = |name: &str| Node {
            name: name.into(),
            state: match number {
                31..=34 if name == "b" => State::Silent,
                35..=40 if name == "b" => State::Lost,
                _ => State::Running,
            },
            age: Some(0.0),
            figures: figures(late),
            threads: threads.clone(),
            ..Default::default()
        };
        let now = Snapshot {
            figures: figures(late),
            nodes: vec![node("a"), node("b")],
            ..snapshot(number, number as f64, Phase::Running)
        };
        app.model.push(now, start);
    }
    let expected = [
        "1 -  Warn 2 of 2 agents are too slow for the rate",
        "11 a worker 0 Warn has no time left, works 0%",
        "11 b worker 0 Warn has no time left, works 0%",
        "21 a worker 0 Info no longer LATE, after 0",
        "21 b worker 0 Info no longer LATE, after 0",
        "31 b  Warn no news for 0 s",
        "35 b  Error no answer for 0 s",
        "41 b  Info no longer LOST, after 0",
    ];
    assert_eq!(noticed(&app), expected);
}

/// Trouble of most agents is told once, for the whole test. If some of them keep it, that
/// has to be said, or it seems to be over, or never to end.
#[test]
fn whoever_keeps_a_common_problem_is_named() {
    let told = |is_slow: &dyn Fn(u64, &str) -> bool| {
        let start = Instant::now();
        let about = About {
            on_agents: true,
            ..Default::default()
        };
        let mut app = App::new(about, start);
        for number in 1..=40 {
            let node = |name: &str| {
                let slow = is_slow(number, name).then_some(ServerSignal::NoResponses);
                Node {
                    name: name.into(),
                    state: State::Running,
                    age: Some(0.0),
                    signals: Signals {
                        target: slow.into_iter().collect(),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            };
            let nodes: Vec<_> = ["a", "b", "c"].map(node).into();
            let now = Snapshot {
                signals: nodes[1].signals.clone(),
                nodes,
                ..snapshot(number, number as f64, Phase::Running)
            };
            app.model.push(now, start);
        }
        let lines = app.model.log.iter().map(|line| {
            let node = line.node.as_deref().unwrap_or("-");
            format!("{:.0} {node} {}", line.at, line.text)
        });
        lines.collect::<Vec<_>>()
    };
    let slow = "nothing is answered any more, – requests wait";
    // Nothing was said of this one before.
    let is_slow = |number, name: &str| number <= 10 || number <= 20 && name == "a";
    let expected = [
        &format!("1 - {slow}, seen by 3 of 3 agents"),
        "11 - no longer SLOW, after 0:10, except on a",
        &format!("11 a {slow}"),
        "21 a no longer SLOW, after 0:20",
    ];
    assert_eq!(told(&is_slow), expected);
    // The first one was alone with it before, so it is not told of again. The second one has
    // no trouble any more when most of them have it.
    let is_slow = |number, name: &str| match name {
        "a" => (1..=30).contains(&number),
        "b" => (6..=20).contains(&number),
        _ => (11..=15).contains(&number),
    };
    let expected = [
        &format!("1 a {slow}"),
        &format!("6 - {slow}, seen by 2 of 3 agents"),
        "21 - no longer SLOW, after 0:15, except on a",
        "31 a no longer SLOW, after 0:30",
    ];
    assert_eq!(told(&is_slow), expected);
    // Two begin when the first one ends, and later the other way round, a little apart.
    let is_slow = |number, name: &str| match name {
        "a" => (1..=10).contains(&number) || (22..=30).contains(&number),
        _ => (11..=20).contains(&number),
    };
    let expected = [
        &format!("1 a {slow}"),
        &format!("11 - {slow}, seen by 2 of 3 agents"),
        "11 a no longer SLOW, after 0:10",
        "21 - no longer SLOW, after 0:10",
        &format!("22 a {slow}"),
        "31 a no longer SLOW, after 0:09",
    ];
    assert_eq!(told(&is_slow), expected);
}

/// What is told of 30 seconds, of which 90 of 100 requests wait for a connection in the
/// first 20. What the engine says about each can change.
fn told_of_a_wait(signals_at: impl Fn(u64) -> Signals) -> Vec<String> {
    let start = Instant::now();
    let about = About {
        needs: Needs::Connection,
        ..Default::default()
    };
    let mut app = App::new(about, start);
    for number in 1..=30 {
        let signals = signals_at(number);
        let gives_up = signals.client.contains(&ClientSignal::TooFewConnections);
        let failed = Failed {
            per_sec: if gives_up { 10.0 } else { 0.0 },
            total: 0,
        };
        let figures = Figures {
            sent: Some(100.0),
            done: Some(100.0),
            asked: Some(100.0),
            in_flight: Some(100),
            waiting: Some(if number <= 20 { 90 } else { 0 }),
            failed: Some([(Kind::FailedHere, failed)].into_iter().collect()),
            ..Default::default()
        };
        app.model.push(
            Snapshot {
                figures: figures.clone(),
                signals: signals.clone(),
                nodes: vec![Node {
                    name: "a".into(),
                    figures,
                    signals,
                    ..Default::default()
                }],
                ..snapshot(number, number as f64, Phase::Running)
            },
            start,
        );
    }
    noticed(&app)
}

/// Requests that have waited for a connection for too long are still a part of the same.
#[test]
fn a_wait_does_not_end_because_some_give_up() {
    let told = told_of_a_wait(|number| {
        let gives_up = (11..=20).contains(&number);
        let few = gives_up.then_some(ClientSignal::TooFewConnections);
        Signals {
            client: few.into_iter().collect(),
            ..Default::default()
        }
    });
    let expected = [
        "1 a  Warn 90 of 100 requests wait for a connection",
        "11 a  Error too few connections for the requests that wait",
        "21 a  Info no longer FAILS, after 0",
    ];
    assert_eq!(told, expected);
}

/// If the target stops to answer, that is another problem, and they wait all the same.
#[test]
fn a_wait_does_not_end_because_nothing_is_answered() {
    let begin = [
        "1 a  Warn 90 of 100 requests wait for a connection",
        "8 a  Error nothing is answered any more, 100 requests wait",
    ];
    // The target can answer again before that is over, or later.
    for (last, end) in [
        (
            14,
            ["15 a  Info no longer SLOW", "21 a  Info no longer WAITS"],
        ),
        (
            24,
            ["21 a  Info no longer WAITS", "25 a  Info no longer SLOW"],
        ),
    ] {
        let told = told_of_a_wait(|number| {
            let nothing = (8..=last).contains(&number);
            let nothing = nothing.then_some(ServerSignal::NoResponses);
            Signals {
                target: nothing.into_iter().collect(),
                ..Default::default()
            }
        });
        let end = end.map(|end| format!("{end}, after 0"));
        assert_eq!(
            (&told[..2], &told[2..]),
            (&begin.map(String::from)[..], &end[..])
        );
    }
}

fn snapshot(number: u64, at: f64, phase: Phase) -> Snapshot {
    Snapshot {
        number,
        at,
        interval: 1.0,
        phase,
        ..Default::default()
    }
}

/// Somebody knows that the test is over, and nobody how it was then.
#[test]
fn a_test_can_end_without_a_last_word() {
    let start = Instant::now();
    let mut model = Model::new(About::default(), start);
    let node = |name: &str, state| Node {
        name: name.into(),
        state,
        age: Some(3.0),
        figures: Figures {
            done: Some(5.0),
            ..Default::default()
        },
        ..Default::default()
    };
    let nodes = [State::Running, State::Lost, State::Failed];
    let nodes = nodes.map(|state| node("a", state));
    let last = Snapshot {
        nodes: nodes.into(),
        ..snapshot(7, 5.0, Phase::Running)
    };
    model.push(last, start);
    for _ in 0..2 {
        model.end(start);
    }
    let known: Vec<_> = model
        .history
        .iter()
        .map(|m| (m.now.number, m.now.at))
        .collect();
    assert_eq!(known, [(7, 5.0), (8, 5.0)]);
    let end = &model.history.back().unwrap().now;
    let states: Vec<_> = end.nodes.iter().map(|node| node.state).collect();
    assert_eq!(states, [State::Finished, State::Lost, State::Failed]);
    let is_known = |node: &Node| node.figures.done.is_some() || node.age.is_none();
    assert!(!end.nodes.iter().any(is_known));
    assert_eq!((end.phase, end.interval), (Phase::Finished, 0.0));

    // Nothing at all was known.
    let mut model = Model::new(About::default(), start);
    model.end(start);
    assert_eq!(model.history.back().unwrap().now.phase, Phase::Finished);
}

fn line(age_ms: u64, level: Level, text: &str) -> Line {
    Line {
        number: 0,
        age_ms,
        level,
        node: None,
        thread: None,
        text: text.into(),
    }
}

/// Times in the log are those of the test, also for what was said before it began.
#[test]
fn the_time_of_a_line_fits_to_the_figures() {
    let start = Instant::now() + Duration::from_secs(1_000);
    let after = |secs: f64| start + Duration::from_secs_f64(secs);
    let mut model = Model::new(About::default(), start);
    model.write(line(0, Level::Info, "first"), after(0.5));
    model.push(snapshot(1, 0.0, Phase::Preparing), after(1.0));
    model.push(snapshot(2, 0.0, Phase::Preparing), after(2.0));
    assert_eq!(model.time(after(2.5)), None);
    assert_eq!(model.age(after(2.5)), Some(0.5));
    model.write(line(250, Level::Info, "second"), after(3.0));
    // It began 4 seconds after the model.
    model.push(snapshot(3, 1.0, Phase::Running), after(5.0));
    model.write(line(500, Level::Info, "third"), after(6.0));
    // This one was on its way for a while.
    model.push(snapshot(4, 2.0, Phase::Running), after(6.8));
    let times: Vec<_> = model.log.iter().map(|line| line.at).collect();
    assert_eq!(times, [-3.5, -1.25, 1.5]);
    assert_eq!(model.time(after(7.0)), Some(3.0));
    assert_eq!(model.age(after(7.0)), Some(1.0));
    // The latest that agents say can be about an earlier time.
    let mut late = model.history.back().unwrap().now.clone();
    (late.number, late.lag) = (5, 0.75);
    let mut other = Model::new(About::default(), start);
    other.push(late, after(6.0));
    assert_eq!(other.age(after(7.0)), Some(1.75));
    // Only one that was there before the test, and nothing from then to look at.
    let phases = model.history.iter().map(|moment| moment.now.phase);
    assert!(phases.eq([Phase::Running, Phase::Running]));
    // The same ones again change nothing.
    model.push(snapshot(3, 1.0, Phase::Running), after(9.0));
    assert_eq!(model.history.len(), 2);
}

/// There is only one end to look back at, however long the last requests take.
#[test]
fn only_the_latest_moment_of_the_end_is_kept() {
    let now = Instant::now();
    let mut model = Model::new(About::default(), now);
    for (number, phase) in (1..).zip([
        Phase::Preparing,
        Phase::Preparing,
        Phase::Running,
        Phase::Running,
        Phase::Draining,
        Phase::Draining,
        Phase::Draining,
    ]) {
        model.push(snapshot(number, 0.0, phase), now);
    }
    let numbers = model.history.iter().map(|moment| moment.now.number);
    assert_eq!(numbers.collect::<Vec<_>>(), [3, 4, 7]);
}

/// Whoever opens an agent wants to see its threads now, not after the next interval.
#[test]
fn the_latest_snapshot_can_come_again_with_more_threads() {
    let (_, mut app) = MadeUp::at_its_point("agents");
    let threads = |app: &App, name: &str| {
        let node = app.latest().unwrap().node(name).unwrap();
        node.threads
            .iter()
            .map(|thread| thread.role)
            .collect::<Vec<_>>()
    };
    let whole = app.latest().unwrap().clone();
    let all = threads(&app, "lg-01");
    assert!(all.len() > 2);
    let reduced = |except: &str| {
        let mut now = whole.clone();
        for node in now.nodes.iter_mut().filter(|node| node.name != except) {
            node.threads.retain(|thread| thread.cause.is_some());
        }
        now
    };
    let mut next = reduced("lg-02");
    next.number += 1;
    app.model.push(next, app.clock);
    assert_eq!(threads(&app, "lg-01"), []);
    let words = |app: &App| app.moment().unwrap().words.clone();
    let (length, before) = (app.model.history.len(), words(&app));
    let mut again = reduced("lg-01");
    again.number += 1;
    app.model.push(again, app.clock);
    assert_eq!(threads(&app, "lg-01"), all);
    // Those of the other one are not forgotten, and nothing else is different.
    assert_eq!(threads(&app, "lg-02"), all);
    assert_eq!((app.model.history.len(), words(&app)), (length, before));
}

/// Some programs write a table, which would not fit into one row.
#[test]
fn several_lines_at_once_are_one() {
    let now = Instant::now();
    let mut model = Model::new(About::default(), now);
    let text = "CPU layout:\n    timer 0\r\n  worker 1\n\rnot\ta sign\n";
    model.write(line(0, Level::Info, text), now);
    let text = "CPU layout:  timer 0  worker 1  not\\ta sign";
    assert_eq!(model.log[0].text, text);
}

#[test]
fn lines_that_come_late_are_put_where_they_belong() {
    let start = Instant::now() + Duration::from_secs(1_000);
    let mut model = Model::new(About::default(), start);
    let now = start + Duration::from_secs(10);
    for (age, text) in [(5_000, "b"), (1_000, "d"), (2_000, "c"), (u64::MAX, "a")] {
        model.write(line(age, Level::Info, text), now);
    }
    let texts: String = model.log.iter().map(|line| &*line.text).collect();
    assert_eq!(texts, "abcd");
}

#[test]
fn details_do_not_push_out_what_matters() {
    let start = Instant::now();
    let mut model = Model::new(About::default(), start);
    model.write(line(0, Level::Warn, "this matters"), start);
    for n in 0..50_000 {
        model.write(line(0, Level::Debug, &n.to_string()), start);
    }
    assert!(model.log.len() <= 5_000, "{}", model.log.len());
    assert_eq!(model.log[0].text, "this matters");
    assert_eq!(model.log.back().unwrap().text, "49999");
    // But there is an end to everything.
    for n in 0..50_000 {
        model.write(line(0, Level::Warn, &n.to_string()), start);
    }
    assert!(model.log.len() <= 5_000, "{}", model.log.len());
    assert!(model.log.len() > 4_000, "{}", model.log.len());
    assert_ne!(model.log[0].text, "this matters");
}

/// An hour of 24 agents.
#[test]
fn a_long_test_does_not_fill_the_memory() {
    let (_, app) = MadeUp::at_its_point("agents");
    let now = app.latest().unwrap().clone();
    let mut model = Model::new(app.model.about.clone(), app.clock);
    for number in 1..=3_600 {
        let at = number as f64;
        let now = Snapshot {
            number,
            at,
            ..now.clone()
        };
        model.push(now, app.clock + Duration::from_secs_f64(at));
    }
    assert!(model.history.len() <= 1_000);
    let threads = |moment: &netanvil_dashboard::model::Moment| {
        let nodes = moment.now.nodes.iter();
        nodes.map(|node| node.threads.len()).sum::<usize>()
    };
    let all = 24 * 9;
    let with_all = model.history.iter().rev().take_while(|m| threads(m) == all);
    assert_eq!(with_all.count(), 100);
    // Those that were in trouble are still known, and how busy the others were.
    let old = &model.history[10];
    assert!((1..20).contains(&threads(old)), "{}", threads(old));
    let node = &old.now.nodes[0];
    assert_eq!((node.state, node.busy.len()), (State::Running, 8));
    let stuck = Place::Thread("lg-21".into(), Role::Worker(5));
    assert!(old.thread(&stuck).is_some());
}

#[test]
fn trouble_everywhere_does_not_fill_the_memory_either() {
    let (_, app) = MadeUp::at_its_point("fine");
    let mut now = app.latest().unwrap().clone();
    let threads = now.nodes.iter_mut().flat_map(|node| &mut node.threads);
    threads.for_each(|thread| thread.cause = Some(Cause::NoTimeLeft));
    let mut model = Model::new(app.model.about.clone(), app.clock);
    for number in 1..=200 {
        let at = number as f64;
        let now = Snapshot {
            number,
            at,
            ..now.clone()
        };
        model.push(now, app.clock + Duration::from_secs_f64(at));
    }
    let threads = |moment: &netanvil_dashboard::model::Moment| {
        let nodes = moment.now.nodes.iter();
        nodes.map(|node| node.threads.len()).sum::<usize>()
    };
    let kept: Vec<_> = model.history.iter().map(threads).collect();
    assert_eq!(kept, [[0; 100], [12 * 9; 100]].concat());
    // What was wrong then is still known, but not how each thread was.
    let old = &model.history[10];
    assert_eq!(old.problems[0].text, model.history[190].problems[0].text);
    assert!(!old.now.nodes[0].knows_threads());
}
