//! What the threads of a test do and what the log says, for somebody who looks at them
//! from far away.
//!
//! The leader asks with each request for a report, as long as anybody looks. Then the
//! thread that controls the test adds up what each worker does, see [`Onlooker`], and
//! another one asks the kernel about the threads. That one is less important than all
//! others, so nobody waits for it for long: what comes too late for an answer is part of
//! the next. If nobody asks, there is none of this.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use netanvil_api::observe::{keep_off, Interval, Threads};
use netanvil_core::placement::CoreLayout;
use netanvil_core::{ProgressUpdate, WorkersObserver, WorkersUpdate};
use netanvil_proto::cluster::{Details, DetailsRequest};
use netanvil_proto::live::{Connections, Thread};
use netanvil_proto::log::Log;
use netanvil_runner::Machine;
use netanvil_types::TestConfig;

use crate::progress::Recorder;

/// How long after a question somebody is still interested. The leader asks more often.
const INTEREST: Duration = Duration::from_secs(10);
/// How long a report waits for what is new about the threads. The leader waits for it
/// before it changes the rate.
const PATIENCE: Duration = Duration::from_millis(20);
/// About how much of the log is in one report.
const MAX_BYTES: usize = 64 * 1024;

/// Knows more about a test than its reports say.
#[derive(Clone)]
pub(crate) struct Insight(Arc<Inner>);

struct Inner {
    machine: Machine,
    /// Of each worker, and how many of them this machine allows.
    connections: Connections,
    allowed_connections: Option<u64>,
    log: Option<Arc<Log>>,
    /// The last line before this test.
    last_line: u64,
    created: Instant,
    /// Milliseconds from then until somebody asked the last time, and 0 before that.
    asked: AtomicU64,
    /// Which CPUs matter for the test.
    layout: OnceLock<CoreLayout>,
    /// What the workers did since that was looked at the last time.
    interval: Mutex<Option<Interval>>,
    /// Looks at the threads, unless nobody has asked for a while.
    helper: Mutex<Option<Helper>>,
}

struct Helper {
    questions: Sender<Question>,
    /// Those that came too late are still in there.
    answers: flume::Receiver<Answer>,
    last: u64,
}

struct Question {
    number: u64,
    closely: bool,
}

struct Answer {
    /// That of the question.
    number: u64,
    threads: Vec<Thread>,
}

impl Insight {
    /// For a test that is going to run on this machine.
    pub fn new(machine: Machine, config: &TestConfig, log: Option<Arc<Log>>) -> Self {
        let allowed_connections = netanvil_runner::allowed_connections(&machine, config);
        Self(Arc::new(Inner {
            machine,
            connections: Connections::new(config).up_to(allowed_connections),
            allowed_connections,
            last_line: log.as_ref().map_or(0, |log| log.last()),
            log,
            created: Instant::now(),
            asked: AtomicU64::new(0),
            layout: OnceLock::new(),
            interval: Mutex::new(None),
            helper: Mutex::new(None),
        }))
    }

    pub fn set_layout(&self, layout: &CoreLayout) {
        let _ = self.0.layout.set(layout.clone());
    }

    /// Is going to be told about the workers.
    pub fn onlooker(&self, recorder: Rc<Recorder>) -> Onlooker {
        Onlooker {
            recorder,
            insight: self.clone(),
            kept: Rc::default(),
        }
    }

    /// The window that a report is about has to be looked up after this: then it is never
    /// from before what the threads did.
    pub async fn answer(&self, request: &DetailsRequest) -> Details {
        let now = self.0.created.elapsed().as_millis() as u64;
        self.0.asked.store(now.max(1), Relaxed);
        let after = request.lines_after.unwrap_or(self.0.last_line);
        let lines = self.0.log.as_ref().map(|log| log.after(after, MAX_BYTES));
        Details {
            threads: self.threads(request.closely).await,
            lines: lines.unwrap_or_default(),
        }
    }

    async fn threads(&self, closely: bool) -> Vec<Thread> {
        let Some((number, answers)) = self.ask(closely) else {
            return Vec::new();
        };
        let deadline = tokio::time::Instant::now() + PATIENCE;
        let mut threads = Vec::new();
        while let Ok(Ok(answer)) = tokio::time::timeout_at(deadline, answers.recv_async()).await {
            if !answer.threads.is_empty() {
                threads = answer.threads;
            }
            if answer.number == number {
                break;
            }
        }
        threads
    }

    /// Returns the number of the question.
    fn ask(&self, closely: bool) -> Option<(u64, flume::Receiver<Answer>)> {
        let mut helper = self.0.helper.lock().unwrap();
        if let Some(helper) = &mut *helper {
            let number = helper.last + 1;
            if helper.questions.send(Question { number, closely }).is_ok() {
                helper.last = number;
                return Some((number, helper.answers.clone()));
            }
        }
        // Nobody has asked for a while. What was measured until then is about another
        // time than what the helper is going to see.
        self.0.interval.lock().unwrap().take();
        let (questions, asked) = channel();
        let (tell, answers) = flume::unbounded();
        let inner = self.0.clone();
        let started = std::thread::Builder::new()
            .name("netanvil-watch".into())
            .spawn(move || inner.look(&asked, &tell));
        if let Err(e) = started {
            tracing::warn!("cannot look at the threads of the test: {e}");
            return None;
        }
        // It has nothing to say yet.
        *helper = Some(Helper {
            questions,
            answers,
            last: 0,
        });
        None
    }

    fn is_wanted(&self) -> bool {
        let asked = Duration::from_millis(self.0.asked.load(Relaxed));
        !asked.is_zero() && self.0.created.elapsed().saturating_sub(asked) < INTEREST
    }
}

impl Inner {
    /// Answer until there are no more questions for a while.
    fn look(&self, questions: &Receiver<Question>, answers: &flume::Sender<Answer>) {
        step_back();
        let machine = self.machine.clone();
        let mut threads = Threads::new(self.connections, move || machine.quota_used_up());
        threads.begin();
        let (mut has_place, mut has_looked) = (false, false);
        while let Ok(Question { number, closely }) = questions.recv_timeout(INTEREST) {
            if let Some(layout) = self.layout.get().filter(|_| !has_place) {
                keep_off(None, layout);
                has_place = true;
            }
            let interval = self.interval.lock().unwrap().take();
            let threads = match interval {
                Some(interval) => {
                    has_looked = true;
                    threads.look(&interval, closely)
                }
                None => {
                    // The test, or its first interval, has not even begun.
                    if !has_looked {
                        threads.begin();
                    }
                    Vec::new()
                }
            };
            if answers.send(Answer { number, threads }).is_err() {
                return;
            }
        }
    }
}

/// This thread is less important than everything else here, whoever has started it.
fn step_back() {
    #[cfg(target_os = "linux")]
    // SAFETY: the pointer is valid. Both only change this thread.
    unsafe {
        let normal = libc::sched_param { sched_priority: 0 };
        libc::sched_setscheduler(0, libc::SCHED_OTHER, &normal);
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
    }
}

/// Is told about the workers in the thread that controls the test, and never waits there.
#[derive(Clone)]
pub(crate) struct Onlooker {
    recorder: Rc<Recorder>,
    insight: Insight,
    /// What is not handed over yet.
    kept: Rc<RefCell<Option<Interval>>>,
}

impl Onlooker {
    /// Publish the window, and only then what the threads did in it.
    pub fn on_progress(&self, update: &ProgressUpdate) {
        self.recorder.on_progress(update);
        let Some(all) = self.kept.take() else { return };
        match self.insight.0.interval.try_lock() {
            Ok(mut interval) => match &mut *interval {
                Some(interval) => interval.merge(all),
                None => *interval = Some(all),
            },
            // Whoever has it may have to wait for a CPU. There is a next time.
            Err(_) => *self.kept.borrow_mut() = Some(all),
        }
    }
}

impl WorkersObserver for Onlooker {
    fn is_interested(&self) -> bool {
        self.insight.is_wanted()
    }

    fn update(&mut self, update: &WorkersUpdate) {
        let allowed = self.insight.0.allowed_connections;
        self.recorder.on_workers(update, allowed);
        let mut kept = self.kept.borrow_mut();
        match &mut *kept {
            _ if update.workers.is_empty() => *kept = None,
            Some(kept) => kept.merge(update.into()),
            None => *kept = Some(update.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::report;
    use crate::lifecycle::{Agent, By};
    use crate::progress::{tests::update, Progress};
    use axum::extract::State;
    use netanvil_certs::testing;
    use netanvil_core::{Stretch, WorkerWindow};
    use netanvil_proto::cluster::{ReportRequest, TestRef};
    use netanvil_proto::live::Role;
    use netanvil_proto::log::Level;
    use netanvil_serve::{Kind, Port};
    use netanvil_types::{NodeId, ProtocolConfig, RateConfig, TestConfig};

    /// A test with two workers. There are none of its threads in this process.
    struct Test {
        insight: Insight,
        progress: Progress,
        onlooker: Onlooker,
        runtime: tokio::runtime::Runtime,
    }

    impl Test {
        fn new(log: Option<Arc<Log>>) -> Self {
            Self::of(&TestConfig::default(), log)
        }

        fn of(config: &TestConfig, log: Option<Arc<Log>>) -> Self {
            let insight = Insight::new(Machine::this(), config, log);
            let progress = Progress::default();
            let recorder = Rc::new(progress.recorder());
            let runtime = tokio::runtime::Builder::new_current_thread();
            Self {
                onlooker: insight.onlooker(recorder),
                insight,
                progress,
                runtime: { runtime }.enable_all().build().unwrap(),
            }
        }

        /// A second in which each worker drops that many requests.
        fn tick(&mut self, dropped: u64) {
            self.observe(dropped);
            self.onlooker.on_progress(&update(1));
        }

        /// The first half of a tick.
        fn observe(&mut self, dropped: u64) {
            let worker = WorkerWindow {
                dropped,
                ..Default::default()
            };
            let workers = match self.onlooker.is_interested() {
                true => vec![worker; 2],
                false => Vec::new(),
            };
            let second = Stretch {
                length: Duration::from_secs(1),
                due: 200.0,
            };
            self.onlooker.update(&WorkersUpdate {
                is_first: false,
                time: second,
                reported: second,
                handed_out: 200,
                dropped: 0,
                silent: &vec![None; workers.len()],
                workers: &workers,
            });
        }

        fn ask(&self, lines_after: Option<u64>) -> Details {
            let request = DetailsRequest {
                lines_after,
                closely: false,
            };
            self.runtime.block_on(self.insight.answer(&request))
        }

        /// What the next answer with threads says about the drops of a worker, per second.
        fn dropped(&self) -> f64 {
            let give_up = Instant::now() + Duration::from_secs(60);
            let threads = loop {
                let threads = self.ask(None).threads;
                if !threads.is_empty() {
                    break threads;
                }
                assert!(Instant::now() < give_up, "no answer");
            };
            assert_eq!(threads.len(), 3);
            assert_eq!(threads[2].role, Role::Worker(1));
            let failed = threads[2].figures.failed.clone().unwrap();
            failed.of(netanvil_proto::live::Kind::Dropped).per_sec
        }
    }

    /// The leader does not know the limits of this machine.
    #[test]
    fn a_report_says_how_many_connections_there_can_be() {
        let config = TestConfig {
            cores: 2,
            protocol: Some(ProtocolConfig::Tcp(Default::default())),
            ..Default::default()
        };
        let mut test = Test::of(&config, None);
        test.tick(0);
        let load = test.progress.latest().unwrap().load.unwrap();
        assert!(load.connections.is_some());
        assert_eq!(
            load.connections,
            netanvil_runner::allowed_connections(&Machine::this(), &config)
        );
    }

    #[test]
    fn whoever_asks_learns_what_the_threads_do() {
        let mut test = Test::new(None);
        // Nobody has asked yet.
        test.tick(1_000);
        assert!(test.onlooker.insight.0.helper.lock().unwrap().is_none());
        assert_eq!(test.ask(None), Details::default());
        test.tick(10);
        // Several windows can pass between two questions.
        test.tick(30);
        assert_eq!(test.dropped(), 20.0);
        test.tick(6);
        assert_eq!(test.dropped(), 6.0);
        // There is nothing new.
        assert_eq!(test.ask(None).threads, []);
    }

    /// Otherwise, an answer could have the threads, but not the window that they go with.
    #[test]
    fn a_window_is_known_before_what_the_threads_did_in_it() {
        let mut test = Test::new(None);
        test.ask(None);
        let is_known = |test: &Test| test.insight.0.interval.lock().unwrap().is_some();
        test.observe(10);
        assert!(!is_known(&test));
        test.onlooker.on_progress(&update(1));
        assert!(is_known(&test));
        assert_eq!(test.dropped(), 10.0);
    }

    /// While an answer waits for what the threads did, a window can end.
    #[test]
    fn a_report_has_the_window_that_its_threads_go_with() {
        let test = Test::new(None);
        let owner = TestRef {
            test_id: "t".into(),
            leader_id: "l".into(),
        };
        let config = TestConfig {
            targets: vec!["http://127.0.0.1:9".into()],
            rate: RateConfig::Static { rps: 0.0 },
            ..Default::default()
        };
        let by = By {
            leader: testing::machine().caller(Port::Agent, Kind::Leader, "leader1"),
            address: "127.0.0.1".parse().unwrap(),
        };
        let (id, tls) = (NodeId("a".into()), testing::access(Kind::Agent).tls);
        let agent = Agent::new(id, "127.0.0.1:1".into(), 1, Duration::from_secs(60), tls);
        let request = ReportRequest {
            test: owner.clone(),
            heard_ms: 0,
            details: Some(DetailsRequest::default()),
        };
        let ask = || {
            let body = serde_json::to_vec(&request).unwrap();
            let leader = by.leader.clone();
            Box::pin(report(State(agent.clone()), leader, body.into()))
        };
        test.runtime.block_on(async {
            let (load, lease) = (config.planned_load(), Duration::from_secs(600));
            let prepared = agent.prepare(config, load, owner, lease, &by);
            assert!(prepared.is_ok());
            // From now on, there is a thread that looks.
            assert!(ask().await.unwrap().0.window.is_none());
        });
        let (insight, recorder) = {
            let node = agent.lock();
            let test = node.test.as_ref().unwrap();
            (test.insight.clone(), test.progress.recorder())
        };
        let reading = insight.0.interval.lock().unwrap();
        let mut answer = ask();
        test.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = &mut answer => panic!("it did not wait"),
                () = std::future::ready(()) => {}
            }
        });
        recorder.on_progress(&update(1));
        drop(reading);
        let answer = test.runtime.block_on(answer).unwrap().0;
        assert!(answer.window.is_some());
        agent.lock().test.as_mut().unwrap().stop_now();
    }

    /// The thread that controls the test does not wait for the one that looks, and
    /// neither does the leader.
    #[test]
    fn nobody_waits_for_whoever_looks() {
        let mut test = Test::new(None);
        test.ask(None);
        test.tick(10);
        let inner = test.insight.0.clone();
        let reading = inner.interval.lock().unwrap();
        test.tick(20);
        assert_eq!(test.ask(None).threads, []);
        test.tick(30);
        assert_eq!(test.ask(None).threads, []);
        drop(reading);
        // Nothing of it is lost: the last two windows are handed over with the next.
        let first = test.dropped();
        test.tick(40);
        assert_eq!((first, test.dropped()), (10.0, 30.0));
    }

    #[test]
    fn the_log_of_a_test_comes_in_parts() {
        let log = Arc::new(Log::new(1_000));
        log.write(Level::Info, None, "an earlier test".into());
        let test = Test::new(Some(log.clone()));
        assert_eq!(test.ask(None).lines, []);
        let text = |n: u64| format!("{n} {}", "x".repeat(900));
        (0..100).for_each(|n| log.write(Level::Warn, None, text(n)));
        let (mut lines, mut last) = (Vec::new(), None);
        loop {
            let next = test.ask(last).lines;
            let Some(line) = next.last() else { break };
            last = Some(line.number);
            assert!(next.len() < 80, "{}", next.len());
            lines.extend(next.into_iter().map(|line| line.text));
        }
        assert!(lines.into_iter().eq((0..100).map(text)));
    }
}
