//! The view of a test on this machine.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_api::observe::{keep_off, Interval, Threads};
use netanvil_core::{ProgressUpdate, WorkerCommand, WorkersObserver, WorkersUpdate};
use netanvil_dashboard::model::THIS_MACHINE;
use netanvil_dashboard::{App, Command, CtrlC, Source};
use netanvil_proto::live::{
    About, Connections, Control, Figures, Measured, Node, Phase, Role, Signals, Snapshot, State,
    Thread,
};
use netanvil_proto::log::Log;
use netanvil_runner::{Hooks, Machine};
use netanvil_types::target::Targets;
use netanvil_types::{
    ControllerView, Counts, HoldCommand, MetricsSummary, SaturationInfo, TestConfig,
};

use super::{note, without_view, IsOpen, Output, View, ENDS};

/// The side of the thread that controls the test.
pub struct Teller {
    news: Sender,
    interval: Rc<RefCell<Option<Interval>>>,
    /// The test does not start if nobody waits for this.
    _ready: flume::Receiver<()>,
}

/// Never waits.
#[derive(Clone)]
struct Sender {
    news: SyncSender<News>,
    /// How many times there was no room.
    lost: Arc<AtomicU64>,
    is_open: IsOpen,
}

enum News {
    Tick(Box<Tick>),
    /// What the test sends to from now on.
    Targets(Vec<String>),
    /// The test sends no more requests.
    Draining(Instant),
}

/// What a test says at a tick.
struct Tick {
    at: Instant,
    elapsed: Duration,
    interval: Interval,
    totals: Counts,
    dropped: u64,
    window: MetricsSummary,
    saturation: SaturationInfo,
}

impl Tick {
    fn new(interval: Interval, update: &ProgressUpdate) -> Self {
        Self {
            at: Instant::now(),
            elapsed: update.elapsed,
            interval,
            totals: update.counts,
            dropped: update.backpressure_drops,
            window: update.window.clone(),
            saturation: update.saturation.clone(),
        }
    }
}

/// It is called like its target.
fn about(config: &TestConfig) -> About {
    About::new(config, None, false)
}

/// Show the view, if that is possible, and connect it with the test that these `hooks`
/// are for. `commands` reach the test.
pub fn show(
    config: &TestConfig,
    commands: flume::Sender<WorkerCommand>,
    log: Arc<Log>,
    hooks: Hooks,
) -> (Option<(View, Teller)>, Hooks) {
    let (sender, news) = sync_channel(64);
    let output = Output::new(log);
    let is_open = output.is_open.clone();
    let sender = Sender {
        news: sender,
        lost: Arc::new(AtomicU64::new(0)),
        is_open: is_open.clone(),
    };
    let (is_ready, ready) = flume::bounded(1);
    let machine = Machine::this();
    // The thread of the view may not know how many workers there are.
    let allowed_connections = netanvil_runner::allowed_connections(&machine, config);
    let connections = Connections::new(config).up_to(allowed_connections);
    let source = Local {
        news,
        lost: sender.lost.clone(),
        ready: ready.clone(),
        commands,
        controller: None,
        config: config.clone(),
        allowed_connections,
        output,
        threads: Threads::new(connections, move || machine.quota_used_up()),
        snapshots: Snapshots::new(config.warmup_duration, connections),
    };
    let view = match View::show(about(config), CtrlC::Interrupt, &ENDS, is_open, source) {
        Ok(view) => view,
        Err(why) => {
            without_view(&why);
            return (None, hooks);
        }
    };
    let (thread, interval) = (view.thread_id(), Rc::default());
    let onlooker = Onlooker {
        news: sender.clone(),
        interval: Rc::clone(&interval),
    };
    let on_drain = sender.clone();
    let hooks = hooks
        .ready(is_ready)
        .on_layout(move |layout| keep_off(Some(thread), layout))
        .on_drain(move || on_drain.send(News::Draining(Instant::now())))
        .watch_workers(onlooker);
    let teller = Teller {
        news: sender,
        interval,
        _ready: ready,
    };
    (Some((view, teller)), hooks)
}

impl Teller {
    /// Hand over what is new. Returns false if nobody looks any more.
    pub fn tell(&self, update: &ProgressUpdate) -> bool {
        let interval = self.interval.take();
        if !self.news.is_open.load(Relaxed) {
            return false;
        }
        if let Some(interval) = interval {
            let tick = Tick::new(interval, update);
            self.news.send(News::Tick(Box::new(tick)));
        }
        true
    }
}

impl Sender {
    fn send(&self, news: News) {
        if self.news.try_send(news).is_err() {
            self.lost.fetch_add(1, Relaxed);
        }
    }
}

/// Keeps what the workers did until the rest is known.
struct Onlooker {
    news: Sender,
    interval: Rc<RefCell<Option<Interval>>>,
}

impl WorkersObserver for Onlooker {
    fn is_interested(&self) -> bool {
        self.news.is_open.load(Relaxed)
    }

    fn update(&mut self, update: &WorkersUpdate) {
        if !update.workers.is_empty() {
            *self.interval.borrow_mut() = Some(update.into());
        }
    }

    fn new_targets(&mut self, targets: &Targets) {
        self.news.send(News::Targets(targets.names().to_vec()));
    }
}

/// The side of the view.
struct Local {
    news: Receiver<News>,
    lost: Arc<AtomicU64>,
    ready: flume::Receiver<()>,
    commands: flume::Sender<WorkerCommand>,
    /// Where the controller is going to say how it is.
    controller: Option<flume::Receiver<ControllerView>>,
    config: TestConfig,
    /// How many each worker can have on this machine, whatever the targets are.
    allowed_connections: Option<u64>,
    output: Output,
    threads: Threads,
    snapshots: Snapshots,
}

impl Local {
    fn ask_controller(&mut self) {
        let (response_tx, answer) = flume::bounded(1);
        let question = WorkerCommand::ControllerInBrief { response_tx };
        self.controller = self.commands.send(question).is_ok().then_some(answer);
    }

    fn take_news(&mut self, app: &mut App) -> bool {
        let mut is_new = false;
        if self.snapshots.count == 0 && self.ready.try_recv().is_ok() {
            self.threads.begin();
            app.model.push(self.snapshots.first(), Instant::now());
            self.ask_controller();
            is_new = true;
        }
        let news: Vec<_> = self.news.try_iter().collect();
        let last = news.iter().rposition(|news| matches!(news, News::Tick(_)));
        for (i, news) in news.into_iter().enumerate() {
            is_new = true;
            match news {
                News::Tick(tick) => {
                    // The kernel only tells what happened until now.
                    let threads = match last == Some(i) && !self.snapshots.is_draining {
                        true => {
                            let closely = app.place.thread().is_some();
                            self.threads.look(&tick.interval, closely)
                        }
                        false => Vec::new(),
                    };
                    app.model.push(self.snapshots.next(&tick, threads), tick.at);
                    self.ask_controller();
                }
                News::Targets(targets) => {
                    self.config.targets = targets;
                    let connections = Connections::new(&self.config);
                    let connections = connections.up_to(self.allowed_connections);
                    self.snapshots.set_connections(connections);
                    self.threads.set_connections(connections);
                    app.model.describe(about(&self.config));
                }
                News::Draining(at) => {
                    if let Some(snapshot) = self.snapshots.draining(at) {
                        app.model.push(snapshot, at);
                    }
                }
            }
        }
        let lost = self.lost.swap(0, Relaxed);
        if lost > 0 {
            let text = format!("(figures of {lost} intervals are missing: the view was too slow)");
            app.model.write(note(text), Instant::now());
        }
        is_new
    }
}

impl Source for Local {
    fn update(&mut self, app: &mut App) -> bool {
        let mut is_new = self.take_news(app);
        if let Some(answer) = self.controller.as_ref().map(|c| c.try_recv()) {
            if let Ok(view) = &answer {
                let (control, held) = Control::of(view, &self.config.rate);
                app.model.set_control(Some(control.clone()), held);
                (self.snapshots.control, self.snapshots.held) = (Some(control), held);
                is_new = true;
            }
            if !matches!(answer, Err(flume::TryRecvError::Empty)) {
                self.controller = None;
            }
        }
        // Afterwards, because the time in the log is that of the test.
        self.output.take_in(app) || is_new
    }

    fn tell(&mut self, command: Command) {
        self.output.told(command);
        // It fails if the test has just ended.
        let _ = self.commands.send(match command {
            Command::Hold(rate) => WorkerCommand::Hold(HoldCommand::Hold(rate)),
            Command::Release => WorkerCommand::Hold(HoldCommand::Release),
            Command::Stop => WorkerCommand::Stop,
            Command::StopNow => WorkerCommand::StopNow,
        });
        self.ask_controller();
    }

    fn interrupted(&mut self) {
        self.output.is_ending = true;
    }

    fn left(&mut self) {
        self.output.left();
    }

    fn stood_still(&mut self, time: Duration) {
        tracing::warn!(
            "the whole test stood still for {:.1} s, because this program was stopped",
            time.as_secs_f64()
        );
    }

    fn cover(&mut self) {
        self.output.cover();
    }

    fn uncover(&mut self) {
        self.output.uncover();
    }
}

/// Makes snapshots of what the test says.
struct Snapshots {
    warmup: Duration,
    /// Of each worker.
    connections: Connections,
    count: u64,
    /// When the test began to send, and the latest state of it.
    began: Option<Instant>,
    is_draining: bool,
    in_flight: Option<u64>,
    /// How many requests still have to end before all are for the present targets.
    for_others: u64,
    /// What the controller has said last. It answers a little later than there are new
    /// figures, and until then, this is the best that is known.
    control: Option<Control>,
    held: Option<f64>,
}

impl Snapshots {
    fn new(warmup: Option<Duration>, connections: Connections) -> Self {
        Self {
            warmup: warmup.unwrap_or_default(),
            connections,
            count: 0,
            began: None,
            is_draining: false,
            // Nothing was sent before the beginning.
            in_flight: Some(0),
            for_others: 0,
            control: None,
            held: None,
        }
    }

    /// The test has other targets now.
    fn set_connections(&mut self, of_each_worker: Connections) {
        self.connections = of_each_worker;
        self.for_others = self.in_flight.unwrap_or_default();
    }

    fn phase(&self, elapsed: Duration) -> Phase {
        match elapsed < self.warmup {
            true => Phase::Warmup,
            false => Phase::Running,
        }
    }

    fn make(&mut self, at: Duration, phase: Phase, state: State) -> Snapshot {
        self.count += 1;
        Snapshot {
            number: self.count,
            at: at.as_secs_f64(),
            phase,
            held: self.held,
            control: self.control.clone(),
            nodes: vec![Node {
                name: THIS_MACHINE.into(),
                state,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// It has just begun to send, and nothing is measured yet.
    fn first(&mut self) -> Snapshot {
        self.make(Duration::ZERO, self.phase(Duration::ZERO), State::Running)
    }

    fn next(&mut self, tick: &Tick, threads: Vec<Thread>) -> Snapshot {
        let interval = &tick.interval;
        self.began = tick.at.checked_sub(tick.elapsed);
        let mut counts = Counts::default();
        interval.workers.iter().for_each(|w| counts += w.counts);
        let covered = interval.covered();
        let mut figures = Figures::new(&Measured {
            length: covered,
            due: Some(interval.reported.rate() * covered.as_secs_f64()),
            connections: self.connections.of(interval.workers.len()),
            counts,
            totals: tick.totals,
            dropped_total: tick.dropped,
            in_flight_before: self.in_flight,
            window: &tick.window,
            saturation: &tick.saturation,
        });
        if self.for_others > 0 {
            // Some of these requests had connections to other targets.
            figures.busy_connections = None;
            self.for_others = self.for_others.saturating_sub(counts.requests);
        }
        if self.is_draining {
            // What the workers did until a limit was reached, and had not told before.
            // Nothing is sent any more, so only the totals are news.
            let mut snapshot = self.make(tick.elapsed, Phase::Draining, State::Draining);
            snapshot.figures = figures.only_totals();
            snapshot.nodes[0].figures = figures.only_totals();
            return snapshot;
        }
        self.in_flight = tick.window.in_flight;
        let mut snapshot = self.make(tick.elapsed, self.phase(tick.elapsed), State::Running);
        let workers = threads.iter().filter(|thread| thread.role != Role::Timer);
        let busy = workers.map(|worker| Some((worker.time?.works * 100.0) as u8));
        let node = &mut snapshot.nodes[0];
        node.busy = busy.collect();
        node.threads = threads;
        node.signals = Signals::from(&tick.saturation);
        node.figures = figures.clone();
        snapshot.signals = node.signals.clone();
        snapshot.figures = figures;
        snapshot.interval = interval.time.length.as_secs_f64();
        snapshot
    }

    /// Nothing is known about the last requests before all of them are over. `None` if
    /// it has not even begun.
    fn draining(&mut self, at: Instant) -> Option<Snapshot> {
        self.is_draining = true;
        let elapsed = at.saturating_duration_since(self.began?);
        Some(self.make(elapsed, Phase::Draining, State::Draining))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_proto::live::Kind;
    use netanvil_proto::log::Level;
    use netanvil_test_servers::recording;
    use netanvil_types::RateConfig;
    use std::sync::atomic::AtomicBool;

    /// Runs a real test, and returns what a view of it would be told, and the result.
    fn run(config: TestConfig) -> (Vec<Snapshot>, netanvil_core::TestResult) {
        let interval: Rc<RefCell<_>> = Rc::default();
        let told = Rc::new(RefCell::new(Vec::new()));
        let connections = Connections::new(&config);
        let snapshots = Snapshots::new(config.warmup_duration, connections);
        let snapshots = Rc::new(RefCell::new(snapshots));
        told.borrow_mut().push(snapshots.borrow_mut().first());
        let (also_told, also_snapshots) = (told.clone(), snapshots.clone());
        let on_drain = move || {
            let snapshot = also_snapshots.borrow_mut().draining(Instant::now());
            also_told.borrow_mut().extend(snapshot);
        };
        let hooks = Hooks::new().on_drain(on_drain).watch_workers(Onlooker {
            news: sender().0,
            interval: interval.clone(),
        });
        let also_told = told.clone();
        let hooks = hooks.on_progress(move |update| {
            let tick = Tick::new(interval.take().unwrap(), update);
            let snapshot = snapshots.borrow_mut().next(&tick, Vec::new());
            also_told.borrow_mut().push(snapshot);
        });
        let result = netanvil_runner::run(config, hooks).unwrap();
        (told.take(), result)
    }

    fn sender() -> (Sender, Receiver<News>) {
        let (news, received) = sync_channel(8);
        let sender = Sender {
            news,
            lost: Arc::default(),
            is_open: Arc::new(AtomicBool::new(true)),
        };
        (sender, received)
    }

    /// The view of a test that has just begun, what tells it the news, and what it asks.
    fn began(config: TestConfig) -> (Local, App, Sender, flume::Receiver<WorkerCommand>) {
        began_with(Log::new(10), config)
    }

    /// The same if the program has already said this.
    fn began_with(
        log: Log,
        config: TestConfig,
    ) -> (Local, App, Sender, flume::Receiver<WorkerCommand>) {
        let (sender, news) = sender();
        let (is_ready, ready) = flume::bounded(1);
        let (commands, received) = flume::unbounded();
        let mut app = App::new(about(&config), Instant::now());
        let mut view = Local {
            news,
            lost: Arc::default(),
            ready,
            commands,
            controller: None,
            output: Output::new(Arc::new(log)),
            threads: Threads::new(Connections::new(&config), || None),
            snapshots: Snapshots::new(None, Connections::new(&config)),
            config,
            allowed_connections: Some(45),
        };
        is_ready.send(()).unwrap();
        view.update(&mut app);
        (view, app, sender, received)
    }

    /// The view covers it, and it can explain what the view shows.
    #[test]
    fn what_was_said_before_is_in_the_log() {
        let log = Log::new(10);
        let text = "each worker has only 45 connections";
        log.write(Level::Warn, None, text.into());
        let (_view, app, ..) = began_with(log, TestConfig::default());
        let lines: Vec<_> = app.model.log.iter().map(|line| &line.text).collect();
        assert_eq!(lines, [text]);
    }

    /// A second in which a worker did this much, and what is in flight after it.
    fn tick(requests: u64, in_flight: u64) -> News {
        let worker = netanvil_core::WorkerWindow {
            counts: Counts {
                requests,
                ..Default::default()
            },
            ..Default::default()
        };
        let second = netanvil_core::Stretch {
            length: Duration::from_secs(1),
            due: 200.0,
        };
        let interval = Interval {
            is_first: false,
            time: second,
            reported: second,
            handed_out: 200,
            missed: 0,
            workers: vec![worker],
            silent: vec![None],
        };
        News::Tick(Box::new(Tick {
            at: Instant::now(),
            elapsed: Duration::from_secs(1),
            interval,
            totals: Counts::default(),
            dropped: 0,
            window: MetricsSummary {
                in_flight: Some(in_flight),
                ..Default::default()
            },
            saturation: SaturationInfo::default(),
        }))
    }

    /// The controller answers a little later than there are new figures. Whoever pauses
    /// the test in that moment wants to come back to the rate that is held.
    #[test]
    fn a_held_rate_stays_held_until_something_else_is_known() {
        let (mut view, mut app, news, received) = began(TestConfig {
            rate: RateConfig::Static { rps: 200.0 },
            ..Default::default()
        });
        assert_eq!(app.latest().unwrap().held, None);
        let answer = |held: Option<f64>| {
            let Ok(WorkerCommand::ControllerInBrief { response_tx }) = received.recv() else {
                panic!("nobody has asked");
            };
            let info = netanvil_types::ControllerInfo {
                controller_type: netanvil_types::ControllerType::Static,
                current_rps: 200.0,
                editable_actions: Vec::new(),
                params: Default::default(),
            };
            let _ = response_tx.send(ControllerView {
                info,
                held: held.is_some(),
                held_rps: held,
                before_pause: None,
            });
        };
        answer(Some(50.0));
        view.update(&mut app);
        assert_eq!(app.latest().unwrap().held, Some(50.0));
        news.send(tick(200, 0));
        view.update(&mut app);
        let now = app.latest().unwrap();
        assert_eq!((now.at, now.held), (1.0, Some(50.0)));
        assert_eq!(now.control.as_ref().unwrap().wants, 200.0);
        answer(None);
        view.update(&mut app);
        assert_eq!(app.latest().unwrap().held, None);
        news.send(tick(200, 0));
        view.update(&mut app);
        assert_eq!(app.latest().unwrap().held, None);
    }

    /// Each target has its own connections.
    #[test]
    fn whoever_gives_the_test_other_targets_sees_them() {
        let (mut view, mut app, news, _commands) = began(TestConfig {
            targets: vec!["http://one/".into()],
            connections: netanvil_types::ConnectionConfig {
                max_connections_per_core: Some(30),
                ..Default::default()
            },
            ..Default::default()
        });
        news.send(tick(200, 50));
        view.update(&mut app);
        assert_eq!(app.model.about.name, "http://one");
        assert_eq!(app.latest().unwrap().figures.waiting, Some(20));

        let mut onlooker = Onlooker {
            news: news.clone(),
            interval: Rc::default(),
        };
        let targets = ["http://two/", "http://three/"].map(String::from);
        onlooker.new_targets(&Targets::from(targets.to_vec()));
        news.send(tick(200, 50));
        view.update(&mut app);
        assert_eq!(app.model.about.name, "http://two and 1 more");
        // There could be 60, if this machine allowed them.
        assert_eq!(app.latest().unwrap().figures.waiting, Some(5));

        // The requests in flight are still for both.
        onlooker.new_targets(&Targets::from(vec!["http://two/".to_string()]));
        let busy = [0; 4].map(|_| {
            news.send(tick(20, 50));
            view.update(&mut app);
            app.latest().unwrap().figures.busy_connections
        });
        assert_eq!(busy, [None, None, None, Some(30)]);
    }

    #[test]
    fn the_view_shows_what_the_result_says() {
        let server = recording::http();
        let (told, result) = run(TestConfig {
            targets: vec![format!("http://{}/", server.addr)],
            duration: Duration::from_secs(3),
            warmup_duration: Some(Duration::from_millis(1_500)),
            control_interval: Duration::from_secs(1),
            rate: RateConfig::Static { rps: 200.0 },
            num_cores: 1,
            ..Default::default()
        });
        let phases: Vec<_> = told.iter().map(|snapshot| snapshot.phase).collect();
        use Phase::*;
        assert_eq!(phases, [Warmup, Warmup, Running, Running, Draining]);
        assert!(told.iter().map(|snapshot| snapshot.number).eq(1..=5));
        let times = told.iter().map(|snapshot| snapshot.at);
        assert!(times.is_sorted());
        // Before anything is measured, and after that, nothing is said about it.
        for i in [0, 4] {
            assert_eq!(told[i].figures, Figures::default());
        }
        for snapshot in &told[1..4] {
            let figures = &snapshot.figures;
            assert_eq!(snapshot.nodes[0].figures, *figures);
            assert_eq!(figures.asked, Some(200.0));
            // Also in the first interval, of which the first reports only tell a part.
            let achieved = figures.achieved().unwrap();
            assert!((achieved - 1.0).abs() < 0.03, "{achieved}");
            assert!(figures.response.p99.unwrap() >= figures.service.p50.unwrap());
            let failed = figures.failed.as_ref().unwrap();
            assert_eq!(failed.of(Kind::Rejected).total, result.rejected);
        }
        assert_eq!(result.total_errors, 0);
    }

    /// What the workers did until a limit was reached comes after the end of the load.
    #[test]
    fn a_test_that_waits_for_its_last_answers_does_not_go_on() {
        let (told, result) = run(TestConfig {
            // Nobody listens there.
            targets: vec!["http://127.0.0.1:1/".into()],
            duration: Duration::from_secs(600),
            max_requests: Some(150),
            control_interval: Duration::from_secs(1),
            rate: RateConfig::Static { rps: 200.0 },
            num_cores: 1,
            ..Default::default()
        });
        let began = told.iter().position(|now| now.phase == Phase::Draining);
        let [end, last] = &told[began.unwrap()..] else {
            panic!("{told:?}");
        };
        assert_eq!(end.figures, Figures::default());
        // Only the totals are news.
        assert_eq!(last.phase, Phase::Draining);
        assert_eq!(last.nodes[0].state, State::Draining);
        let (figures, before) = (&last.figures, &told[began.unwrap() - 1].figures);
        assert_eq!((figures.asked, figures.done), (None, None));
        let failed = |figures: &Figures| figures.failed(Kind::NoConnection).unwrap();
        assert_eq!(failed(figures).per_sec, 0.0);
        let totals = [
            failed(before).total,
            failed(figures).total,
            result.not_connected,
        ];
        assert!(totals.is_sorted(), "{totals:?}");
        assert_eq!((totals[2], result.total_requests), (150, 150));
        assert!(last.signals.is_empty());
    }
}
