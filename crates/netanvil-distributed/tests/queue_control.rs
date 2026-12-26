//! Rate control by the leader, with four agents that share one simulated queue.
//! Requests, agents and messages are simulated, and so is the time.

#[path = "../../netanvil-core/tests/control_sim/mod.rs"]
mod control_sim;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use control_sim::queue::{during, Client, RequestQueue};
use control_sim::recorder::build_rate_controller;
use control_sim::*;
use netanvil_core::{Clock, ControlTiming};
use netanvil_distributed::{AgentCertificate, DistributedCoordinator, NodeClient, NodeError};
use netanvil_proto::cluster::*;
use netanvil_serve::Name;
use netanvil_types::{NodeId, NodeInfo, NodeState, RateConfig, TestConfig};
use serde_json::{json, Value};
use tokio::time::Instant;

const AGENTS: usize = 4;
const INTERVAL: Duration = Duration::from_secs(3);

struct PausedClock;

impl Clock for PausedClock {
    fn now(&self) -> std::time::Instant {
        Instant::now().into_std()
    }
}

struct Agent {
    prepared: Instant,
    /// Seconds after the start of the simulation.
    started: Option<f64>,
    ended: bool,
    /// Applies from the next window on.
    next_rate: Option<f64>,
    window: Option<WindowReport>,
}

struct World {
    start: Instant,
    duration: f64,
    queue: RequestQueue,
    agents: Vec<Agent>,
    /// Time and rate, for the signal, which has to be `Send`.
    latest: Arc<Mutex<(f64, f64)>>,
}

impl World {
    fn rate(&self) -> f64 {
        self.queue.clients.iter().map(|c| c.rate).sum()
    }

    /// Let the queue run up to the present, and end the windows of the agents,
    /// which are one second long and end at different times.
    fn catch_up(&mut self) {
        let now = self.start.elapsed().as_secs_f64();
        loop {
            let next = self.agents.iter().enumerate().filter(|(_, a)| !a.ended);
            let next = next.filter_map(|(i, a)| {
                let seq = a.window.as_ref().map_or(0, |w| w.seq) + 1;
                Some((a.started? + seq as f64, i, seq))
            });
            let next = next.min_by(|a, b| a.0.total_cmp(&b.0));
            let Some((end, i, seq)) = next.filter(|(end, ..)| *end <= now) else {
                break;
            };
            self.queue.run_to(end);
            let client = &self.queue.clients[i];
            let agent = &mut self.agents[i];
            agent.window = Some(WindowReport {
                seq,
                elapsed_secs: seq as f64,
                totals: client.counts,
                measured: client.counts,
                histograms: client.histograms.clone(),
                target_rps: client.rate,
                in_flight: client.in_flight as u64,
                ..Default::default()
            });
            let rate = agent.next_rate.take();
            agent.ended = seq as f64 >= self.duration;
            if agent.ended {
                self.queue.set_rate(i, 0.0);
            } else if let Some(rate) = rate {
                self.queue.set_rate(i, rate);
            }
        }
        self.queue.run_to(now);
        *self.latest.lock().unwrap() = (now, self.rate());
    }
}

#[derive(Clone)]
struct Cluster(Rc<RefCell<World>>);

fn index(addr: &str) -> usize {
    addr.split(':').next().unwrap().parse().unwrap()
}

/// How long a message takes.
async fn travel() {
    tokio::time::sleep(Duration::from_millis(3)).await;
}

impl NodeClient for Cluster {
    fn certificate(&self, _: &str) -> Option<AgentCertificate> {
        None
    }

    fn agent_lasts(&self, _: &str, _: Duration) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn leader_lasts(&self, _: Duration) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn name(&self) -> Name {
        "leader".parse().unwrap()
    }

    fn revocation_lists(&self) -> (RevocationLists, String) {
        Default::default()
    }

    async fn revoke(&self, _: &str, _: &RevokedRequest) -> Result<RevokedAnswer, NodeError> {
        unreachable!("there are no lists")
    }

    async fn describe(&self, addr: &str) -> Result<NodeDescription, NodeError> {
        travel().await;
        Ok(NodeDescription {
            node: NodeInfo {
                id: NodeId(addr.into()),
                addr: addr.into(),
                cores: 1,
                state: NodeState::Idle,
            },
            protocol_version: PROTOCOL_VERSION,
            release: "simulated".into(),
            instance: addr.into(),
            busy_with: None,
            last_uses: Vec::new(),
            revocation_lists: Vec::new(),
        })
    }

    async fn prepare(&self, addr: &str, _: &PrepareRequest) -> Result<PrepareAnswer, NodeError> {
        self.0.borrow_mut().agents[index(addr)].prepared = Instant::now();
        travel().await;
        Ok(PrepareAnswer::default())
    }

    async fn start(&self, addr: &str, request: &StartRequest) -> Result<(), NodeError> {
        let i = index(addr);
        tokio::time::sleep(Duration::from_millis(5 + 40 * i as u64)).await;
        let mut world = self.0.borrow_mut();
        world.catch_up();
        let now = world.start.elapsed().as_secs_f64();
        world.agents[i].started = Some(now);
        world.queue.set_rate(i, request.rate.rps);
        Ok(())
    }

    async fn set_rate(&self, addr: &str, request: &RateRequest) -> Result<(), NodeError> {
        travel().await;
        let mut world = self.0.borrow_mut();
        world.catch_up();
        world.agents[index(addr)].next_rate = Some(request.rps);
        Ok(())
    }

    async fn report(&self, addr: &str, request: &ReportRequest) -> Result<TestReport, NodeError> {
        travel().await;
        let mut world = self.0.borrow_mut();
        world.catch_up();
        let agent = &world.agents[index(addr)];
        Ok(TestReport {
            warnings: Vec::new(),
            test: request.test.clone(),
            at_ms: agent.prepared.elapsed().as_millis() as u64,
            phase: match (agent.started, agent.ended) {
                (None, _) => TestPhase::Ready,
                (_, false) => TestPhase::Running,
                (_, true) => TestPhase::Finished,
            },
            error: None,
            invalid: false,
            workers: 1,
            window: agent.window.clone(),
            details: None,
        })
    }

    async fn stop(&self, addr: &str, _: &StopRequest) -> Result<(), NodeError> {
        self.0.borrow_mut().agents[index(addr)].ended = true;
        Ok(())
    }

    async fn result(&self, addr: &str, _: &TestRequest) -> Result<TestOutcome, NodeError> {
        let world = self.0.borrow();
        let client = &world.queue.clients[index(addr)];
        Ok(TestOutcome {
            error: None,
            result: Some(NodeResult {
                duration_secs: world.duration,
                tally: Tally {
                    counts: client.counts,
                    histograms: client.histograms.clone(),
                    ..Default::default()
                },
                ..Default::default()
            }),
        })
    }
}

/// Whatever the leader polls, by the time in seconds and the rate.
type Signal = fn(f64, f64) -> Option<f64>;

/// Lead a test. Returns the rate of all agents together over time, and the
/// warnings of the result.
fn lead(
    rate: Value,
    mut queue: RequestQueue,
    duration: f64,
    signal: Option<Signal>,
) -> (Run, Vec<String>) {
    let rate: RateConfig = serde_json::from_value(rate).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&runtime, async {
        queue.clients = (0..AGENTS).map(|_| Client::default()).collect();
        let agent = || Agent {
            prepared: Instant::now(),
            started: None,
            ended: false,
            next_rate: None,
            window: None,
        };
        let cluster = Cluster(Rc::new(RefCell::new(World {
            start: Instant::now(),
            duration,
            queue,
            agents: (0..AGENTS).map(|_| agent()).collect(),
            latest: Arc::default(),
        })));
        let config = TestConfig {
            duration: Duration::from_secs_f64(duration),
            control_interval: INTERVAL,
            rate: rate.clone(),
            ..Default::default()
        };
        let clock = Arc::new(PausedClock);
        let timing = ControlTiming {
            control_interval: INTERVAL,
            // Like the leader itself.
            metrics_delay: Duration::from_secs(2),
            request_timeout: Duration::from_secs(30),
            test_duration: config.duration,
        };
        let controller = build_rate_controller(&rate, &timing, clock.now(), clock, None).unwrap();
        let test = TestRef {
            test_id: "test".into(),
            leader_id: "leader".into(),
        };
        let addrs = (0..AGENTS).map(|i| format!("{i}:1")).collect();
        let mut leader = DistributedCoordinator::new(cluster.clone(), addrs, config, test);
        leader.set_rate_controller(controller);
        if let Some(signal) = signal {
            let latest = cluster.0.borrow().latest.clone();
            leader.set_signal_source(move || {
                let (time, rate) = *latest.lock().unwrap();
                let value = signal(time, rate);
                std::future::ready(value.map(|v| ("load".to_string(), v)).into_iter().collect())
            });
        }
        let running = leader.run();
        tokio::pin!(running);
        let mut rates = Run::new();
        loop {
            tokio::select! {
                biased;
                result = &mut running => {
                    return (rates, result.expect("the test runs").rate_warnings);
                }
                () = tokio::time::sleep(INTERVAL) => {
                    let mut world = cluster.0.borrow_mut();
                    world.catch_up();
                    if let Some(started) = world.agents[0].started {
                        let elapsed = world.start.elapsed().as_secs_f64() - started;
                        if elapsed < duration - 1.0 {
                            rates.push((elapsed, world.rate()));
                        }
                    }
                }
            }
        }
    })
}

fn mean(run: &[(f64, f64)]) -> f64 {
    run.iter().map(|s| s.1).sum::<f64>() / run.len() as f64
}

/// The rate from this time on, which should be about 1000.
fn assert_steady(case: &str, run: &Run, from: f64) {
    let late = after(run, from);
    assert_between(&format!("{case}: mean"), mean(late), 930.0, 1040.0);
    assert_between(&format!("{case}: lowest"), lowest(late), 700.0, 1000.0);
    assert_between(&format!("{case}: peak"), peak(late), 970.0, 1130.0);
}

type Make = fn(u64) -> RequestQueue;

#[test]
fn autotuning_ends_on_queues() {
    for (name, make) in [
        ("pool", RequestQueue::pool as Make),
        ("single", RequestQueue::single),
    ] {
        for target in [100.0, 200.0] {
            let config = by_default(setpoint(json!("LatencyP99"), target, json!({})));
            let (run, warnings) = lead(config, make(1), 600.0, None);
            assert_steady(&format!("{name}, {target} ms"), &run, 300.0);
            assert_eq!(warnings, Vec::<String>::new());
        }
    }
}

/// As recommended in netanvil-rate-control(7), and when half of the capacity
/// is lost for a while.
#[test]
fn the_recommended_gains_are_steady() {
    let gains = json!({ "kp": 0.05, "ki_per_s": 0.005 });
    let mut queue = RequestQueue::pool(1);
    queue.servers = during(900.0, 1200.0, 10.0, 20.0);
    let config = by_default(setpoint(json!("LatencyP99"), 200.0, gains));
    let (run, _) = lead(config, queue, 1200.0, None);
    let before = run.iter().copied().filter(|s| s.0 < 890.0).collect();
    assert_steady("before", &before, 650.0);
    let half = after(&run, 1050.0);
    assert_between("half: mean", mean(half), 450.0, 520.0);
    assert_between("half: lowest", lowest(half), 350.0, 500.0);
}

#[test]
fn a_lost_signal_does_not_let_the_rate_grow() {
    let limit = threshold("load", json!({ "name": "load" }), 50.0, json!({}));
    let signal: Signal = |time, rate| (time < 300.0).then_some(rate / 10.0);
    let (run, warnings) = lead(
        by_default(limit),
        RequestQueue::pool(1),
        600.0,
        Some(signal),
    );
    let before = mean(&run[80..99]);
    assert_between("before", before, 400.0, 500.0);
    assert!(peak(after(&run, 300.0)) < before * 1.15);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("'load' was missing"), "{warnings:?}");
}
