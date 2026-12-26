//! Made-up tests, to try the view with. Nothing here is measured.

#![allow(dead_code)]

pub mod live;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use netanvil_dashboard::{App, Command};
use netanvil_proto::log::{Level, Line};
use netanvil_proto::watch::*;
use netanvil_types::{BeforePause, ClientSignal, ControllerType, ServerSignal};

/// Names, what they show, and how many seconds have passed when they begin.
pub const TESTS: [(&str, &str, u32); 6] = [
    (
        "worker",
        "12 agents, and one of 96 workers shares its CPU",
        252,
    ),
    (
        "target",
        "12 agents, a rate that adapts, and a target that gives up",
        203,
    ),
    (
        "agents",
        "24 agents: one lost, one stuck, one too slow, one without a connection",
        228,
    ),
    ("fine", "12 agents, nothing to see", 200),
    (
        "machine",
        "one machine without agents, with a slow plugin",
        131,
    ),
    ("start", "5 agents get ready, then the warm-up begins", 0),
];

#[derive(Clone, Copy, PartialEq)]
enum Trouble {
    CpuTaken(f64),
    Slower(f64),
    SlowTasks,
    Silent,
    Lost,
    NoConnection(f64),
}

struct Incident {
    from: u32,
    node: usize,
    /// `None` = all.
    worker: Option<u16>,
    what: Trouble,
}

/// What a worker is told, and what the target does.
#[derive(Clone, Copy)]
struct Load {
    asked: f64,
    /// p50 of the target, in milliseconds.
    slow: f64,
    rejects: f64,
}

pub struct MadeUp {
    which: usize,
    tick: u32,
    random: u64,
    nodes: usize,
    workers: u16,
    /// Rate that somebody asked for, or that the controller has chosen.
    rate: f64,
    most: f64,
    adaptive: bool,
    cooldown: u32,
    /// CPU time of a request in milliseconds.
    cost: f64,
    base_ms: f64,
    planned: f64,
    warmup: u32,
    starts: u32,
    incidents: Vec<Incident>,
    held: Option<f64>,
    before_pause: Option<BeforePause>,
    stopped: Option<u32>,
    totals: Vec<Vec<BTreeMap<Kind, f64>>>,
    last_drop: Vec<u32>,
    lines: Vec<Line>,
    began: Instant,
}

/// How much of a distribution lies above `value`, between its known points.
fn above(q: &Quantiles, value: f64) -> f64 {
    let (Some(p50), Some(p90), Some(p99)) = (q.p50, q.p90, q.p99) else {
        return 0.0;
    };
    let points = [
        (p50 * 0.3, 1.0),
        (p50, 0.5),
        (p90, 0.1),
        (p99, 0.01),
        (p99 * 1.5, 0.0001),
    ];
    match points.iter().position(|(v, _)| *v >= value) {
        None => 0.0,
        Some(0) => 1.0,
        Some(i) => {
            let ((v0, s0), (v1, s1)) = (points[i - 1], points[i]);
            let along = (value - v0) / (v1 - v0).max(1e-9);
            (f64::ln(s0) * (1.0 - along) + f64::ln(s1) * along).exp()
        }
    }
}

/// The quantile of several distributions together, each with its weight.
fn blend(parts: &[(Quantiles, f64)], share: f64) -> Option<f64> {
    let all: f64 = parts.iter().map(|(_, weight)| weight).sum();
    if all <= 0.0 {
        return None;
    }
    let highest = parts.iter().filter_map(|(q, _)| q.p99);
    let (mut low, mut high) = (0.0, highest.fold(0.0, f64::max) * 1.5);
    for _ in 0..40 {
        let middle = (low + high) / 2.0;
        let slower = parts.iter().map(|(q, weight)| above(q, middle) * weight);
        match slower.sum::<f64>() / all > 1.0 - share {
            true => low = middle,
            false => high = middle,
        }
    }
    Some(rounded(high))
}

/// The figures of a whole from those of its parts.
fn combine(parts: &[&Figures], asked: Option<f64>) -> Figures {
    let quantiles = |of: fn(&Figures) -> Quantiles| {
        let points = parts.iter().filter_map(|f| Some((of(f), f.done?)));
        let points: Vec<_> = points.collect();
        Quantiles {
            p50: blend(&points, 0.5),
            p90: blend(&points, 0.9),
            p99: blend(&points, 0.99),
        }
    };
    let (response, service) = (quantiles(|f| f.response), quantiles(|f| f.service));
    Figures {
        asked: asked.map(rounded),
        ..Figures::sum(parts, response, service)
    }
}

/// The rules of the engine.
fn signals(figures: &Figures) -> Signals {
    let mut signals = Signals::default();
    if figures.failed_by_target().is_some_and(|part| part > 0.05) {
        signals.target.push(ServerSignal::Errors);
    }
    let dropped = figures.failed(Kind::Dropped).unwrap_or_default().per_sec;
    if dropped > 0.01 * figures.asked.unwrap_or(0.0) {
        signals.client.push(ClientSignal::Backpressure);
    }
    if figures.late.is_some_and(|late| late > 0.1) {
        signals.client.push(ClientSignal::LateStarts);
    }
    signals
}

impl MadeUp {
    pub fn new(which: &str, began: Instant) -> Self {
        let which = TESTS.iter().position(|(name, ..)| *name == which);
        let which = which.expect("one of the made-up tests");
        let incident = |from, node, worker, what| Incident {
            from,
            node,
            worker,
            what,
        };
        let mut test = Self {
            which,
            tick: 0,
            random: 0x9E37_79B9_7F4A_7C15 ^ (which as u64 + 1),
            nodes: 12,
            workers: 8,
            rate: 100_000.0,
            most: 100_000.0,
            adaptive: false,
            cooldown: 0,
            cost: 0.5,
            base_ms: 11.0,
            planned: 600.0,
            warmup: 20,
            starts: 0,
            incidents: Vec::new(),
            held: None,
            before_pause: None,
            stopped: None,
            totals: Vec::new(),
            last_drop: Vec::new(),
            lines: Vec::new(),
            began,
        };
        match which {
            0 => test.incidents = vec![incident(171, 6, Some(3), Trouble::CpuTaken(0.52))],
            1 => {
                test.adaptive = true;
                test.rate = 12_000.0;
                test.most = 200_000.0;
            }
            2 => {
                test.nodes = 24;
                test.rate = 180_000.0;
                test.incidents = vec![
                    incident(0, 4, None, Trouble::Slower(2.6)),
                    incident(96, 17, None, Trouble::NoConnection(0.31)),
                    incident(204, 10, None, Trouble::Lost),
                    incident(150, 20, Some(5), Trouble::Silent),
                ];
            }
            4 => {
                test.nodes = 1;
                test.workers = 6;
                test.rate = 9_000.0;
                test.planned = 300.0;
                test.incidents = vec![incident(60, 0, None, Trouble::SlowTasks)];
            }
            5 => {
                test.nodes = 5;
                test.rate = 40_000.0;
                test.starts = 6;
            }
            _ => {}
        }
        test.totals = vec![vec![BTreeMap::new(); test.workers.into()]; test.nodes];
        test.last_drop = vec![0; test.nodes];
        test
    }

    pub fn about(&self) -> About {
        let (name, what) = match self.which {
            1 => (
                "find-the-limit",
                "GET https://shop.example/cart, p99 under 200 ms",
            ),
            4 => ("http://shop.example/cart", "GET, plugin sign.lua"),
            _ => ("checkout-soak", "POST https://shop.example/checkout"),
        };
        let nodes = (0..self.nodes).map(|n| {
            let notes = match (self.which, n) {
                (2, 17) => {
                    "no route to 203.0.113.0/24 on eth1; requests use the default route".to_string()
                }
                (0, 6) => "not allowed to raise the priority of the workers (nice -10)".to_string(),
                _ => String::new(),
            };
            let node = AboutNode {
                address: format!("10.0.{}.{}:9090", n / 20, 11 + n),
                notes: Some(notes).into_iter().filter(|n| !n.is_empty()).collect(),
            };
            (self.name(n), node)
        });
        About {
            name: name.into(),
            what: what.into(),
            planned: Some(self.planned),
            warmup: Some(self.warmup.into()),
            interval: Some(1.0),
            on_agents: self.which != 4,
            nodes: nodes.collect(),
            needs: Needs::Connection,
            ..Default::default()
        }
    }

    /// The view after the first `seconds`.
    pub fn app(&mut self, seconds: u32) -> App {
        let mut app = App::new(self.about(), self.began);
        for _ in 0..seconds {
            self.step(&mut app);
        }
        app
    }

    /// The view as it is when this test has got to its point.
    pub fn at_its_point(which: &str) -> (Self, App) {
        let mut test = Self::new(which, Instant::now());
        let app = test.app(TESTS[test.which].2);
        (test, app)
    }

    /// One more second.
    pub fn step(&mut self, app: &mut App) {
        let snapshot = self.next();
        let arrived = self.now();
        app.model.push(snapshot, arrived);
        for line in self.lines.drain(..) {
            app.model.write(line, arrived);
        }
        app.clock = arrived + Duration::from_millis(900);
    }

    pub fn now(&self) -> Instant {
        self.began + Duration::from_secs(self.tick.into())
    }

    pub fn apply(&mut self, command: Command) {
        let is_pause = command == Command::Hold(0.0);
        if !(is_pause && self.held == Some(0.0)) {
            self.before_pause = is_pause.then(|| BeforePause {
                rps: self.held.unwrap_or(self.rate),
                held: self.held.is_some(),
            });
        }
        let text = match command {
            Command::Hold(rate) => {
                self.held = Some(rate);
                format!("rate hold engaged rps={rate:.0}")
            }
            Command::Release => {
                self.held = None;
                "rate hold released, resuming controller".into()
            }
            Command::Stop | Command::StopNow => {
                self.stopped.get_or_insert(self.tick);
                "stopping the test".into()
            }
        };
        self.say(Level::Info, None, None, text);
    }

    /// Nothing is wrong any more.
    pub fn heal(&mut self) {
        self.incidents.clear();
    }

    pub fn is_over(&self) -> bool {
        self.phase() == Phase::Finished
    }

    fn noise(&mut self) -> f64 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        (self.random >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Around 1.
    fn about_1(&mut self, spread: f64) -> f64 {
        1.0 + (self.noise() + self.noise() - 1.0) * spread
    }

    fn name(&self, node: usize) -> String {
        match self.which {
            4 => "this machine".into(),
            _ => format!("lg-{:02}", node + 1),
        }
    }

    fn say(&mut self, level: Level, node: Option<usize>, thread: Option<Role>, text: String) {
        let node = node.map(|n| self.name(n));
        self.lines.push(Line {
            number: 0,
            age_ms: 0,
            level,
            node,
            thread,
            text,
        });
    }

    fn sends_for(&self) -> u32 {
        self.tick.saturating_sub(self.starts)
    }

    fn phase(&self) -> Phase {
        match self.stopped.map(|at| self.tick - at.min(self.tick)) {
            Some(0..=2) => Phase::Draining,
            Some(_) => Phase::Finished,
            None if self.tick <= self.starts => Phase::Preparing,
            None if f64::from(self.sends_for()) >= self.planned => Phase::Finished,
            None if self.tick <= self.starts + self.warmup => Phase::Warmup,
            None => Phase::Running,
        }
    }

    fn next(&mut self) -> Snapshot {
        self.tick += 1;
        let (tick, phase) = (self.tick, self.phase());
        let sends = matches!(phase, Phase::Warmup | Phase::Running);
        let asked = self.held.unwrap_or(self.rate);
        let asked = if sends { asked } else { 0.0 };

        // The target gets slow and then fails with more load.
        let limit = if self.which == 1 {
            118_000.0
        } else {
            400_000.0
        };
        let sick = self.which == 1 && (186..=219).contains(&tick);
        let slow = self.base_ms * (1.0 + 2.2 * (asked / limit).powi(6));
        let load = Load {
            asked,
            slow: if sick { slow * 2.6 } else { slow },
            rejects: match sick {
                true => 0.128 * self.about_1(0.3),
                false => 0.0002 * self.about_1(0.8),
            },
        };
        let alive = (0..self.nodes).filter(|n| !self.is_lost(*n)).count();
        let load = Load {
            asked: asked / alive.max(1) as f64,
            ..load
        };
        let nodes: Vec<_> = (0..self.nodes).map(|n| self.node(n, load, phase)).collect();
        self.write_log(&nodes, phase);
        let parts = nodes.iter().filter(|node| node.state != State::Lost);
        let parts: Vec<_> = parts.map(|node| &node.figures).collect();
        let asked = (phase != Phase::Preparing).then_some(asked);
        let figures = combine(&parts, asked);
        let control = self.control(&figures);
        Snapshot {
            number: tick.into(),
            at: self.sends_for().into(),
            interval: 1.0,
            lag: 0.0,
            phase,
            held: self.held,
            signals: signals(&figures),
            figures,
            control: Some(control),
            nodes,
        }
    }

    fn is_lost(&self, node: usize) -> bool {
        let mut incidents = self.incidents.iter();
        incidents.any(|i| i.what == Trouble::Lost && i.node == node && i.from + 11 <= self.tick)
    }

    fn node(&mut self, n: usize, load: Load, phase: Phase) -> Node {
        let lost = self.is_lost(n);
        let mut incidents = self.incidents.iter();
        let gone = incidents.find(|i| i.what == Trouble::Lost && i.node == n);
        let gone = gone.map(|i| i.from).filter(|from| *from <= self.tick);
        let ready_at = self.starts.saturating_sub(4) + (n as u32 * 7) % 4;
        let troubles = self.incidents.iter();
        let troubles = troubles.filter(|i| i.from <= self.tick && i.node == n);
        let troubles: Vec<_> = troubles.map(|i| (i.worker, i.what, i.from)).collect();
        let sends = matches!(phase, Phase::Warmup | Phase::Running) && !lost;
        let each = Load {
            asked: load.asked / f64::from(self.workers),
            ..load
        };
        let workers = (0..self.workers).map(|w| {
            let trouble = troubles.iter();
            let mut trouble = trouble.filter(|(of, ..)| of.is_none_or(|of| of == w));
            let trouble = trouble.next().map(|(_, what, from)| (*what, *from));
            self.worker(n, w, each, trouble, sends)
        });
        let mut threads: Vec<_> = workers.collect();
        let parts: Vec<_> = threads.iter().map(|t| &t.figures).collect();
        let mut figures = combine(&parts, sends.then_some(load.asked));
        let polls = 0.10 + load.asked / 200_000.0 + self.noise() * 0.02;
        threads.insert(
            0,
            Thread {
                role: Role::Timer,
                cpus: Some("1".into()),
                time: sends.then_some(Time {
                    works: polls,
                    waits: 0.0,
                }),
                others: sends.then(Others::default),
                silent: None,
                figures: Figures {
                    asked: figures.asked,
                    sent: figures.sent.filter(|_| sends),
                    late: sends.then_some(0.0),
                    ..Default::default()
                },
                cause: None,
            },
        );
        let is_silent = sends && gone.is_some_and(|from| from < self.tick);
        if is_silent {
            figures = Figures {
                asked: figures.asked,
                ..figures.only_totals()
            };
            for thread in &mut threads {
                (thread.time, thread.others, thread.silent) = (None, None, None);
                (thread.figures, thread.cause) = (Figures::default(), None);
            }
        }
        let is_stuck = threads.iter().any(|t| t.cause == Some(Cause::Silent));
        let of_workers = threads.iter().filter(|thread| thread.role != Role::Timer);
        let busy = of_workers.map(|worker| Some((worker.time?.works * 100.0) as u8));
        let busy = busy.collect();
        let mut signals = signals(&figures);
        if is_stuck {
            signals.client.push(ClientSignal::UnresponsiveWorker);
        }
        Node {
            name: self.name(n),
            state: match phase {
                _ if lost => State::Lost,
                _ if is_silent => State::Silent,
                Phase::Preparing if self.tick < ready_at => State::Preparing,
                Phase::Draining => State::Draining,
                Phase::Finished => State::Finished,
                _ => State::Running,
            },
            age: Some(match gone {
                Some(from) => f64::from(self.tick - from),
                None => 0.4 + self.noise() * 0.5,
            }),
            error: lost.then(|| "connection timed out".into()),
            figures,
            signals,
            threads,
            busy,
        }
    }

    fn worker(
        &mut self,
        n: usize,
        w: u16,
        load: Load,
        trouble: Option<(Trouble, u32)>,
        sends: bool,
    ) -> Thread {
        let since = trouble.map(|(_, from)| f64::from(self.tick - from));
        // Who has nothing to do is not late.
        let is_busy = |what: &Trouble| load.asked > 0.0 || *what == Trouble::Silent;
        let trouble = trouble.map(|(what, _)| what).filter(is_busy);
        let thread = Thread {
            role: Role::Worker(w),
            cpus: Some((w + 2).to_string()),
            time: None,
            others: None,
            silent: None,
            figures: Figures::default(),
            cause: None,
        };
        let totals = self.totals[n][usize::from(w)].clone();
        let failures = |per_sec: &BTreeMap<Kind, f64>, totals: &BTreeMap<Kind, f64>| {
            let all = totals.iter().map(|(kind, total)| {
                let per_sec = per_sec.get(kind).copied().unwrap_or(0.0);
                let failed = Failed {
                    per_sec: rounded(per_sec),
                    total: *total as u64,
                };
                (*kind, failed)
            });
            Some(all.collect())
        };
        if !sends {
            return Thread {
                figures: Figures {
                    failed: failures(&BTreeMap::new(), &totals),
                    ..Default::default()
                },
                ..thread
            };
        }
        let asked = load.asked;
        let factor = match trouble {
            Some(Trouble::Slower(factor)) => factor,
            _ => 1.0,
        };
        let need = 0.04 + asked * self.cost * factor / 1000.0 * self.about_1(0.10);
        let taken = match trouble {
            Some(Trouble::CpuTaken(taken)) => taken * self.about_1(0.12),
            _ => 0.0,
        };
        let free = 1.0 - taken;
        let is_full = need > free;
        let is_silent = trouble == Some(Trouble::Silent);
        let achieved = (free / need).min(1.0) * self.about_1(0.004).min(1.0);
        let done = if is_silent { 0.0 } else { asked * achieved };
        let works = need.min(free);
        let waits = match taken > 0.0 {
            true => (1.0 - works).min(taken) * 0.93,
            false => self.noise() * 0.004,
        };
        let (late, worker_ms, tasks_ms): (f64, f64, f64) = match trouble {
            Some(Trouble::SlowTasks) => (
                0.83 * self.about_1(0.1),
                0.4 * self.about_1(0.4),
                14.0 * self.about_1(0.3),
            ),
            _ if is_full => (
                0.97 * self.about_1(0.02),
                168.0 * self.about_1(0.3),
                1.9 * self.about_1(0.3),
            ),
            _ if taken > 0.0 => (0.41 * self.about_1(0.15), 9.0 * self.about_1(0.4), 0.7),
            _ => (
                0.0004 * self.noise(),
                0.011 * self.about_1(0.5),
                0.019 * self.about_1(0.4),
            ),
        };
        let own = self.about_1(0.10);
        let service = Quantiles {
            p50: Some(rounded(load.slow * own)),
            p90: Some(rounded(load.slow * 2.1 * own * self.about_1(0.08))),
            p99: Some(rounded(load.slow * 3.6 * own * self.about_1(0.12))),
        };
        let delay = worker_ms + tasks_ms;
        let add = |q: Option<f64>, by: f64| q.map(|q| rounded(q + delay * by));
        let mut per_sec = BTreeMap::from([(Kind::Rejected, done * load.rejects)]);
        if load.rejects > 0.05 {
            per_sec.insert(Kind::TimedOut, done * 0.011 * self.noise());
        }
        if let Some(Trouble::NoConnection(part)) = trouble {
            per_sec.insert(Kind::NoConnection, done * part * self.about_1(0.1));
        }
        if is_silent || is_full {
            per_sec.insert(Kind::Dropped, asked - done);
        }
        let totals = &mut self.totals[n][usize::from(w)];
        for (kind, now) in &per_sec {
            *totals.entry(*kind).or_default() += now;
        }
        let failed = failures(&per_sec, totals);
        let figures = match is_silent {
            true => Figures {
                asked: Some(rounded(asked)),
                failed,
                ..Default::default()
            },
            false => Figures {
                asked: Some(rounded(asked)),
                sent: Some(rounded(done)),
                done: Some(rounded(done)),
                response: Quantiles {
                    p50: add(service.p50, 0.9),
                    p90: add(service.p90, 1.5),
                    p99: add(service.p99, 2.0),
                },
                service,
                late: (asked > 0.0).then(|| rounded(late.min(1.0))),
                delays: Some(Delays {
                    timer: 0.0,
                    worker: rounded(worker_ms),
                    tasks: rounded(tasks_ms),
                    connection: Some(0.0),
                    longest: rounded(delay * 2.4),
                }),
                unanswered: Some(rounded(
                    per_sec.get(&Kind::TimedOut).copied().unwrap_or(0.0),
                )),
                in_flight: Some((done * load.slow * 1.3 / 1000.0) as u64),
                waiting: Some(0),
                in_flight_limit: Some(4096),
                failed,
                ..Default::default()
            },
        };
        let others = Others {
            programs: rounded(taken * 0.97),
            interrupts: rounded(0.006 + self.noise() * 0.01),
            stolen: 0.0,
            users: match taken > 0.0 {
                true => vec![
                    User {
                        name: "postgres (pid 812)".into(),
                        part: rounded(taken * 0.88),
                    },
                    User {
                        name: "node_exporter (pid 640)".into(),
                        part: rounded(taken * 0.06),
                    },
                ],
                false => Vec::new(),
            },
            sibling: Some(Sibling {
                cpus: (w + 2 + 10).to_string(),
                busy: rounded(0.03 + self.noise() * 0.05),
            }),
        };
        Thread {
            time: Some(match is_silent {
                true => Time {
                    works: 1.0,
                    waits: 0.0,
                },
                // Who has nothing to do waits for nothing.
                false if asked <= 0.0 => Time {
                    works: 0.004,
                    waits: 0.0,
                },
                false => Time {
                    works: rounded(works),
                    waits: rounded(waits),
                },
            }),
            others: Some(others),
            silent: since.filter(|_| is_silent),
            figures,
            cause: match trouble {
                Some(Trouble::Silent) => Some(Cause::Silent),
                Some(Trouble::CpuTaken(_)) => Some(Cause::CpuTaken(By::Programs)),
                Some(Trouble::SlowTasks) => Some(Cause::SlowTasks),
                _ if is_full => Some(Cause::NoTimeLeft),
                _ => None,
            },
            ..thread
        }
    }

    fn control(&mut self, f: &Figures) -> Control {
        if !self.adaptive {
            return Control {
                kind: ControllerType::Static,
                wants: self.rate,
                before_pause: self.before_pause,
                least: None,
                most: None,
                is_exploring: false,
                limits: Vec::new(),
                other_limits: 0,
                held_back_by: None,
                no_increase_for: None,
                plan: None,
            };
        }
        let limit = |name: &str, unit: &str, now, allowed| Limit {
            name: name.into(),
            metric: String::new(),
            unit: unit.into(),
            now,
            allowed: Some(allowed),
            is_goal: false,
            is_lowest: false,
        };
        let failed = f.failed_by_target().map(|part| part * 100.0);
        let limits = vec![
            limit("p99 under 200 ms", "ms", f.response.p99, 200.0),
            limit("failures under 5%", "%", failed, 5.0),
        ];
        let used = |limit: &Limit| limit.now.unwrap_or(0.0) / limit.allowed.unwrap();
        let worst = usize::from(used(&limits[0]) < used(&limits[1]));
        let used = used(&limits[worst]);
        if self.held.is_none() && self.stopped.is_none() {
            let before = self.rate;
            if self.cooldown > 0 {
                self.cooldown -= 1;
            } else if used > 1.0 {
                self.rate = (self.rate * 0.86).max(100.0);
                self.cooldown = 4;
            } else if used < 0.9 {
                self.rate = (self.rate * 1.018).min(self.most);
            }
            if self.rate < before {
                let (to, by) = (self.rate, &limits[worst].name);
                let text = format!(
                    "rate adjustment previous_rps={before:.0} new_rps={to:.0} binding={by:?}"
                );
                self.say(Level::Info, None, None, text);
            }
        }
        let holds = used > 0.9 && self.held.is_none();
        Control {
            kind: ControllerType::Arbiter,
            wants: rounded(self.rate),
            before_pause: self.before_pause,
            least: Some(100.0),
            most: Some(self.most),
            is_exploring: false,
            held_back_by: holds.then(|| limits[worst].name.clone()),
            no_increase_for: (self.cooldown > 0).then_some(self.cooldown.into()),
            limits,
            other_limits: 0,
            plan: None,
        }
    }

    fn write_log(&mut self, nodes: &[Node], phase: Phase) {
        let tick = self.tick;
        if tick == 1 {
            let all = self.workers;
            for n in 0..self.nodes {
                let (info, node) = (Level::Info, Some(n));
                self.say(info, node, None, "preparing a test for a leader".into());
                let text = format!("timer thread starting num_workers={all}");
                self.say(info, node, Some(Role::Timer), text);
                for w in 0..all {
                    let text = format!("io worker starting core_id={w}");
                    self.say(info, node, Some(Role::Worker(w)), text);
                }
            }
            let about = self.about();
            for n in 0..self.nodes {
                for note in &about.nodes[&self.name(n)].notes {
                    self.say(Level::Warn, Some(n), None, note.clone());
                }
            }
        }
        if tick == self.starts + 1 {
            let workers = self.nodes * usize::from(self.workers);
            let text = format!("test started nodes={} workers={workers}", self.nodes);
            self.say(Level::Info, None, None, text);
        }
        if tick == self.starts + self.warmup {
            self.say(Level::Info, None, None, "warmup complete".into());
        }
        if !matches!(phase, Phase::Warmup | Phase::Running) {
            return;
        }
        for (n, node) in nodes.iter().enumerate() {
            if node.state != State::Lost {
                self.write_log_of(n, node);
            }
        }
        for i in 0..self.incidents.len() {
            let incident = &self.incidents[i];
            let since = tick.checked_sub(incident.from);
            let name = self.name(incident.node);
            match since.filter(|_| incident.what == Trouble::Lost) {
                Some(3 | 7) => {
                    let text = format!(
                        "no report from the agent, trying again node={name} \
                         error=\"connection timed out\""
                    );
                    self.say(Level::Warn, None, None, text);
                }
                Some(11) => {
                    let text = format!("no answer for 11 s: connection timed out node={name}");
                    self.say(Level::Error, None, None, text);
                    let text = format!("the others take over the share of {name}");
                    self.say(Level::Info, None, None, text);
                }
                _ => {}
            }
        }
        let recovers = match tick {
            187 => false,
            220 => true,
            _ => return,
        };
        let nodes = if self.which == 1 { self.nodes } else { 0 };
        for n in 0..nodes {
            let (level, text) = match recovers {
                true => (Level::Info, "saturation recovered"),
                false => (
                    Level::Warn,
                    "saturation detected assessment=ServerSaturated server_signals=[Errors]",
                ),
            };
            self.say(level, Some(n), None, text.into());
        }
    }

    fn write_log_of(&mut self, n: usize, node: &Node) {
        let (tick, f) = (self.tick, &node.figures);
        let line = format!(
            "coordinator tick smoothed_rps={:.0} target_rps={:.0} p99_ms={:.1}",
            f.done.unwrap_or(0.0),
            f.asked.unwrap_or(0.0),
            f.response.p99.unwrap_or(0.0)
        );
        self.say(Level::Debug, Some(n), None, line);
        let begun = self.incidents.iter();
        let begun = begun.filter(|i| i.node == n && i.from == tick);
        let begun: Vec<_> = begun.map(|i| i.what).collect();
        for what in begun {
            let text = match what {
                Trouble::NoConnection(_) => "assessment=ServerSaturated server_signals=[Errors]",
                Trouble::Slower(_) | Trouble::SlowTasks => {
                    "assessment=ClientSaturated client_signals=[LateStarts]"
                }
                _ => continue,
            };
            let text = format!("saturation detected {text}");
            self.say(Level::Warn, Some(n), None, text);
        }
        let dropped = node.threads.iter().filter_map(|thread| {
            let dropped = thread.figures.failed(Kind::Dropped)?;
            (dropped.per_sec > 0.0).then_some((thread.role, dropped.total))
        });
        let dropped: Vec<_> = dropped.take(3).collect();
        if !dropped.is_empty() && tick >= self.last_drop[n] + 15 {
            self.last_drop[n] = tick;
            for (role, total) in dropped {
                let Role::Worker(w) = role else { continue };
                let text = format!(
                    "backpressure: requests being dropped worker={w} total_dropped={total}"
                );
                self.say(Level::Warn, Some(n), Some(Role::Timer), text);
            }
        }
        let silent = |thread: &&Thread| thread.silent.is_some_and(|s| s as u32 % 30 == 6);
        if let Some(thread) = node.threads.iter().find(silent) {
            let Role::Worker(w) = thread.role else { return };
            let text =
                format!("saturation detected client_signals=[UnresponsiveWorker] worker={w}");
            self.say(Level::Warn, Some(n), None, text);
        }
    }
}
