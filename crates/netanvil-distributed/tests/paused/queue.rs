//! The queue of a leader with its agents: how tests start and end, and what is
//! stored about them.
//!
//! The times here follow from what the leader and its agents wait for, as a
//! request between them takes no time. The leader takes a test from its queue
//! at once and looks 100 ms later whether its agents have prepared it, which
//! they have. That is when the load begins: a test that is alone in the queue
//! sends from 0.1 s on, and one of 5 s until 5.1 s.
//!
//! An agent has started a test before its leader hears of that, and so it is
//! first with whatever both have due at one instant: when the leader asks for a
//! report at the end of a second, the agent has closed its window of that
//! second, and when the time of a test is up, the agent has ended its load.
//! The tests of the agent check that order of the clock, in `world.rs`.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use netanvil_agent::testing::{Failure, Script, Stage, Told};
use netanvil_certs::testing;
use netanvil_distributed::{
    CancelResult, DistributedCoordinator, NodeClient, NotSent, ResultStore, TestId, TestQueue,
    TestStatus,
};
use netanvil_proto::cluster::TestRef;
use netanvil_serve::{Caller, Kind, Port};
use netanvil_types::{MetricsSource, RateConfig, SubmissionPolicy, TestConfig};

use crate::cluster::{open_queue, Cluster};

/// Nothing is sent there.
const TARGET: &str = "http://127.0.0.1:9/";

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

/// Somebody who may do everything at a leader.
fn operator() -> Caller {
    testing::machine().caller(Port::LeaderServer, Kind::Operator, "ann")
}

/// A test of the user of a leader, of five seconds.
fn config(rate: RateConfig) -> TestConfig {
    TestConfig {
        targets: vec![TARGET.into()],
        duration: Duration::from_secs(5),
        rate,
        cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

fn steps(steps: &[(u64, f64)]) -> RateConfig {
    RateConfig::Step {
        steps: steps
            .iter()
            .map(|&(at, rps)| (Duration::from_secs(at), rps))
            .collect(),
    }
}

/// A test as somebody submits it: one second at 50 requests per second.
fn submitted() -> TestConfig {
    serde_json::from_value(serde_json::json!({
        "targets": [TARGET],
        "duration": "1s",
        "cores": 1,
        "drain_timeout": "3s",
        "max_in_flight": 5,
        "rate": { "type": "Static", "rps": 50 },
    }))
    .unwrap()
}

/// A queue that keeps its tests in a directory of its own, which is gone when
/// the test ends.
fn queue() -> (tempfile::TempDir, TestQueue) {
    let dir = tempfile::tempdir().unwrap();
    let queue = open_queue(dir.path());
    (dir, queue)
}

/// From now on, nothing can be stored about this test, as on a full disk.
fn fill_disk(dir: &Path, id: &TestId) {
    std::fs::create_dir(dir.join(format!("{id}.tmp"))).unwrap();
}

fn ids(queue: &TestQueue) -> Vec<TestId> {
    queue.list().into_iter().map(|i| i.id).collect()
}

/// The requests that a test has an outcome of, of all agents together.
fn requests(queue: &TestQueue, id: &TestId) -> u64 {
    let result = queue.get_result(id).unwrap();
    result.figures.totals.total_requests
}

#[test]
fn a_test_can_begin_with_a_pause() {
    let cluster = Cluster::of(2);
    let (_dir, leader) = queue();
    cluster.lead(&leader);
    let rate = steps(&[(0, 0.0), (2, 40.0)]);
    let id = leader.enqueue_own(config(rate)).unwrap();
    let (info, ended) = cluster.end_of(&leader, &id);
    assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
    // The agents have ended by themselves when the leader asks them at the end.
    assert_eq!(ended, ms(5100));
    let result = leader.get_result(&id).unwrap();
    // Each has half of the rate, for the last three seconds.
    assert_eq!(result.figures.totals.total_requests, 120);
    for agent in result.agents.unwrap() {
        assert_eq!(agent.figures.totals.total_requests, 60, "{}", agent.id);
    }
    for agent in &cluster.agents {
        let test = agent.runner.latest();
        assert_eq!(test.sent, 60);
        // With the start, and then every second.
        let rates = [0.0, 0.0, 20.0, 20.0, 20.0].map(Told::Rate);
        assert_eq!((test.stage, test.told), (Stage::Ended, rates.to_vec()));
    }
}

/// Each agent says why, and nothing was sent.
#[test]
fn a_test_that_every_agent_rejects_has_failed() {
    const WHY: &str = "cannot resolve udp target 'no-such-host.invalid:80': no such name";
    let rejects = Script {
        fails_with: Some(Failure::Other(WHY.into())),
        ..Default::default()
    };
    let cluster = Cluster::with([rejects.clone(), rejects]);
    let (_dir, leader) = queue();
    cluster.lead(&leader);
    let test: TestConfig = serde_json::from_str(
        r#"{"targets": ["udp://no-such-host.invalid:80"], "duration": "5s",
            "rate": {"type": "Static", "rps": 10},
            "protocol": {"type": "Udp", "payload_hex": "00", "expect_response": true}}"#,
    )
    .unwrap();
    let id = leader.enqueue(test, &operator()).unwrap();
    let (info, ended) = cluster.end_of(&leader, &id);
    assert_eq!(info.status, TestStatus::Failed);
    // The leader hears it when it looks for the first time.
    assert_eq!(ended, ms(100));
    let [a, b] = &cluster.addrs()[..] else {
        panic!("two agents");
    };
    let error = info.error.unwrap();
    assert_eq!(
        error,
        format!("2 of 2 agents failed: a ({a}): {WHY}; b ({b}): {WHY} (the test was not started)")
    );
    assert!(leader.get_result(&id).is_none());
    // What a daemon still knows after a restart.
    let stored = leader.get_entry(&id).unwrap();
    assert_eq!(stored.info.error, Some(error));
    assert!(stored.result.is_none());
    for agent in &cluster.agents {
        let tests = agent.runner.tests();
        let known: Vec<_> = tests.iter().map(|test| (test.stage, &test.told)).collect();
        // Nobody had to tell them anything about a test that they do not have.
        assert_eq!(known, [(Stage::Ended, &vec![])]);
    }
}

/// The agent that is asked first is the one whose name comes first.
#[test]
fn a_test_that_one_agent_rejects_is_stopped_on_the_others() {
    for busy_one in [0, 1] {
        let cluster = Cluster::of(2);
        let (busy, free) = (&cluster.agents[busy_one], &cluster.agents[1 - busy_one]);
        let own_test = TestConfig {
            duration: Duration::from_secs(300),
            ..config(RateConfig::Static { rps: 1.0 })
        };
        let by_hand = &*crate::cluster::leader_tls();
        let (status, answer) = busy.send(by_hand, "POST", "/test/start", &own_test);
        assert_eq!(status, 200, "{answer}");

        let (_dir, leader) = queue();
        cluster.lead(&leader);
        let long = TestConfig {
            duration: Duration::from_secs(300),
            ..config(RateConfig::Static { rps: 10.0 })
        };
        let id = leader.enqueue_own(long).unwrap();
        let (info, ended) = cluster.end_of(&leader, &id);
        assert_eq!(info.status, TestStatus::Failed);
        // Nobody has to wait for anything: the free agent has not begun.
        assert_eq!(ended, Duration::ZERO);
        let (name, addr) = (["a", "b"][busy_one], busy.addr());
        assert_eq!(
            info.error.unwrap(),
            format!(
                "1 of 2 agents failed: {name} ({addr}): busy with a test that was started by \
                 hand (the test was not started)"
            )
        );

        assert_eq!(cluster.state_of(free), "idle");
        let told: Vec<_> = free.runner.tests().into_iter().map(|t| t.told).collect();
        match name {
            // Nobody else is asked once the first one is busy.
            "a" => assert_eq!(told, Vec::<Vec<Told>>::new()),
            _ => assert_eq!(told, [[Told::Stop]]),
        }
        // Longer than it takes to stop.
        cluster.world.sleep(ms(2500));
        assert_eq!(cluster.state_of(busy), "running", "its own test goes on");
        let own = busy.runner.latest();
        assert_eq!((own.stage, own.told), (Stage::Sending, vec![]));
        assert_eq!(busy.runner.tests().len(), 1);
    }
}

#[test]
fn a_test_without_agents_has_failed() {
    let cluster = Cluster::of(0);
    let (_dir, leader) = queue();
    cluster.lead(&leader);
    let rate = RateConfig::Static { rps: 1.0 };
    let id = leader.enqueue_own(config(rate)).unwrap();
    let (info, ended) = cluster.end_of(&leader, &id);
    assert_eq!(info.status, TestStatus::Failed);
    assert_eq!(info.error.unwrap(), "no agents to run the test on");
    assert_eq!(ended, Duration::ZERO);
}

/// For how long the connections of a leader to its agent break.
#[derive(Clone, Copy, PartialEq)]
enum Broken {
    ThreeTimes,
    UntilTheLeaderGivesUp,
    UntilTheLeaderIsGone,
}

/// Otherwise the next test would find it busy with requests that nobody waits for.
#[test]
fn an_agent_hears_that_a_test_ends_at_once_though_connections_break() {
    use Broken::*;
    for (broken, restarts) in [
        (ThreeTimes, false),
        (UntilTheLeaderGivesUp, false),
        (UntilTheLeaderGivesUp, true),
        (UntilTheLeaderIsGone, true),
    ] {
        // The target of the first test never answers.
        let silent = Script {
            answers_after: None,
            ..Default::default()
        };
        let cluster = Cluster::with([silent]);
        let (agent, addr) = (&cluster.agents[0], cluster.addrs().remove(0));
        let dir = tempfile::tempdir().unwrap();
        let mut leader = open_queue(dir.path());
        let scheduler = cluster.lead(&leader);
        let unwanted = || {
            let store = ResultStore::open(dir.path(), 10).unwrap();
            store.unwanted().to_vec()
        };
        let next = config(RateConfig::Static { rps: 20.0 });
        let first = TestConfig {
            duration: Duration::from_secs(600),
            drain_timeout: Some(Duration::from_secs(90)),
            timeout: Some(Duration::from_secs(120)),
            ..next.clone()
        };
        let first = leader.enqueue_own(first).unwrap();
        let later = next.clone();
        let mut next = leader.enqueue_own(next).unwrap();
        cluster.world.sleep(ms(2150));
        agent
            .runner
            .script(|script| script.answers_after = Some(ms(1)));
        let progress = leader.get_progress(&first).unwrap();
        let waiting = progress.window.unwrap().in_flight;
        assert_eq!((progress.totals.total_requests, waiting), (0, 40));

        leader.cancel_own(&first);
        cluster.world.sleep(ms(50));
        assert!(unwanted().is_empty());
        // Nothing gets through from now on.
        leader.cancel_own(&first);
        assert_eq!(unwanted(), std::slice::from_ref(&first.0));
        let (queue, id) = (leader.clone(), first.clone());
        let is_gone = Rc::new(Cell::new(false));
        let gone = is_gone.clone();
        match broken {
            ThreeTimes => cluster.break_connections(agent, |broken| broken < 3),
            UntilTheLeaderGivesUp => cluster.break_connections(agent, move |_| {
                !queue.get_info(&id).unwrap().status.is_final()
            }),
            UntilTheLeaderIsGone => cluster.break_connections(agent, move |_| !gone.get()),
        }

        // The leader has stopped the agent with the first request. It hears of
        // the second one when it next looks at the agent, 100 ms after the first,
        // and tries every 100 ms from then on.
        let (info, ended) = cluster.end_of(&leader, &first);
        assert_eq!(info.status, TestStatus::Cancelled);
        let result = leader.get_result(&first).unwrap();
        let (status, abandoned) = (
            result.agents.as_ref().unwrap()[0].status.as_str(),
            result.figures.totals.abandoned_requests,
        );
        let is_lost = broken != ThreeTimes;
        if is_lost {
            // It gives up after four seconds.
            assert_eq!(ended, ms(2250 + 4000));
            assert_eq!((status, abandoned), ("lost", None));
            assert_eq!(
                info.error.unwrap(),
                format!(
                    "1 of 1 agents failed: a ({addr}): no answer when it was told to stop at \
                     once: connection reset; the totals only have what these agents had \
                     reported before: a"
                )
            );
        } else {
            assert_eq!((ended, cluster.broken(agent)), (ms(2250 + 300), 3));
            // One request every 50 ms from 0.1 s until the first request to end
            // the test, at 2.15 s.
            assert_eq!((status, abandoned), ("completed", Some(41)));
            assert_eq!(info.error, None);
        }
        assert_eq!(!unwanted().is_empty(), is_lost);

        // The leader has gone on with the next test at once.
        let mut begins = ended;
        let begun = leader.get_info(&next).unwrap();
        if broken == UntilTheLeaderIsGone {
            let error =
                format!("1 of 1 agents cannot take part in the test: {addr}: connection reset");
            assert_eq!(
                (begun.status, begun.error),
                (TestStatus::Failed, Some(error))
            );
            assert_eq!((cluster.broken(agent), unwanted().len()), (41 + 1, 1));
        } else {
            assert_eq!((begun.status, begun.error), (TestStatus::Running, None));
            assert_eq!(cluster.broken(agent), if is_lost { 41 } else { 3 });
        }
        if restarts {
            cluster.kill(scheduler);
            is_gone.set(true);
            leader = open_queue(dir.path());
            cluster.lead(&leader);
            next = leader.enqueue_own(later).unwrap();
            begins = cluster.world.elapsed();
        }
        let (info, ended) = cluster.end_of(&leader, &next);
        assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
        // Whoever begins it ends the first test on the agent before, which takes
        // no time: the agent does not wait for its answers.
        assert_eq!(ended - begins, ms(100 + 5000));
        assert!(unwanted().is_empty());

        let tests = agent.runner.tests();
        let seen: Vec<_> = tests
            .into_iter()
            .map(|test| (test.sent, test.told))
            .collect();
        let rates = |times| vec![Told::Rate(20.0); times];
        let ended_at_once = [rates(3), vec![Told::Stop, Told::Stop, Told::StopNow]].concat();
        let mut expected = vec![(41, ended_at_once), (100, rates(5))];
        if (broken, restarts) == (UntilTheLeaderGivesUp, true) {
            // The test that the leader was preparing when it was killed.
            expected.insert(1, (0, vec![Told::Stop]));
        }
        assert_eq!(seen, expected);
    }
}

/// Each ends with a drain: the target never answers.
#[test]
fn queued_tests_run_one_after_another() {
    let silent = Script {
        answers_after: None,
        ..Default::default()
    };
    let cluster = Cluster::with([silent.clone(), silent]);
    let (_dir, leader) = queue();
    cluster.lead(&leader);
    let ids: Vec<TestId> = (0..3)
        .map(|_| {
            let test = TestConfig {
                duration: Duration::from_secs(2),
                drain_timeout: Some(ms(1950)),
                ..config(RateConfig::Static { rps: 20.0 })
            };
            leader.enqueue_own(test).unwrap()
        })
        .collect();
    // Each one takes 100 ms to begin, and its agents have ended after 3.95 s
    // more. The leader looks every 100 ms while they wait for answers.
    for (id, end) in ids.iter().zip([4100, 8200, 12300]) {
        let (info, ended) = cluster.end_of(&leader, id);
        assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
        assert_eq!(ended, ms(end));
        let result = leader.get_result(id).unwrap();
        let totals = &result.figures.totals;
        assert_eq!(
            (totals.total_requests, totals.abandoned_requests),
            (0, Some(40))
        );
        let agents = result.agents.unwrap();
        assert!(agents.iter().all(|agent| agent.status == "completed"));
    }
    for agent in &cluster.agents {
        let sent: Vec<u64> = agent.runner.tests().iter().map(|test| test.sent).collect();
        assert_eq!(sent, [20, 20, 20]);
    }
}

/// The leader counts what the agents report: they do not know the limits of a
/// test that others take part in.
#[test]
fn a_test_that_generates_nothing_has_failed_and_can_be_stopped_early() {
    let broken = Script {
        generator_fails_with: Some("no idea".into()),
        ..Default::default()
    };
    let cluster = Cluster::with([broken]);
    let addr = cluster.addrs().remove(0);
    let (_dir, leader) = queue();
    cluster.lead(&leader);
    let broken = config(RateConfig::Static { rps: 50.0 });
    let endless = TestConfig {
        duration: Duration::from_secs(300),
        max_errors: Some(100),
        ..broken.clone()
    };
    // The first one goes on to its end. The second one ends when the leader
    // hears of the hundredth error, with the report after two seconds.
    for (test, lasts, failed, reported) in [(broken, 5000, 250, 200), (endless, 2000, 100, 100)] {
        let submitted_at = cluster.world.elapsed();
        let id = leader.enqueue_own(test).unwrap();
        let (info, ended) = cluster.end_of(&leader, &id);
        assert_eq!(info.status, TestStatus::Failed);
        assert_eq!(ended - submitted_at, ms(100 + lasts));
        assert_eq!(
            info.error.unwrap(),
            format!(
                "1 of 1 agents failed: a ({addr}): engine failure: no request was sent: the \
                 generator failed all {failed} times; the totals only have what these agents \
                 had reported before: a"
            )
        );
        // An agent has no result of such a test, so the leader has what the agent
        // reported while the test ran: every second.
        let result = leader.get_result(&id).unwrap();
        let totals = &result.figures.totals;
        assert_eq!(totals.generator_errors, Some(reported));
        assert_eq!((totals.total_requests, totals.total_errors), (0, 0));
        let test = cluster.agents[0].runner.latest();
        assert_eq!((test.stage, test.sent), (Stage::Ended, 0));
    }
    let tests = cluster.agents[0].runner.tests();
    let told: Vec<_> = tests.into_iter().map(|test| test.told).collect();
    // The rate with the start and after every report. The first test has ended
    // by itself. The second one is told that its load has come to its end: a
    // limit is an end like the duration.
    let rate = Told::Rate(50.0);
    let limited = vec![rate.clone(), rate.clone(), rate.clone(), Told::EndLoad];
    assert_eq!(told, [vec![rate; 5], limited]);
}

/// Whatever the agents have sent is in the result of the leader, once. The
/// same with real requests is in `queue_with_agents.rs`, where the numbers are
/// not exact.
#[test]
fn a_cancelled_test_counts_every_request_as_finished_or_abandoned() {
    // Slow enough that requests are on their way whenever the test ends.
    let slow = Script {
        answers_after: Some(ms(500)),
        ..Default::default()
    };
    let cluster = Cluster::with([slow.clone(), slow]);
    let (_dir, leader) = queue();
    cluster.lead(&leader);
    let long = TestConfig {
        duration: Duration::from_secs(300),
        ..config(RateConfig::Static { rps: 50.0 })
    };
    let id = leader.enqueue_own(long).unwrap();
    cluster.world.sleep(ms(2050));
    for _ in 0..2 {
        let cancelled = leader.cancel(&id, &operator());
        assert_eq!(cancelled, Ok(CancelResult::Stopping));
    }
    let (info, ended) = cluster.end_of(&leader, &id);
    assert_eq!((info.status, info.error), (TestStatus::Cancelled, None));
    // The leader stops the agents at once, and tells them not to wait for
    // answers when it next looks at them, 100 ms later.
    assert_eq!(ended, ms(2150));
    // Each has sent a request every 40 ms since 0.1 s, which takes 500 ms. What
    // the target has seen, but not answered when the test ends, is abandoned.
    let result = leader.get_result(&id).unwrap();
    let totals = &result.figures.totals;
    let (finished, abandoned) = (totals.total_requests, totals.abandoned_requests);
    assert_eq!((finished, abandoned), (2 * 39, Some(2 * 10)));
    for agent in &cluster.agents {
        let test = agent.runner.latest();
        assert_eq!(test.sent, 49);
        let told = [
            Told::Rate(25.0),
            Told::Rate(25.0),
            Told::Stop,
            Told::Stop,
            Told::StopNow,
        ];
        assert_eq!(test.told, told);
        assert_eq!(cluster.state_of(agent), "idle");
    }
    // This was not the test that somebody wanted to know about.
    let verdict = result.verdict.unwrap();
    assert!(verdict.criteria[0].met && !verdict.passed, "{verdict:?}");
}

#[test]
fn a_restarted_leader_continues_with_the_queue() {
    let cluster = Cluster::of(1);
    let dir = tempfile::tempdir().unwrap();
    let before = open_queue(dir.path());
    let ids: Vec<TestId> = (0..3)
        .map(|_| before.enqueue(submitted(), &operator()).unwrap())
        .collect();
    before.cancel(&ids[1], &operator()).unwrap();
    drop(before);
    // What a crash leaves behind while a test runs.
    let path = dir.path().join(format!("{}.json", ids[0]));
    let entry = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, entry.replace("\"queued\"", "\"running\"")).unwrap();

    let after = open_queue(dir.path());
    let interrupted = after.get_info(&ids[0]).unwrap();
    assert_eq!(interrupted.status, TestStatus::Failed);
    assert!(interrupted.error.unwrap().contains("leader ended"));
    cluster.lead(&after);
    let (info, ended) = cluster.end_of(&after, &ids[2]);
    assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
    assert_eq!((ended, requests(&after, &ids[2])), (ms(1100), 50));
    // The agent has got nothing else.
    assert_eq!(cluster.agents[0].runner.tests().len(), 1);

    let list = open_queue(dir.path()).list();
    let list: Vec<_> = list.into_iter().map(|i| (i.id, i.status)).collect();
    use TestStatus::*;
    let expected: Vec<_> = ids
        .into_iter()
        .zip([Failed, Cancelled, Completed])
        .collect();
    assert_eq!(list, expected);
}

/// The agent goes on for a while after its leader is gone.
#[test]
fn a_restarted_leader_frees_the_agents_from_its_interrupted_test() {
    let cluster = Cluster::of(1);
    let agent = &cluster.agents[0];
    let dir = tempfile::tempdir().unwrap();
    let before = open_queue(dir.path());
    let endless = TestConfig {
        duration: Duration::from_secs(300),
        ..submitted()
    };
    let first = before.enqueue(endless, &operator()).unwrap();
    let second = before.enqueue(submitted(), &operator()).unwrap();
    let leader = cluster.lead(&before);
    cluster.world.sleep(ms(550));
    cluster.kill(leader);
    drop(before);
    cluster.world.sleep(ms(1000));
    assert_eq!(cluster.state_of(agent), "running");
    // Nobody has told it anything since the start.
    assert_eq!(agent.runner.latest().told, [Told::Rate(50.0)]);

    let after = open_queue(dir.path());
    cluster.lead(&after);
    assert_eq!(after.get_info(&first).unwrap().status, TestStatus::Failed);
    let (info, ended) = cluster.end_of(&after, &second);
    assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
    // The new leader stops the old test first, which takes no time, as no
    // request of it is on its way.
    assert_eq!(ended, ms(1550 + 100 + 1000));
    assert_eq!(requests(&after, &second), 50);
    let tests = agent.runner.tests();
    let [interrupted, next] = &tests[..] else {
        panic!("{tests:?}");
    };
    // One every 20 ms from 0.1 s until it was stopped at 1.55 s.
    assert_eq!(interrupted.sent, 73);
    assert_eq!(interrupted.told, [Told::Rate(50.0), Told::Stop]);
    assert_eq!(next.sent, 50);
}

/// The leader may have been restarted to forbid something.
#[test]
fn a_restarted_leader_checks_queued_tests_again() {
    let dir = tempfile::tempdir().unwrap();
    let before = open_queue(dir.path());
    let polls = before
        .enqueue(
            TestConfig {
                external_metrics: Some(MetricsSource {
                    url: "http://127.0.0.1:1/".into(),
                    field: "load".into(),
                }),
                ..submitted()
            },
            &operator(),
        )
        .unwrap();
    let plain = before.enqueue(submitted(), &operator()).unwrap();
    drop(before);

    let store = ResultStore::open(dir.path(), 10).unwrap();
    let after = TestQueue::with_policy(store, SubmissionPolicy::for_leader(None, false));
    let info = after.get_info(&polls).unwrap();
    assert_eq!(info.status, TestStatus::Failed);
    assert!(info.error.unwrap().contains("external metrics"));
    let info = after.get_info(&plain).unwrap();
    assert_eq!(info.status, TestStatus::Queued, "{:?}", info.error);
}

#[test]
fn the_leader_judges_the_result_of_all_agents() {
    let cluster = Cluster::of(2);
    let (_dir, leader) = queue();
    cluster.lead(&leader);
    // Each agent alone sends 25.
    for (criterion, passed) in [("requests >= 40", true), ("requests < 40", false)] {
        let test = TestConfig {
            criteria: vec![criterion.parse().unwrap()],
            ..submitted()
        };
        let submitted_at = cluster.world.elapsed();
        let id = leader.enqueue(test, &operator()).unwrap();
        let (info, ended) = cluster.end_of(&leader, &id);
        assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
        assert_eq!(ended - submitted_at, ms(1100));
        let result = leader.get_result(&id).unwrap();
        assert_eq!(result.figures.totals.total_requests, 50);
        let sent: Vec<_> = result
            .agents
            .unwrap()
            .iter()
            .map(|agent| agent.figures.totals.total_requests)
            .collect();
        assert_eq!(sent, [25, 25]);
        let verdict = result.verdict.unwrap();
        assert_eq!(verdict.passed, passed, "{verdict:?}");
        assert_eq!(verdict.criteria[1].actual, Some(50.0));
    }
}

#[test]
fn a_running_test_is_stored_as_running() {
    let cluster = Cluster::of(1);
    let (_dir, leader) = queue();
    let id = leader.enqueue(submitted(), &operator()).unwrap();
    cluster.lead(&leader);
    let status = || leader.get_info(&id).unwrap().status;
    // From the moment at which the leader takes it from the queue.
    assert_eq!(
        cluster.world.until(|| status() == TestStatus::Running),
        Duration::ZERO
    );
    // Before anything happens, and not only in memory.
    assert_eq!(
        leader.get_entry(&id).unwrap().info.status,
        TestStatus::Running
    );
    let (info, ended) = cluster.end_of(&leader, &id);
    assert_eq!((info.status, ended), (TestStatus::Completed, ms(1100)));
}

#[test]
fn a_test_that_cannot_be_stored_is_not_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let leader = open_queue(&results);
    std::fs::remove_dir_all(&results).unwrap();
    let error = leader.enqueue(submitted(), &operator()).unwrap_err();
    assert!(error.to_string().contains("cannot store"), "{error}");
    assert!(leader.list().is_empty());
}

/// Otherwise the next leader would run it again.
#[test]
fn a_test_whose_start_cannot_be_stored_is_not_started() {
    let cluster = Cluster::of(1);
    let dir = tempfile::tempdir().unwrap();
    let leader = open_queue(dir.path());
    let first = leader.enqueue(submitted(), &operator()).unwrap();
    let second = leader.enqueue(submitted(), &operator()).unwrap();
    fill_disk(dir.path(), &first);
    cluster.lead(&leader);
    let (info, ended) = cluster.end_of(&leader, &first);
    assert_eq!((info.status, ended), (TestStatus::Failed, Duration::ZERO));
    assert!(info.error.unwrap().contains("not started"));
    assert!(info.not_stored.is_some());
    assert!(leader.get_entry(&first).unwrap().config.duration == Duration::from_secs(1));
    // The others do not have to suffer from that.
    let (info, ended) = cluster.end_of(&leader, &second);
    assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
    assert_eq!(ended, ms(1100));
    // The agent has only got the second one.
    let tests = cluster.agents[0].runner.tests();
    let sent: Vec<u64> = tests.iter().map(|test| test.sent).collect();
    assert_eq!((sent, requests(&leader, &second)), (vec![50], 50));

    let after = open_queue(dir.path());
    assert_eq!(ids(&after), [second]);
}

#[test]
fn a_cancelled_test_does_not_run_later_whether_that_can_be_stored_or_not() {
    let dir = tempfile::tempdir().unwrap();
    let leader = open_queue(dir.path());
    let id = leader.enqueue(submitted(), &operator()).unwrap();
    fill_disk(dir.path(), &id);
    let cancelled = leader.cancel(&id, &operator());
    assert_eq!(cancelled, Ok(CancelResult::Cancelled));
    let info = leader.get_info(&id).unwrap();
    assert_eq!(info.status, TestStatus::Cancelled);
    assert!(info.not_stored.is_some());
    assert_eq!(
        leader.cancel(&id, &operator()),
        Ok(CancelResult::AlreadyDone(TestStatus::Cancelled))
    );
    assert!(ids(&open_queue(dir.path())).is_empty());

    // Its file can neither be replaced nor removed.
    let id = leader.enqueue(submitted(), &operator()).unwrap();
    let file = dir.path().join(format!("{id}.json"));
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let Ok(CancelResult::NotForGood(why)) = leader.cancel(&id, &operator()) else {
        panic!("the client is not told");
    };
    assert!(why.contains("started again"), "{why}");
    let info = leader.get_info(&id).unwrap();
    assert_eq!(info.status, TestStatus::Cancelled);
    assert_eq!(info.not_stored, Some(why));
}

/// It must not look as if it was still running.
#[test]
fn an_interrupted_test_has_failed_even_if_that_cannot_be_stored() {
    let dir = tempfile::tempdir().unwrap();
    let before = open_queue(dir.path());
    let id = before.enqueue(submitted(), &operator()).unwrap();
    drop(before);
    let path = dir.path().join(format!("{id}.json"));
    let entry = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, entry.replace("\"queued\"", "\"running\"")).unwrap();
    fill_disk(dir.path(), &id);
    let info = open_queue(dir.path()).get_info(&id).unwrap();
    assert_eq!(info.status, TestStatus::Failed);
    assert!(info.not_stored.is_some());
}

/// Also before the coordinator knows that it is cancelled: here, it waits for an
/// agent that does not answer.
#[test]
fn a_cancelled_test_takes_no_changes_from_then_on() {
    let cluster = Cluster::of(0);
    let agent = cluster.silent_place();
    let (_dir, leader) = queue();
    let test = TestConfig {
        targets: vec![TARGET.into()],
        ..Default::default()
    };
    let id = leader.enqueue_own(test).unwrap();
    cluster.lead_at(&leader, vec![agent.clone()]);
    let status = || leader.get_info(&id).unwrap().status;
    assert_eq!(
        cluster.world.until(|| status() == TestStatus::Running),
        Duration::ZERO
    );
    assert_eq!(leader.send_hold(&id, 5.0, &operator()), Ok(()));
    // The scheduler has no turn in between.
    assert_eq!(leader.cancel_own(&id), CancelResult::Stopping);
    assert_eq!(
        leader.send_hold(&id, 5.0, &operator()),
        Err(NotSent::Ending)
    );

    // The coordinator gives the agent as long as it gives any agent to say who it is.
    let (info, ended) = cluster.end_of(&leader, &id);
    assert_eq!((info.status, ended), (TestStatus::Cancelled, ms(5000)));
    assert_eq!(
        info.error.unwrap(),
        format!("1 of 1 agents cannot take part in the test: {agent}: no answer within 5s")
    );
}

/// Whoever can use an agent also finds out the IDs of the tests there. An agent only takes
/// the same one twice if there was another one in between.
#[test]
fn the_id_of_a_test_does_not_hide_that_somebody_else_uses_an_agent() {
    let cluster = Cluster::of(1);
    let (_dir, leader) = queue();
    cluster.lead(&leader);
    let run = || {
        let id = leader.enqueue(submitted(), &operator()).unwrap();
        let (info, _) = cluster.end_of(&leader, &id);
        assert_eq!(info.status, TestStatus::Completed, "{:?}", info.error);
        let mut agents = leader.get_result(&id).unwrap().agents.unwrap();
        let mut warnings = agents.remove(0).figures.warnings;
        warnings.retain(|warning| warning.contains("last used"));
        warnings
    };
    assert_eq!(run(), Vec::<String>::new());

    let addrs = cluster.addrs();
    let known = cluster.world.run(cluster.client().describe(&addrs[0]));
    let known = known.unwrap().last_uses[0].test.clone().unwrap();
    let another = TestRef {
        test_id: "another".into(),
        ..known.clone()
    };
    for test in [&another, &known] {
        let config = TestConfig {
            duration: Duration::from_secs(1),
            ..config(RateConfig::Static { rps: 20.0 })
        };
        let client = cluster.client();
        let mut thief = DistributedCoordinator::new(client, addrs.clone(), config, test.clone());
        let result = cluster.world.run(thief.run()).unwrap();
        assert_eq!((result.error, result.tally.counts.requests), (None, 20));
    }
    let [warning] = &run()[..] else {
        panic!("nobody has noticed the test {}", known.test_id);
    };
    // It begins with the time, by the clock of the machine, and who that leader is.
    let (who, what) = warning.split_once(" from ").unwrap();
    assert!(who.starts_with("last used at "), "{warning}");
    assert_eq!(
        what,
        format!(
            "127.0.0.1, {known}. That is the name of this leader, which did not start that test \
             at that time. 'netanvil-cli leader' on the same machine has the same name. If \
             nobody has done that on purpose, somebody else has a copy of the key of this \
             leader: see REVOKING in netanvil-cli-certs(1)"
        )
    );
    assert_eq!(run(), Vec::<String>::new());
}
