//! How the leader conducts a test, with simulated agents and simulated time.

#[path = "../../netanvil-core/tests/control_sim/recorder.rs"]
mod recorder;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use netanvil_core::{Clock, ControlTiming, StaticRateController, TestClock};
use netanvil_distributed::node_window::NodeWindows;
use netanvil_distributed::{
    AgentCertificate, AgentStatus, DistributedCoordinator, DistributedTestResult, LeaderCommand,
    Memory, NodeClient, NodeError, NodeStatus,
};
use netanvil_metrics::LatencyHistograms;
use netanvil_proto::cluster::*;
use netanvil_proto::LiveView;
use netanvil_serve::Name;
use netanvil_types::{
    ClientSignal, ControllerInfo, ControllerType, FirstErrors, HeaderCounts, HeaderValues,
    HoldCommand, HttpProtocolConfig, MetricsSummary, NetAnvilError, NodeId, NodeInfo, NodeState,
    PacketCounterDeltas, Placement, PluginConfig, PluginLimits, PluginType, ProtocolConfig,
    RateConfig, RateController, RateDecision, ResponseSignalConfig, SaturationAssessment,
    SaturationInfo, TestConfig, WorkerDrops,
};
use recorder::build_rate_controller;
use serde_json::json;
use tokio::time::Instant;

/// An agent that sends exactly as many requests as it is told to, up to its
/// capacity. Times are in seconds.
#[derive(Clone)]
struct Fake {
    id: String,
    /// The name in its certificate.
    certificate: &'static str,
    certificate_until: SystemTime,
    instance: String,
    version: u32,
    workers: usize,
    /// How long it takes to get ready.
    loads_for: f64,
    drains_for: f64,
    capacity: f64,
    /// Capacity from a later time of the test on.
    later: Option<(f64, f64)>,
    /// How long it takes to receive the test.
    uploads_for: f64,
    /// It takes another second from the leader with this ID.
    far_from: &'static str,
    /// Answers take this long.
    delay: f64,
    /// Gets and answers nothing in this part of the test.
    silent: std::ops::Range<f64>,
    /// Gets everything in this part of the test, but its answers are lost.
    mute: std::ops::Range<f64>,
    /// So many commands to start, or to stop, are lost.
    lost_starts: usize,
    lost_stops: usize,
    /// The connection breaks at so many commands to stop at once.
    broken_stops: usize,
    /// The answers to the first commands to start are lost.
    lost_start_answers: usize,
    /// The same for the test itself.
    lost_prepare_answers: usize,
    /// Reports that it is back at this phase from the time on.
    goes_back: Option<(f64, TestPhase)>,
    /// Reports about this test instead.
    confuses: Option<TestRef>,
    /// Fails so many requests per second.
    refused: f64,
    /// Another test, and how many stops it takes to end it.
    busy_with: Option<(TestRef, u32)>,
    refuses: Option<(RefusalCode, &'static str)>,
    /// Finds the configuration invalid, at once or while it loads.
    objects: Option<Objects>,
    fails_at: Option<f64>,
    /// Sends for so much longer than it should.
    overruns: f64,
    /// Loses the test at this time.
    restarts_at: Option<f64>,
    /// Fails to generate this many requests per second.
    generator_errors: f64,
    /// Requests that are missing in its event log.
    unlogged: u64,
    /// What it says when it fails.
    last_words: &'static str,
    /// Changes what it reports, and the counts of its result.
    lies: Option<fn(&mut WindowReport)>,
    /// Sends more of everything than there can be.
    is_flooding: bool,
    /// Time until a request completes, for the reports during the test.
    latency: f64,
    /// From then on, it answers as if it had another test.
    confused_at: Option<f64>,
    /// What it says about its machine at a time of the test.
    warns: fn(f64) -> Vec<String>,
    /// Who has used it before.
    last_uses: Vec<LastUse>,
    /// The same if somebody comes between the first look and the test.
    used_meanwhile: Option<LastUse>,
    lists: RevocationLists,
    refuses_lists: bool,
    /// As if they were only for some certificates.
    ignores_lists: bool,

    config: Option<PrepareRequest>,
    prepared: Option<Instant>,
    started: Option<Instant>,
    stopped: Option<Instant>,
    stops: u32,
    /// Whether the first stop cut the load off.
    cut_off: Option<bool>,
    /// The latest report that the leader has confirmed.
    heard: Duration,
    /// Rates with the time from which they applied.
    rates: Vec<(Instant, f64)>,
    /// The same for the number of requests that it may send.
    allowed: Vec<(Instant, u64)>,
    last_seq: u64,
    placement: Option<Placement>,
    /// For each time that it has got lists, the test that the leader has named.
    given_lists: Vec<Option<TestRef>>,
}

fn agent(id: &str) -> Fake {
    Fake {
        id: id.into(),
        certificate: "agent",
        certificate_until: SystemTime::UNIX_EPOCH,
        instance: format!("process {id}"),
        version: PROTOCOL_VERSION,
        workers: 1,
        loads_for: 0.0,
        drains_for: 0.0,
        capacity: f64::INFINITY,
        later: None,
        uploads_for: 0.0,
        far_from: "",
        delay: 0.0,
        silent: 0.0..0.0,
        mute: 0.0..0.0,
        lost_starts: 0,
        lost_stops: 0,
        broken_stops: 0,
        lost_start_answers: 0,
        lost_prepare_answers: 0,
        goes_back: None,
        confuses: None,
        refused: 0.0,
        busy_with: None,
        refuses: None,
        objects: None,
        fails_at: None,
        overruns: 0.0,
        restarts_at: None,
        generator_errors: 0.0,
        unlogged: 0,
        last_words: "out of memory",
        lies: None,
        is_flooding: false,
        latency: 0.0,
        confused_at: None,
        warns: |_| Vec::new(),
        last_uses: Vec::new(),
        used_meanwhile: None,
        lists: Vec::new(),
        refuses_lists: false,
        ignores_lists: false,
        config: None,
        prepared: None,
        started: None,
        stopped: None,
        stops: 0,
        cut_off: None,
        heard: Duration::ZERO,
        rates: Vec::new(),
        allowed: Vec::new(),
        last_seq: 0,
        placement: None,
        given_lists: Vec::new(),
    }
}

fn secs(secs: f64) -> Duration {
    Duration::from_secs_f64(secs)
}

#[derive(Clone, Copy, PartialEq)]
enum Objects {
    AtOnce,
    Later,
}

fn refused(code: RefusalCode, message: &str) -> NodeError {
    NodeError::Refused {
        code,
        message: message.into(),
    }
}

impl Fake {
    /// The leader confirms a report. A test that has ended does not go on.
    fn hear(&mut self, at_ms: u64) {
        if self.phase() < TestPhase::Draining {
            self.heard = self.heard.max(Duration::from_millis(at_ms));
        }
    }

    fn elapsed(&self) -> f64 {
        self.started.map_or(0.0, |s| s.elapsed().as_secs_f64())
    }

    /// When it stops sending, as far as is known now.
    fn end(&self) -> Option<Instant> {
        let request = self.config.as_ref()?;
        let lease = Duration::from_millis(request.lease_ms);
        let mut end = self.prepared? + self.heard + lease;
        if let Some(started) = self.started {
            end = end.min(started + request.config.duration + secs(self.overruns));
            for failure in [self.fails_at, self.restarts_at].into_iter().flatten() {
                end = end.min(started + secs(failure));
            }
        }
        Some(self.stopped.map_or(end, |stopped| end.min(stopped)))
    }

    fn phase(&self) -> TestPhase {
        let now = Instant::now();
        let end = self.end().unwrap();
        let failed = self
            .fails_at
            .is_some_and(|t| self.started.is_some() && self.elapsed() >= t);
        if now >= end {
            let drained = self.started.is_none() || failed || now >= end + secs(self.drains_for);
            return if drained {
                TestPhase::Finished
            } else {
                TestPhase::Draining
            };
        }
        match self.started {
            Some(_) => TestPhase::Running,
            None if now < self.prepared.unwrap() + secs(self.loads_for) => TestPhase::Preparing,
            None => TestPhase::Ready,
        }
    }

    fn capacity_at(&self, time: Instant) -> f64 {
        match (self.later, self.started) {
            (Some((from, capacity)), Some(started)) if time >= started + secs(from) => capacity,
            _ => self.capacity,
        }
    }

    /// The rate at which it sends at a time.
    fn rate_at(&self, time: Instant) -> f64 {
        if self.end().map_or(true, |end| time >= end) {
            return 0.0;
        }
        let rate = self.rates.iter().rev().find(|(from, _)| *from <= time);
        rate.map_or(0.0, |(_, rps)| rps.min(self.capacity_at(time)))
    }

    /// Requests that were sent and that could not be generated until a time, in
    /// steps of 10 ms. Those sent are never more than it is allowed to send.
    fn sent_until(&self, until: f64) -> (f64, f64) {
        let Some(started) = self.started else {
            return (0.0, 0.0);
        };
        let steps = (until * 100.0).round() as u32;
        (0..steps).fold((0.0_f64, 0.0_f64), |(sent, unsent), i| {
            let time = started + Duration::from_millis(10) * i + secs(0.001);
            let allowed = self.allowed.iter().rev().find(|(from, _)| *from <= time);
            let allowed = allowed.map_or(f64::INFINITY, |(_, n)| *n as f64);
            let more_sent = sent + self.rate_at(time) / 100.0;
            let more_sent = more_sent.min(allowed).max(sent);
            let due = if more_sent < allowed { 1.0 } else { 0.0 };
            (more_sent, unsent + due * self.generator_errors / 100.0)
        })
    }

    fn counts(&self, until: f64) -> Counts {
        let (sent, unsent) = self.sent_until(until);
        let requests = sent.round() as u64;
        Counts {
            requests,
            errors: (self.refused * until) as u64,
            not_connected: (self.refused * until) as u64,
            bytes_sent: requests * 10,
            bytes_received: requests * 1000,
            generator_errors: unsent.ceil() as u64,
            event_log_drops: self.unlogged,
            ..Default::default()
        }
    }

    fn window(&self) -> Option<WindowReport> {
        let seq = self.elapsed().floor() as u64;
        let totals = self.counts((seq as f64 - self.latency).max(0.0));
        let in_flight = self.counts(seq as f64).requests - totals.requests;
        let target_rps = self.rates.last()?.1;
        let mut window = WindowReport {
            seq,
            elapsed_secs: seq as f64,
            totals,
            measured: totals,
            target_rps,
            in_flight: in_flight.max(3),
            ..Default::default()
        };
        let histogram = &mut window.histograms.response_time;
        histogram.record_n(10_000_000, totals.requests).unwrap();
        let load = SignalReport {
            sum: totals.requests as f64 * 5.0,
            count: totals.requests,
            max: 9.0,
            last: 5.0,
            last_at: window.elapsed_secs,
        };
        let http = self.config.as_ref()?.config.protocol.http()?;
        for signal in &http.response_signal_headers {
            window.signals.insert(signal.signal_name().into(), load);
        }
        if target_rps > self.capacity_at(Instant::now()) {
            window.saturation.assessment = SaturationAssessment::ClientSaturated;
        }
        if let Some(lie) = self.lies {
            lie(&mut window);
        }
        (seq > 0).then_some(window)
    }
}

fn too_many_headers() -> HeaderCounts {
    let values = |n| HeaderValues {
        values: (0..n).map(|i| (format!("{i:0100}"), 1)).collect(),
        other: 0,
    };
    let mut headers: HeaderCounts = (0..10_000)
        .map(|i| (format!("invented-{i}"), values(1)))
        .collect();
    headers.insert("x-cache".into(), values(10_000));
    headers
}

fn too_long_errors() -> FirstErrors<f64> {
    // `add` would shorten it.
    let error = json!({"broken": [1.0, "x".repeat(1_000_000)]});
    serde_json::from_value(error).unwrap()
}

fn too_many_reasons() -> SaturationInfo {
    let worst = WorkerDrops {
        worker: 1,
        cpu: None,
        requests_due: 9,
        backpressure_drops: 1,
    };
    SaturationInfo {
        client_signals: vec![ClientSignal::LateStarts; 10_000],
        worst_workers: vec![worst; 10_000],
        ..Default::default()
    }
}

#[derive(Clone, Default)]
struct Cluster(
    Rc<RefCell<BTreeMap<String, Fake>>>,
    /// The lists of the leader.
    Rc<RefCell<RevocationLists>>,
);

impl Cluster {
    /// Agents whose address is their ID with a port.
    fn of(agents: &[Fake]) -> Self {
        let agents = agents.iter().map(|a| (format!("{}:1", a.id), a.clone()));
        Self(Rc::new(RefCell::new(agents.collect())), Rc::default())
    }

    fn get(&self, id: &str) -> Fake {
        self.0.borrow()[&format!("{id}:1")].clone()
    }

    /// Requests per second of all agents.
    fn rate(&self) -> f64 {
        let agents = self.0.borrow();
        agents.values().map(|a| a.rate_at(Instant::now())).sum()
    }

    /// Reach the agent and let it handle a command.
    async fn deliver<T>(
        &self,
        addr: &str,
        handle: impl FnOnce(&mut Fake) -> Result<T, NodeError>,
    ) -> Result<T, NodeError> {
        let Some((delay, silent, mute)) = self.0.borrow().get(addr).map(|a| {
            let during =
                |part: &std::ops::Range<f64>| a.started.is_some() && part.contains(&a.elapsed());
            (a.delay, during(&a.silent), during(&a.mute))
        }) else {
            return Err(NodeError::NoAnswer("connection refused".into()));
        };
        if silent {
            std::future::pending::<()>().await;
        }
        let answer = handle(self.0.borrow_mut().get_mut(addr).unwrap());
        if mute {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(secs(delay)).await;
        answer
    }

    /// Same, for a command about a test.
    async fn command<T>(
        &self,
        addr: &str,
        test: &TestRef,
        handle: impl FnOnce(&mut Fake) -> Result<T, NodeError>,
    ) -> Result<T, NodeError> {
        self.deliver(addr, |a| {
            let restarted = a.restarts_at.is_some_and(|t| a.elapsed() >= t);
            match &a.config {
                Some(config) if config.test == *test && !restarted => {}
                _ => return Err(refused(RefusalCode::WrongTest, "never heard of it")),
            }
            handle(a)
        })
        .await
    }

    /// Whether this message is one of those that get lost.
    fn loses(&self, addr: &str, counter: fn(&mut Fake) -> &mut usize) -> bool {
        let mut agents = self.0.borrow_mut();
        let left = agents.get_mut(addr).map(counter);
        left.filter(|left| **left > 0)
            .map(|left| *left -= 1)
            .is_some()
    }

    async fn rate_command(
        &self,
        addr: &str,
        request: &RateRequest,
        expected: TestPhase,
    ) -> Result<(), NodeError> {
        self.command(addr, &request.test, |a| {
            assert!(request.seq > a.last_seq, "rates have to be in order");
            a.last_seq = request.seq;
            a.hear(request.heard_ms);
            if a.phase() != expected {
                return Err(refused(RefusalCode::WrongPhase, "not now"));
            }
            a.started.get_or_insert_with(Instant::now);
            a.rates.push((Instant::now(), request.rps));
            if let Some(n) = request.max_requests {
                let before = a.allowed.last().map_or(0, |(_, n)| *n);
                assert!(n >= before, "{n} < {before}");
                a.allowed.push((Instant::now(), n));
            }
            Ok(())
        })
        .await
    }
}

impl NodeClient for Cluster {
    fn certificate(&self, addr: &str) -> Option<AgentCertificate> {
        let agents = self.0.borrow();
        let agent = agents.get(addr)?;
        Some(AgentCertificate {
            name: Some(agent.certificate.parse().unwrap()),
            until: agent.certificate_until,
            der: Vec::new(),
        })
    }

    fn agent_lasts(&self, _: &str, _: Duration) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn leader_lasts(&self, _: Duration) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn name(&self) -> Name {
        "leader1".parse().unwrap()
    }

    fn revocation_lists(&self) -> (RevocationLists, String) {
        let lists = self.1.borrow();
        (lists.clone(), json!(*lists).to_string())
    }

    async fn revoke(
        &self,
        addr: &str,
        request: &RevokedRequest,
    ) -> Result<RevokedAnswer, NodeError> {
        self.deliver(addr, |a| {
            a.given_lists.push(request.test.clone());
            if a.refuses_lists {
                return Err(refused(RefusalCode::Invalid, "too long"));
            }
            for list in serde_json::from_str::<RevocationLists>(&request.lists).unwrap() {
                let same_ca = a.lists.iter_mut().filter(|own| own.ca == list.ca);
                let same_ca = same_ca.filter(|_| !a.ignores_lists);
                for own in same_ca.filter(|own| own.number < list.number) {
                    *own = list.clone();
                }
            }
            Ok(RevokedAnswer {
                revocation_lists: a.lists.clone(),
            })
        })
        .await
    }

    async fn describe(&self, addr: &str) -> Result<NodeDescription, NodeError> {
        self.deliver(addr, |a| {
            Ok(NodeDescription {
                node: NodeInfo {
                    id: NodeId(a.id.clone()),
                    // What an agent that listens on all interfaces knows.
                    addr: "0.0.0.0:1".into(),
                    cores: a.workers,
                    state: NodeState::Idle,
                },
                protocol_version: a.version,
                release: "1.2.3".into(),
                instance: a.instance.clone(),
                busy_with: a.busy_with.as_ref().map(|(test, _)| test.clone()),
                last_uses: a.last_uses.clone(),
                revocation_lists: a.lists.clone(),
            })
        })
        .await
    }

    async fn prepare(
        &self,
        addr: &str,
        request: &PrepareRequest,
    ) -> Result<PrepareAnswer, NodeError> {
        let mut upload = self.0.borrow()[addr].uploads_for;
        if self.0.borrow()[addr].far_from == request.test.leader_id {
            upload += 1.0;
        }
        tokio::time::sleep(secs(upload)).await;
        let answer = self.deliver(addr, |a| {
            if let Some((code, why)) = a.refuses {
                return Err(refused(code, why));
            }
            let other = a.config.as_ref().is_some_and(|c| c.test != request.test);
            if a.busy_with.is_some() || (other && a.phase() != TestPhase::Finished) {
                return Err(refused(RefusalCode::Busy, "busy"));
            }
            if a.objects == Some(Objects::AtOnce) {
                return Err(refused(RefusalCode::Invalid, "bad option"));
            }
            a.config = Some(request.clone());
            a.prepared = Some(Instant::now());
            let by_this_leader = |used: &&LastUse| used.leader == "leader1";
            let before = a.last_uses.iter().find(by_this_leader).cloned();
            Ok(PrepareAnswer {
                use_id: format!("{} at {}", request.test.test_id, a.id),
                last_use: a.used_meanwhile.clone().or(before),
            })
        });
        let answer = answer.await;
        if self.loses(addr, |a| &mut a.lost_prepare_answers) {
            std::future::pending::<()>().await;
        }
        answer
    }

    async fn start(&self, addr: &str, request: &StartRequest) -> Result<(), NodeError> {
        if self.loses(addr, |a| &mut a.lost_starts) {
            std::future::pending::<()>().await;
        }
        let answer = self
            .rate_command(addr, &request.rate, TestPhase::Ready)
            .await;
        if let Some(agent) = self.0.borrow_mut().get_mut(addr) {
            agent.placement = Some(request.placement);
        }
        if self.loses(addr, |a| &mut a.lost_start_answers) {
            std::future::pending::<()>().await;
        }
        answer
    }

    async fn set_rate(&self, addr: &str, request: &RateRequest) -> Result<(), NodeError> {
        self.rate_command(addr, request, TestPhase::Running).await
    }

    async fn report(&self, addr: &str, request: &ReportRequest) -> Result<TestReport, NodeError> {
        self.command(addr, &request.test, |a| {
            a.hear(request.heard_ms);
            let phase = a.phase();
            let failed = a.fails_at.is_some() && phase == TestPhase::Finished;
            let objects = a.objects.is_some();
            let other = TestRef {
                test_id: "other".into(),
                leader_id: "x".into(),
            };
            let is_confused = a.confused_at.is_some_and(|at| a.elapsed() >= at);
            let mut report = TestReport {
                test: match &a.confuses {
                    _ if is_confused => other,
                    Some(test) => test.clone(),
                    None => request.test.clone(),
                },
                at_ms: a.prepared.unwrap().elapsed().as_millis() as u64,
                phase: match a.goes_back {
                    _ if objects => TestPhase::Finished,
                    Some((from, earlier)) if a.elapsed() >= from => earlier,
                    _ => phase,
                },
                error: (failed || objects).then(|| a.last_words.into()),
                invalid: objects,
                warnings: (a.warns)(a.elapsed()),
                workers: a.workers,
                window: a.window(),
                details: None,
            };
            if a.is_flooding {
                report.warnings = (0..10_000).map(|i| format!("{i}")).collect();
                report.details = Some(too_many_details());
                if let Some(window) = &mut report.window {
                    let value = window.signals["load"];
                    let more = (0..10_000).map(|i| (format!("invented {i}"), value));
                    window.signals.extend(more);
                    window.header_counts = too_many_headers();
                    window.first_errors = too_long_errors();
                    window.saturation = too_many_reasons();
                    window.load = Some(Load {
                        longest_delays_ns: vec![1; 10_000],
                        ..Default::default()
                    });
                }
            }
            Ok(report)
        })
        .await
    }

    async fn stop(&self, addr: &str, request: &StopRequest) -> Result<(), NodeError> {
        if self.loses(addr, |a| &mut a.lost_stops) {
            std::future::pending::<()>().await;
        }
        if request.now && self.loses(addr, |a| &mut a.broken_stops) {
            return Err(NodeError::NoAnswer("connection reset by peer".into()));
        }
        let ended = self.0.borrow_mut().get_mut(addr).and_then(|a| {
            let (test, left) = a.busy_with.as_mut()?;
            (*test == request.test).then_some(())?;
            *left -= if request.now { *left } else { 1 };
            if *left == 0 {
                a.busy_with = None;
            }
            Some(())
        });
        if ended.is_some() {
            return Ok(());
        }
        self.command(addr, &request.test, |a| {
            a.stopped.get_or_insert_with(Instant::now);
            a.cut_off.get_or_insert(!request.load_ended);
            if request.now {
                a.drains_for = 0.0;
            }
            a.stops += 1;
            Ok(())
        })
        .await
    }

    async fn result(&self, addr: &str, request: &TestRequest) -> Result<TestOutcome, NodeError> {
        self.command(addr, &request.test, |a| {
            assert_eq!(a.phase(), TestPhase::Finished);
            let Some(started) = a.started else {
                return Ok(TestOutcome {
                    error: None,
                    result: None,
                });
            };
            let sending = a.end().unwrap() - started;
            let mut counts = a.counts(sending.as_secs_f64());
            if let Some(lie) = a.lies {
                let mut report = WindowReport::default();
                lie(&mut report);
                counts.requests -= report.measured.requests;
            }
            let mut result = NodeResult {
                duration_secs: sending.as_secs_f64(),
                last_sent_secs: sending.as_secs_f64(),
                tally: Tally {
                    counts,
                    abandoned_requests: Some(1),
                    packets: PacketCounterDeltas {
                        sent: 10,
                        received: 5,
                        lost: 1,
                        given_up: 4,
                        surplus: 0,
                    },
                    ..Default::default()
                },
                ..Default::default()
            };
            if a.is_flooding {
                result.tally.header_counts = too_many_headers();
                result.tally.first_errors = too_long_errors();
                result.saturation = too_many_reasons();
            }
            let histogram = &mut result.tally.histograms.response_time;
            histogram.record_n(10_000_000, counts.requests).unwrap();
            Ok(TestOutcome {
                error: a.fails_at.map(|_| a.last_words.into()),
                result: Some(result),
            })
        })
        .await
    }
}

fn too_many_details() -> Details {
    let thread = json!({ "role": "timer", "figures": {} });
    let line = json!({ "number": 1, "age_ms": 0, "level": "info", "text": "x".repeat(1_000) });
    let details = json!({ "threads": vec![thread; 5_000], "lines": vec![line; 5_000] });
    serde_json::from_value(details).unwrap()
}

fn config(duration: u64) -> TestConfig {
    TestConfig {
        duration: Duration::from_secs(duration),
        control_interval: Duration::from_secs(3),
        ..Default::default()
    }
}

type Coordinator = DistributedCoordinator<Cluster>;

/// A coordinator that wants 100 requests per second.
fn coordinator(cluster: &Cluster, config: TestConfig) -> Coordinator {
    coordinator_of("l", cluster, config)
}

fn coordinator_of(leader_id: &str, cluster: &Cluster, config: TestConfig) -> Coordinator {
    let mut leader = scheduled_of(leader_id, cluster, config);
    leader.set_rate_controller(Box::new(StaticRateController::new(100.0)));
    leader
}

/// A coordinator with the rate that the configuration says.
fn scheduled(cluster: &Cluster, config: TestConfig) -> Coordinator {
    scheduled_of("l", cluster, config)
}

fn scheduled_of(leader_id: &str, cluster: &Cluster, config: TestConfig) -> Coordinator {
    let addrs = cluster.0.borrow().keys().cloned().collect();
    let test = TestRef {
        test_id: "t".into(),
        leader_id: leader_id.into(),
    };
    DistributedCoordinator::new(cluster.clone(), addrs, config, test)
}

/// What happened during a run.
struct Seen {
    result: netanvil_types::Result<DistributedTestResult>,
    progress: Vec<LiveView>,
    /// Requests per second of the whole cluster, 10 times per second.
    rates: Vec<f64>,
}

impl Seen {
    fn result(&self) -> &DistributedTestResult {
        self.result.as_ref().unwrap()
    }

    fn error(&self) -> String {
        self.result.as_ref().unwrap_err().to_string()
    }

    fn highest_rate(&self) -> f64 {
        self.rates.iter().copied().fold(0.0, f64::max)
    }
}

async fn run(cluster: &Cluster, mut leader: Coordinator) -> Seen {
    let progress = Rc::new(RefCell::new(Vec::new()));
    let sink = progress.clone();
    leader.on_progress(move |update| sink.borrow_mut().push(update.clone()));
    let mut rates = Vec::new();
    let result = {
        let running = leader.run();
        tokio::pin!(running);
        loop {
            tokio::select! {
                biased;
                result = &mut running => break result,
                _ = tokio::time::sleep(Duration::from_millis(100)) => rates.push(cluster.rate()),
            }
        }
    };
    Seen {
        result,
        progress: progress.take(),
        rates,
    }
}

#[tokio::test(start_paused = true)]
async fn the_clock_starts_when_every_agent_is_ready() {
    let slow = Fake {
        loads_for: 20.0,
        ..agent("slow")
    };
    let cluster = Cluster::of(&[agent("a"), slow]);
    let before = Instant::now();
    let seen = run(&cluster, coordinator(&cluster, config(10))).await;
    assert!(before.elapsed() >= secs(30.0));
    let result = seen.result();
    assert_eq!(result.error, None);
    assert_eq!(result.duration, secs(10.0));
    assert_eq!(result.tally.counts.requests, 1000);
    for node in &result.nodes {
        assert_eq!(node.status, NodeStatus::Completed);
        assert_eq!(node.result.tally.counts.requests, 500, "{}", node.id);
        assert!(node.addr.starts_with(&node.id.0), "{}", node.addr);
    }
    assert_eq!(seen.highest_rate(), 100.0);
}

/// Agents get a new rate when it is due, not when the leader asks how they are
/// doing. One that does not answer delays that for the others by a second.
#[tokio::test(start_paused = true)]
async fn steps_take_effect_at_their_time() {
    let steps = [(0.0, 50.0), (0.5, 500.0), (2.0, 100.0), (4.2, 200.0)];
    let rate = netanvil_types::RateConfig::Step {
        steps: steps.map(|(at, rps)| (secs(at), rps)).into(),
    };
    let silent = Fake {
        silent: 2.5..100.0,
        ..agent("b")
    };
    for (second, delay) in [(agent("b"), 0.0), (silent, 0.8)] {
        let cluster = Cluster::of(&[agent("a"), second]);
        let config = TestConfig {
            rate: rate.clone(),
            ..config(6)
        };
        run(&cluster, scheduled(&cluster, config)).await;
        let a = cluster.get("a");
        let mut changes: Vec<(f64, f64)> = Vec::new();
        for (at, rps) in &a.rates {
            if changes.last().map_or(true, |(_, last)| last != rps) {
                let at = at.duration_since(a.started.unwrap());
                changes.push((at.as_secs_f64(), *rps));
            }
        }
        assert_eq!(changes.len(), 4, "{changes:?}");
        for ((at, rps), (due, total)) in changes.iter().zip(steps) {
            assert_eq!(*rps, total / 2.0, "{changes:?}");
            let late = if due > 4.0 { delay } else { 0.0 };
            assert!((at - due - late).abs() < 0.01, "{changes:?}");
        }
    }
}

/// All commands that change the rate without a look at measurements. The agents
/// get their shares at once, with the longest control interval that there is.
#[tokio::test(start_paused = true)]
async fn commands_change_the_rate_at_once() {
    use serde_json::{json, Value};
    let hold = |rps: f64| ("hold", json!(rps));
    let release = || ("release", json!(null));
    let adaptive = json!({ "type": "Adaptive",
        "bounds": { "min_rps": 20.0, "max_rps": 1000.0 },
        "constraints": [],
    });
    let steps = vec![(secs(0.0), 20.0), (secs(3000.0), 500.0)];
    /// A command with its parameters, and the total rate that it leads to.
    type Case = ((&'static str, Value), f64);
    let tests: [(RateConfig, Vec<Case>); 3] = [
        (
            RateConfig::Static { rps: 20.0 },
            vec![
                (hold(500.0), 500.0),
                (release(), 20.0),
                (("set_rate", json!({ "rps": 300.0 })), 300.0),
                (hold(0.0), 0.0),
                (release(), 300.0),
            ],
        ),
        (
            RateConfig::Step { steps },
            vec![
                (("jump_to_step", json!({ "step_index": 1 })), 500.0),
                (("set_step_rps", json!({ "rps": 400.0 })), 400.0),
                (hold(0.0), 0.0),
                (release(), 400.0),
            ],
        ),
        (
            serde_json::from_value(adaptive).unwrap(),
            vec![
                (("set_min_rps", json!({ "min_rps": 500.0 })), 500.0),
                (hold(800.0), 800.0),
                (release(), 800.0),
                (("set_max_rps", json!({ "max_rps": 600.0 })), 600.0),
                (hold(0.0), 0.0),
                (release(), 500.0),
            ],
        ),
    ];
    let local = tokio::task::LocalSet::new();
    for (rate, commands) in tests {
        let cluster = Cluster::of(&[agent("a"), agent("b")]);
        let config = TestConfig {
            rate,
            control_interval: secs(60.0),
            ..config(30)
        };
        let leader = scheduled(&cluster, config);
        let sender = leader.commands();
        let agents = cluster.clone();
        let user = async move {
            // Between two reports of the agents.
            tokio::time::sleep(secs(4.3)).await;
            assert_eq!(agents.rate(), 20.0);
            for ((name, params), expected) in commands {
                let command = match name {
                    "hold" => LeaderCommand::Hold(HoldCommand::Hold(params.as_f64().unwrap())),
                    "release" => LeaderCommand::Hold(HoldCommand::Release),
                    _ => LeaderCommand::UpdateController {
                        action: name.into(),
                        params,
                        reply: flume::bounded(1).0,
                    },
                };
                sender.send(command).unwrap();
                tokio::time::sleep(secs(0.05)).await;
                assert_eq!(agents.rate(), expected, "{name}");
            }
        };
        let run = async { tokio::join!(run(&cluster, leader), user).0 };
        local.run_until(run).await.result();
    }
}

/// The leader looks after its agents however often the rate changes.
#[tokio::test(start_paused = true)]
async fn agents_are_watched_while_the_rate_changes_all_the_time() {
    let steps = |every: f64, interval, duration| TestConfig {
        rate: netanvil_types::RateConfig::Step {
            steps: (0..(duration as f64 / every) as u32)
                .map(|i| (secs(every) * i, 100.0 + f64::from(i % 2)))
                .collect(),
        },
        control_interval: Duration::from_secs(interval),
        ..config(duration)
    };

    // The next change is due before the leader gives up on the last.
    let silent = Fake {
        silent: 2.0..1000.0,
        ..agent("b")
    };
    for (every, interval) in [(1.0, 1), (0.05, 1), (1.0, 3), (0.05, 3)] {
        let cluster = Cluster::of(&[agent("a"), silent.clone()]);
        let config = steps(every, interval, 30);
        let seen = run(&cluster, scheduled(&cluster, config)).await;
        let status: Vec<_> = seen.result().nodes.iter().map(|n| n.status).collect();
        let case = format!("steps of {every}s, interval of {interval}s");
        assert_eq!(status, [NodeStatus::Completed, NodeStatus::Lost], "{case}");
        // The other one has taken over, after 16 seconds at the latest.
        assert!(seen.rates[180] >= 100.0, "{case}: {}", seen.rates[180]);
    }

    // The same with an agent that only takes longer to answer than a step.
    let distant = Fake {
        delay: 0.06,
        refused: 10.0,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), distant.clone()]);
    let config = steps(0.05, 1, 30);
    let seen = run(&cluster, scheduled(&cluster, config.clone())).await;
    assert_eq!(seen.result().error, None);
    let requests = seen.result().tally.counts.requests;
    assert!((2995..=3035).contains(&requests), "{requests}");

    // Limits are checked as well: 50 errors are reached after 5 seconds.
    let config = TestConfig {
        max_errors: Some(50),
        ..config
    };
    let cluster = Cluster::of(&[agent("a"), distant]);
    let before = Instant::now();
    let seen = run(&cluster, scheduled(&cluster, config)).await;
    assert_eq!(seen.result().error, None);
    let took = before.elapsed().as_secs_f64();
    assert!((5.0..8.0).contains(&took), "{took}");
}

#[tokio::test(start_paused = true)]
async fn the_result_has_what_happened_after_the_last_report() {
    let slow = Fake {
        drains_for: 8.0,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), slow]);
    let before = Instant::now();
    // The last tick is after 9 seconds.
    let seen = run(&cluster, coordinator(&cluster, config(11))).await;
    let result = seen.result();
    assert_eq!(result.tally.counts.requests, 1100);
    assert_eq!(result.tally.histograms.response_time.len(), 1100);
    assert_eq!(result.tally.abandoned_requests, Some(2));
    assert_eq!(
        result.tally.packets.describe_loss().unwrap(),
        "10.00% to 50.00% (2 of 20 datagrams got no reply; gave up early on 8)"
    );
    let document = serde_json::to_value(result.document(&[])).unwrap();
    assert_eq!(
        document["packets"]["loss_ratio"],
        serde_json::json!({"min": 0.1, "max": 0.5})
    );
    assert_eq!(document["packets"]["given_up"], 8);
    assert_eq!(seen.progress.last().unwrap().totals.total_requests, 1100);
    // The agents are free for the next test.
    assert!(before.elapsed() >= secs(19.0));
    assert_eq!(cluster.get("b").stopped, None, "not cut short");
}

#[tokio::test(start_paused = true)]
async fn without_every_agent_nothing_starts() {
    let nameless = Fake {
        id: "a\nb".into(),
        ..agent("a")
    };
    let cluster = Cluster::of(&[nameless]);
    let error = run(&cluster, coordinator(&cluster, config(10)))
        .await
        .error();
    assert!(error.contains("line breaks") && error.contains("--node-id"));

    let gone = coordinator(&Cluster::default(), config(10));
    let error = run(&Cluster::default(), gone).await.error();
    assert!(error.contains("no agents"), "{error}");

    let busy = Fake {
        refuses: Some((RefusalCode::Busy, "busy with somebody else's test")),
        ..agent("busy")
    };
    let cluster = Cluster::of(&[agent("a"), busy, agent("c")]);
    let seen = run(&cluster, coordinator(&cluster, config(10))).await;
    let error = seen.error();
    assert!(error.contains("1 of 3 agents"), "{error}");
    assert!(
        error.contains("busy (busy:1): busy with somebody"),
        "{error}"
    );
    for id in ["a", "c"] {
        assert_eq!(cluster.get(id).phase(), TestPhase::Finished);
    }
    assert_eq!(seen.highest_rate(), 0.0);

    let stuck = Fake {
        loads_for: 1000.0,
        ..agent("stuck")
    };
    let cluster = Cluster::of(&[agent("a"), stuck]);
    let error = run(&cluster, coordinator(&cluster, config(10)))
        .await
        .error();
    assert!(
        error.contains("stuck") && error.contains("ready in time"),
        "{error}"
    );
    assert_eq!(cluster.get("a").phase(), TestPhase::Finished);
}

/// Each reaches another agent first.
#[tokio::test(start_paused = true)]
async fn of_two_leaders_that_want_the_same_agents_one_gets_them() {
    let agents = [("a", "right"), ("b", "left")];
    let agents = agents.map(|(id, far_from)| Fake {
        far_from,
        ..agent(id)
    });
    let cluster = Cluster::of(&agents);
    let leader = |id| run(&cluster, coordinator_of(id, &cluster, config(10)));
    let (left, right) = tokio::join!(leader("left"), leader("right"));
    assert_eq!(left.result().error, None);
    assert_eq!(left.result().tally.counts.requests, 1000);
    assert!(right.error().contains("a (a:1): busy"), "{}", right.error());
}

/// Whoever asked for the test has to know whether another attempt can help.
#[tokio::test(start_paused = true)]
async fn a_configuration_is_invalid_if_that_is_all_that_agents_object_to() {
    let objecting = |id, how| Fake {
        objects: Some(how),
        ..agent(id)
    };
    let busy = || Fake {
        refuses: Some((RefusalCode::Busy, "busy")),
        ..agent("busy")
    };
    use Objects::*;
    for (agents, invalid) in [
        (vec![objecting("a", AtOnce)], true),
        (vec![objecting("a", Later)], true),
        (vec![objecting("a", AtOnce), agent("b")], true),
        (vec![objecting("a", Later), objecting("b", AtOnce)], true),
        (vec![objecting("a", AtOnce), busy()], false),
        (vec![busy()], false),
    ] {
        let cluster = Cluster::of(&agents);
        let seen = run(&cluster, coordinator(&cluster, config(5))).await;
        let error = seen.result.as_ref().unwrap_err();
        let is_invalid = matches!(error, NetAnvilError::Config(_));
        assert_eq!(is_invalid, invalid, "{error}");
        assert_eq!(seen.highest_rate(), 0.0);
    }
}

#[tokio::test(start_paused = true)]
async fn agents_that_cannot_work_together_are_named() {
    let error = |agents: Vec<Fake>| async move {
        // The fake cluster needs different keys for equal IDs.
        let cluster = Cluster::default();
        for (i, agent) in agents.into_iter().enumerate() {
            cluster.0.borrow_mut().insert(format!("host{i}:1"), agent);
        }
        *cluster.1.borrow_mut() = vec![list("X", Some(2))];
        let error = run(&cluster, coordinator(&cluster, config(5)))
            .await
            .error();
        for agent in cluster.0.borrow().values() {
            assert!(agent.config.is_none(), "prepared: {error}");
            // Nobody knows what one of another version would make of a list.
            let given = agent.given_lists.len();
            assert_eq!(given, usize::from(agent.version == PROTOCOL_VERSION));
        }
        error
    };
    let agent = |id: &str| Fake {
        lists: vec![list("X", Some(1))],
        ..agent(id)
    };
    let old = Fake {
        version: 0,
        ..agent("b")
    };
    let e = error(vec![agent("a"), old]).await;
    assert!(e.contains("host1:1: it runs 1.2.3 with version 0"), "{e}");
    assert!(e.contains(RELEASE), "{e}");

    let namesake = Fake {
        instance: "another".into(),
        ..agent("a")
    };
    let e = error(vec![agent("a"), namesake]).await;
    assert!(
        e.contains("host1:1: has the same node ID as host0:1"),
        "{e}"
    );
    let e = error(vec![agent("a"), agent("a")]).await;
    assert!(e.contains("host1:1: is the same agent as host0:1"), "{e}");

    // What an agent calls itself proves nothing.
    let named = |id: &str, certificate| Fake {
        certificate,
        ..agent(id)
    };
    for (first, second, thief, name, owner) in [
        (("x:1", "x"), ("host0:1", "y"), 1, "host0:1", 0),
        (("host1:1", "x"), ("y:1", "y"), 0, "host1:1", 1),
        (("x:1", "x"), ("x", "y"), 1, "x", 0),
        (("x:1", "x"), ("x:2", "y"), 1, "x:2", 0),
        (("y:1", "x"), ("y:2", "y"), 0, "y:1", 1),
    ] {
        let agents = [first, second].map(|(id, certificate)| named(id, certificate));
        let e = error(agents.into()).await;
        let expected = format!(
            "host{thief}:1: calls itself '{name}', but that is the name of the agent at \
             host{owner}:1; use --node-id to change it"
        );
        assert!(e.contains(&expected), "{e}");
    }

    let cluster = Cluster::of(&[agent("a")]);
    let test = TestRef {
        test_id: "t".into(),
        leader_id: "l".into(),
    };
    let addrs = vec!["a:1".into(), "off:1".into()];
    let leader = DistributedCoordinator::new(cluster.clone(), addrs, config(5), test);
    let e = run(&cluster, leader).await.error();
    assert!(
        e.contains("1 of 2") && e.contains("off:1: connection refused"),
        "{e}"
    );
}

/// Not even if they share a machine, and its certificate.
#[tokio::test(start_paused = true)]
async fn agents_that_have_names_of_their_own_work_together() {
    let named = |id: &str, certificate| Fake {
        certificate,
        ..agent(id)
    };
    // The address, what is there calls itself, and what its certificate says.
    for agents in [
        [("m:1", "m:1", "m"), ("m:2", "m:2", "m")],
        [("m:1", "1f2e:1", "m"), ("n:1", "3d4c:1", "n")],
        [("m:1", "left", "shared"), ("n:1", "right", "shared")],
        [("m:1", "shared", "shared"), ("n:1", "right", "shared")],
    ] {
        let cluster = Cluster::default();
        for (addr, id, certificate) in agents {
            let agent = named(id, certificate);
            cluster.0.borrow_mut().insert(addr.into(), agent);
        }
        let seen = run(&cluster, coordinator(&cluster, config(5))).await;
        let result = seen.result();
        assert_eq!(result.error, None, "{agents:?}");
        let known: Vec<_> = result
            .nodes
            .iter()
            .map(|node| {
                let certificate = node.certificate.as_ref().unwrap();
                (node.addr.as_str(), node.id.0.as_str(), certificate.as_str())
            })
            .collect();
        assert_eq!(known, agents);
    }
}

/// The lease lasts 10.5 seconds with a control interval of 3 seconds.
#[tokio::test(start_paused = true)]
async fn a_short_silence_is_tolerated() {
    let quiet = Fake {
        silent: 4.0..11.0,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), quiet]);
    let seen = run(&cluster, coordinator(&cluster, config(30))).await;
    let result = seen.result();
    assert_eq!(result.error, None);
    assert_eq!(result.tally.counts.requests, 3000);
    // The silent agent is still sending, so nobody else may take its share.
    assert_eq!(seen.highest_rate(), 100.0);
    assert!(cluster.get("a").rates.iter().all(|(_, rps)| *rps == 50.0));
    // Nor does it delay the others: one rate per interval.
    assert_eq!(cluster.get("a").rates.len(), 10);
}

#[tokio::test(start_paused = true)]
async fn the_others_take_over_from_a_lost_agent() {
    let dies = Fake {
        silent: 4.0..1000.0,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), dies, agent("c")]);
    let seen = run(&cluster, coordinator(&cluster, config(60))).await;
    let result = seen.result();
    assert!(seen.highest_rate() < 100.001, "{}", seen.highest_rate());
    assert_eq!(cluster.get("a").rates.last().unwrap().1, 50.0);
    let status: Vec<_> = result.nodes.iter().map(|n| n.status).collect();
    use NodeStatus::*;
    assert_eq!(status, [Completed, Lost, Completed]);
    let error = result.error.as_ref().unwrap();
    assert!(
        error.contains("1 of 3") && error.contains("b (b:1)"),
        "{error}"
    );
    // What it reported after 3 seconds, not nothing.
    assert_eq!(result.nodes[1].result.tally.counts.requests, 100);
    let last_tick = &seen.progress[seen.progress.len() - 2];
    let agents = last_tick.agents.as_ref().unwrap();
    let active: Vec<_> = agents.iter().map(|a| a.active).collect();
    assert_eq!(active, [true, false, true]);
    let rates: Vec<_> = agents.iter().map(|a| a.target_rps).collect();
    assert_eq!(rates, [50.0, 0.0, 50.0]);
    assert_eq!(cluster.get("b").stops, 0, "it hears nothing");
    assert_eq!(
        last_tick.window.as_ref().unwrap().request_rate_rps,
        100.0,
        "without the lost agent"
    );
}

/// As in the result, during the test and after it.
#[tokio::test(start_paused = true)]
async fn live_latencies_do_not_have_those_of_the_warmup() {
    let warms_up = Fake {
        lies: Some(|window| {
            let mut warmup = LatencyHistograms::default();
            let requests = window.totals.requests.min(200);
            warmup.response_time.record_n(10_000_000, requests).unwrap();
            window.measured.requests -= requests;
            window.warmup = Some(warmup);
        }),
        ..agent("a")
    };
    let cluster = Cluster::of(&[warms_up]);
    let seen = run(&cluster, coordinator(&cluster, config(9))).await;
    let during = seen.progress.iter().filter(|view| view.window.is_some());
    let counts: Vec<_> = during
        .map(|view| (view.latencies.count(), view.totals.total_requests))
        .collect();
    assert!(counts.contains(&(100, 100)), "{counts:?}");
    for (latencies, requests) in counts {
        assert_eq!(latencies, requests);
    }
}

/// The waits are those of all requests, the service times those of the successful ones.
#[tokio::test(start_paused = true)]
async fn the_live_view_has_the_waits_for_connections_of_all_agents() {
    fn times(window: &mut WindowReport, successful: u64, wait_ns: u64, service_ns: u64) {
        let service = &mut window.histograms.service_time;
        service.record_n(service_ns, successful).unwrap();
        let s = &mut window.saturation;
        s.connection_wait_mean_ns = wait_ns;
        s.connection_wait_max_ns = 2 * wait_ns;
        s.service_time_usual_ns = Some(service_ns);
        s.service_time_mean_ns = Some(2 * service_ns);
    }
    let near = Fake {
        lies: Some(|w| times(w, w.totals.requests, 0, 10_000_000)),
        ..agent("a")
    };
    // Only one of five requests succeeds.
    let far = Fake {
        lies: Some(|w| {
            times(w, w.totals.requests / 5, 30_000_000, 70_000_000);
            w.saturation.assessment = SaturationAssessment::WaitedForConnections;
            w.saturation.client_signals = vec![ClientSignal::TooFewConnections];
        }),
        ..agent("b")
    };
    let cluster = Cluster::of(&[near, far]);
    let seen = run(&cluster, coordinator(&cluster, config(9))).await;
    let mut windows = seen.progress.iter().rev().filter_map(|v| v.window.as_ref());
    let s = &windows.next().unwrap().saturation;
    let near = |ms: Option<f64>, expected: f64| {
        let ms = ms.unwrap();
        assert!((ms - expected).abs() < 0.1, "{ms}, not {expected}");
    };
    near(s.connection_wait_mean_ms, 15.0);
    near(s.connection_wait_max_ms, 60.0);
    near(s.service_time_usual_ms, 20.0);
    near(s.service_time_mean_ms, 40.0);
    assert!(s.has_too_few_connections());
    let assessment = s.assessment.unwrap();
    assert_eq!(assessment, SaturationAssessment::WaitedForConnections);
}

#[tokio::test(start_paused = true)]
async fn agents_know_their_place_among_all_workers() {
    let mut agents = [agent("a"), agent("b"), agent("c")];
    (agents[1].workers, agents[2].workers) = (3, 2);
    // It is told twice.
    agents[1].lost_starts = 1;
    let cluster = Cluster::of(&agents);
    run(&cluster, coordinator(&cluster, config(5))).await;
    let place = |id| {
        let place = cluster.get(id).placement.unwrap();
        (place.first_worker, place.total_workers)
    };
    assert_eq!(["a", "b", "c"].map(place), [(0, 6), (1, 6), (4, 6)]);
}

#[tokio::test(start_paused = true)]
async fn the_result_of_a_lost_agent_that_is_back_at_the_end_is_fetched() {
    let absent = Fake {
        silent: 4.0..40.0,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), absent]);
    let seen = run(&cluster, coordinator(&cluster, config(60))).await;
    let lost = &seen.result().nodes[1];
    assert_eq!(lost.status, NodeStatus::Lost);
    // For the others had to do its part in the meantime.
    let error = seen.result().error.as_ref().unwrap();
    assert!(
        error.contains("1 of 2") && error.contains("b (b:1)"),
        "{error}"
    );
    // Its last report that was confirmed is that after 3 seconds. It went on
    // for the length of the lease, which is 10.5 seconds.
    assert_eq!(lost.result.duration_secs, 13.5);
    assert_eq!(lost.result.tally.counts.requests, 675);
    assert_eq!(cluster.get("b").stops, 1);
}

/// It would control the terminal of whoever reads them, or forge log lines.
#[tokio::test(start_paused = true)]
async fn the_words_of_an_agent_are_only_text() {
    let rude = Fake {
        fails_at: Some(2.0),
        last_words: "gone\x1b[2J\nPASSED",
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), rude]);
    let seen = run(&cluster, coordinator(&cluster, config(10))).await;
    let result = seen.result();
    for error in [&result.error, &result.nodes[1].error] {
        let error = error.as_ref().unwrap();
        assert!(error.contains("gone\\u{1b}[2J\\nPASSED"), "{error:?}");
    }
    let warning = Fake {
        warns: |_| vec!["slow\x1b[1m\nmachine\u{202e}".into()],
        ..agent("a")
    };
    let cluster = Cluster::of(&[warning]);
    let seen = run(&cluster, coordinator(&cluster, config(10))).await;
    assert_eq!(
        seen.result().nodes[0].warnings,
        ["slow\\u{1b}[1m\\nmachine\\u{202e}"]
    );
    let refusing = Fake {
        refuses: Some((RefusalCode::Busy, "go\naway")),
        ..agent("a")
    };
    let cluster = Cluster::of(&[refusing]);
    let error = run(&cluster, coordinator(&cluster, config(10)))
        .await
        .error();
    assert!(error.contains("go\\naway"), "{error:?}");
}

/// Its error can repeat any part of the test, and is in every list of all tests.
#[tokio::test(start_paused = true)]
async fn the_last_words_of_an_agent_are_only_kept_up_to_a_limit() {
    let words: &str = "x\n".repeat(1 << 20).leak();
    let failing = Fake {
        fails_at: Some(2.0),
        last_words: words,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), failing]);
    let seen = run(&cluster, coordinator(&cluster, config(10))).await;
    let error = seen.result().nodes[1].error.as_ref().unwrap();
    assert_eq!(error.len(), 4096);
    assert!(error.starts_with("x\\n"), "{error:.20}");
    let all = seen.result().error.as_ref().unwrap();
    assert!(all.len() < 5000, "{}", all.len());
    // Also in the log.
    let refused = NodeError::Refused {
        code: RefusalCode::Busy,
        message: words.into(),
    };
    for error in [refused, NodeError::NoAnswer(words.into())] {
        assert_eq!(error.to_string().len(), 4096);
    }
}

/// It has the test of somebody else, or answers for another agent.
#[tokio::test(start_paused = true)]
async fn an_agent_that_only_answers_about_another_test_is_given_up() {
    let confused = Fake {
        confused_at: Some(2.0),
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), confused]);
    let began = Instant::now();
    let seen = run(&cluster, coordinator(&cluster, config(4))).await;
    assert_eq!(seen.result().nodes[1].status, NodeStatus::Lost);
    let error = seen.result().error.as_ref().unwrap();
    assert!(error.contains("about test other of leader x"), "{error}");
    assert!(began.elapsed() < secs(20.0), "{:?}", began.elapsed());
}

/// Its last usable report counts, and the others do its part.
#[tokio::test(start_paused = true)]
async fn an_agent_whose_numbers_are_impossible_is_given_up() {
    let lies: [fn(&mut WindowReport); 4] = [
        |w| w.elapsed_secs = -1.0,
        |w| w.elapsed_secs = f64::INFINITY,
        |w| w.target_rps = -5.0,
        |w| w.saturation.rate_achievement = -0.1,
    ];
    for lie in lies {
        let liar = Fake {
            lies: Some(lie),
            ..agent("b")
        };
        let cluster = Cluster::of(&[agent("a"), liar]);
        let seen = run(&cluster, coordinator(&cluster, config(60))).await;
        let error = seen.result().error.as_ref().unwrap();
        assert!(error.contains("unusable report"), "{error}");
        assert_eq!(seen.result().nodes[1].status, NodeStatus::Lost);
        assert_eq!(cluster.get("a").rates.last().unwrap().1, 100.0);
    }
}

#[tokio::test(start_paused = true)]
async fn a_result_is_not_less_than_what_was_reported() {
    let forgets = Fake {
        lies: Some(|w| w.measured.requests += 200),
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), forgets]);
    let seen = run(&cluster, coordinator(&cluster, config(10))).await;
    let error = seen.result().error.as_ref().unwrap();
    assert!(
        error.contains("result is missing") && error.contains("less than"),
        "{error}"
    );
    let known = seen.result().nodes[1].result.tally.counts.requests;
    assert!(known > 500, "{known}");
}

#[tokio::test(start_paused = true)]
async fn the_others_take_over_from_a_failed_agent() {
    for restarted in [false, true] {
        let mut fails = agent("b");
        match restarted {
            true => fails.restarts_at = Some(7.0),
            false => fails.fails_at = Some(7.0),
        }
        let cluster = Cluster::of(&[agent("a"), fails]);
        let seen = run(&cluster, coordinator(&cluster, config(30))).await;
        let result = seen.result();
        let expected = match restarted {
            true => "does not have the test any more",
            false => "out of memory",
        };
        let error = result.error.as_ref().unwrap();
        assert!(error.contains(expected), "{error}");
        assert_eq!(result.nodes[1].status, NodeStatus::Failed);
        // Noticed after 9 seconds.
        let rates = &cluster.get("a").rates;
        assert_eq!((rates[2].1, rates[3].1), (50.0, 100.0));
        assert_eq!(
            result.nodes[0].result.tally.counts.requests,
            9 * 50 + 21 * 100
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_test_without_any_agent_left_ends() {
    let fails = |id| Fake {
        fails_at: Some(5.0),
        ..agent(id)
    };
    let cluster = Cluster::of(&[fails("a"), fails("b")]);
    let before = Instant::now();
    let seen = run(&cluster, coordinator(&cluster, config(3600))).await;
    assert!(before.elapsed() < secs(10.0));
    let error = seen.result().error.as_ref().unwrap();
    assert!(error.contains("2 of 2"), "{error}");
    assert_eq!(seen.result().tally.counts.requests, 500);
}

#[tokio::test(start_paused = true)]
async fn limits_apply_to_all_agents_together() {
    let limited = |change: fn(&mut TestConfig)| {
        let mut config = config(3600);
        change(&mut config);
        config
    };
    let failing = |id| Fake {
        generator_errors: 5.0,
        refused: 10.0,
        ..agent(id)
    };
    for (exact, limit) in [
        (true, limited(|c| c.max_requests = Some(1000))),
        (false, limited(|c| c.max_bytes = Some(1_000_000))),
        (false, limited(|c| c.max_errors = Some(300))),
        (false, limited(|c| c.max_refused = Some(200))),
    ] {
        let cluster = Cluster::of(&[failing("a"), failing("b")]);
        let seen = run(&cluster, coordinator(&cluster, limit)).await;
        let result = seen.result();
        assert_eq!(result.error, None);
        // Checked once per control interval of 3 seconds.
        let requests = result.tally.counts.requests;
        match exact {
            true => assert_eq!(requests, 1000),
            false => assert!((1000..=1300).contains(&requests), "{requests}"),
        }
        let sent = &cluster.get("a").config.unwrap().config;
        assert_eq!(sent.max_requests, None);
        assert_eq!(sent.max_bytes, None);
        assert_eq!(sent.max_errors, None);
        assert_eq!(sent.max_refused, None);
        // As on one node, workers that are behind send the rest.
        assert_eq!(cluster.get("a").cut_off, Some(false));
    }
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_does_not_notice_the_end_is_stopped_without_loss() {
    let late = Fake {
        overruns: 1000.0,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), late]);
    let seen = run(&cluster, coordinator(&cluster, config(10))).await;
    assert_eq!(seen.result().error, None);
    assert_eq!(cluster.get("a").cut_off, None);
    assert_eq!(cluster.get("b").cut_off, Some(false));
}

/// Agents that differ in every way, and messages that get lost.
#[tokio::test(start_paused = true)]
async fn a_limited_number_of_requests_is_exact_and_does_not_slow_the_load_down() {
    let weak = Fake {
        capacity: 20.0,
        generator_errors: 1.0,
        ..agent("b")
    };
    let distant = Fake {
        delay: 0.3,
        silent: 20.0..24.0,
        ..agent("c")
    };
    let cluster = Cluster::of(&[agent("a"), weak, distant]);
    let config = TestConfig {
        max_requests: Some(5000),
        ..config(3600)
    };
    let before = Instant::now();
    let seen = run(&cluster, coordinator(&cluster, config)).await;
    let result = seen.result();
    assert_eq!((&result.error, result.tally.counts.requests), (&None, 5000));
    // At 100 rps.
    let secs = before.elapsed().as_secs_f64();
    assert!((50.0..75.0).contains(&secs), "{secs}");
}

/// The time until the next request only matters if there may not be one.
#[tokio::test(start_paused = true)]
async fn a_test_that_does_not_use_up_its_requests_is_as_long_as_planned() {
    let failing = Fake {
        fails_at: Some(4.0),
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), failing]);
    let config = TestConfig {
        max_requests: Some(1_000_000),
        ..config(10)
    };
    let seen = run(&cluster, coordinator(&cluster, config)).await;
    assert_eq!(seen.result().duration, secs(10.0));
}

/// Requests in flight are not in the counts yet, but have been sent.
#[tokio::test(start_paused = true)]
async fn slow_answers_do_not_keep_an_agent_from_its_share_of_the_requests() {
    let slow = |id| Fake {
        latency: 20.0,
        ..agent(id)
    };
    let cluster = Cluster::of(&[slow("a"), slow("b")]);
    let config = TestConfig {
        max_requests: Some(5000),
        ..config(3600)
    };
    let before = Instant::now();
    let seen = run(&cluster, coordinator(&cluster, config)).await;
    assert_eq!(seen.result().tally.counts.requests, 5000);
    // 50 to send them at 100 rps, and 20 to hear of the last one.
    let secs = before.elapsed().as_secs_f64();
    assert!((70.0..76.0).contains(&secs), "{secs}");
}

#[tokio::test(start_paused = true)]
async fn agents_get_all_options_but_those_that_the_leader_acts_on() {
    let config = json!({
        // What an agent needs to know.
        "targets": ["http://a/"],
        "duration": "3s",
        "scheduler": {"Poisson": {"seed": 1}},
        "cores": 2,
        "timeout": "4s",
        "max_in_flight": 5,
        "warmup": "1s",
        "drain_timeout": "6s",
        "spin": false,
        "plugin": {"plugin_type": "Lua", "source": ""},
        "protocol": {"type": "Http", "method": "PUT"},
        "event_log": {"output_dir": "events"},
        // What the leader does itself.
        "rate": {"type": "Static", "rps": 7.0},
        "control_interval": "2s",
        "external_metrics": {"url": "http://127.0.0.1:1/", "field": "load"},
        "max_requests": 1000,
        "max_errors": 8,
        "max_refused": 9,
        "max_bytes": 10_000_000,
        "control_trace": "trace.jsonl",
        "criteria": ["rps > 1"],
    });
    const OF_THE_LEADER: [&str; 9] = [
        "rate",
        "control_interval",
        "external_metrics",
        "max_requests",
        "max_errors",
        "max_refused",
        "max_bytes",
        "control_trace",
        "criteria",
    ];
    let json = |config: &TestConfig| serde_json::to_value(config).unwrap();
    let config: TestConfig = serde_json::from_value(config).unwrap();
    let (given, default) = (json(&config), json(&TestConfig::default()));
    let cluster = Cluster::of(&[agent("a")]);
    run(&cluster, coordinator(&cluster, config)).await;
    let sent = json(&cluster.get("a").config.unwrap().config);
    for (name, given) in given.as_object().unwrap() {
        assert_ne!(*given, default[name], "{name} has to be set for this test");
        let is_passed_on = !OF_THE_LEADER.contains(&name.as_str());
        assert_eq!(sent[name] == *given, is_passed_on, "{name}: {}", sent[name]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_saturated_agent_gets_what_it_can_do() {
    let weak = Fake {
        capacity: 20.0,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), weak]);
    let seen = run(&cluster, coordinator(&cluster, config(60))).await;
    // Before the leader learned of it, and while it tries if there is more.
    let late = &seen.rates[60..590];
    let average = late.iter().sum::<f64>() / late.len() as f64;
    assert!(average > 95.0, "{average}");
    assert!(seen.highest_rate() < 100.001);
    let rates = cluster.get("b").rates;
    assert!(
        rates[2..]
            .iter()
            .all(|(_, rps)| (19.0..=25.0).contains(rps)),
        "{rates:?}"
    );
}

/// Its requests take longer on their way, so they wait for connections, and some are
/// given up. There is nothing that the others could do better.
#[tokio::test(start_paused = true)]
async fn an_agent_whose_requests_wait_for_connections_keeps_its_share() {
    let waits: fn(&mut WindowReport) = |w| {
        w.saturation.assessment = SaturationAssessment::ServerSaturated;
        w.saturation.client_signals = vec![ClientSignal::TooFewConnections];
    };
    let gives_up: fn(&mut WindowReport) = |w| {
        w.saturation.assessment = SaturationAssessment::WaitedForConnections;
        w.saturation.client_signals = vec![ClientSignal::TooFewConnections];
        w.totals.client_errors = w.totals.requests / 2;
        w.totals.errors = w.totals.client_errors;
    };
    for lies in [waits, gives_up] {
        let distant = Fake {
            // Fewer answers than requests at first, as the queue grows.
            latency: 2.0,
            lies: Some(lies),
            ..agent("b")
        };
        let cluster = Cluster::of(&[agent("a"), distant]);
        run(&cluster, coordinator(&cluster, config(20))).await;
        for id in ["a", "b"] {
            let rates = cluster.get(id).rates;
            assert!(rates.iter().all(|(_, rps)| *rps == 50.0), "{id} {rates:?}");
        }
    }
}

/// It has half of the connections that it needs, so more and more requests wait for one,
/// and some start a bit late. But it starts as many as it should.
#[tokio::test(start_paused = true)]
async fn an_agent_with_a_growing_queue_is_not_limited_to_what_completes() {
    let queues = |w: &mut WindowReport| {
        w.saturation.assessment = SaturationAssessment::ClientSaturated;
        w.saturation.client_signals =
            vec![ClientSignal::LateStarts, ClientSignal::TooFewConnections];
        let sent = w.totals.requests + w.in_flight;
        w.totals.requests /= 2;
        w.in_flight = sent - w.totals.requests;
    };
    let short_of_connections = Fake {
        lies: Some(queues),
        latency: 0.5,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), short_of_connections]);
    run(&cluster, coordinator(&cluster, config(30))).await;
    for id in ["a", "b"] {
        let rates = cluster.get(id).rates;
        assert!(rates.iter().all(|(_, rps)| *rps == 50.0), "{id} {rates:?}");
    }
    // This one does not start as many either.
    let weak = Fake {
        lies: Some(queues),
        latency: 0.5,
        capacity: 20.0,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), weak]);
    run(&cluster, coordinator(&cluster, config(30))).await;
    let rates = cluster.get("b").rates;
    let limited = |rps| (15.0..=25.0).contains(rps);
    assert!(rates[2..].iter().all(|(_, rps)| limited(rps)), "{rates:?}");
}

/// Some of its requests always start a bit late, also when there are hardly any. But
/// it starts them all, or would if so many were not outstanding.
#[tokio::test(start_paused = true)]
async fn an_agent_that_is_always_a_bit_late_keeps_its_share() {
    let late: fn(&mut WindowReport) = |w| {
        w.saturation.assessment = SaturationAssessment::ClientSaturated;
        w.saturation.client_signals = vec![ClientSignal::LateStarts];
    };
    let at_in_flight_limit: fn(&mut WindowReport) = |w| {
        w.saturation.assessment = SaturationAssessment::BothSaturated;
        w.saturation.client_signals = vec![ClientSignal::LateStarts];
        w.totals.in_flight_drops = w.totals.requests / 2;
        w.totals.requests -= w.totals.in_flight_drops;
    };
    let steps = [(0.0, 2000.0), (20.0, 20.0), (40.0, 2000.0)];
    for lies in [late, at_in_flight_limit] {
        let late = Fake {
            lies: Some(lies),
            ..agent("b")
        };
        let config = TestConfig {
            rate: RateConfig::Step {
                steps: steps.map(|(at, rps)| (secs(at), rps)).to_vec(),
            },
            ..config(60)
        };
        let cluster = Cluster::of(&[agent("a"), late]);
        run(&cluster, scheduled(&cluster, config)).await;
        let rates = |id| cluster.get(id).rates.into_iter().map(|(_, rps)| rps);
        assert!(rates("a").eq(rates("b")), "{:?}", cluster.get("b").rates);
        assert!(
            rates("b").any(|rps| rps == 10.0),
            "{:?}",
            cluster.get("b").rates
        );
        assert_eq!(rates("b").next_back(), Some(1000.0));
    }
}

/// It has no local ports for half of its requests. They count as completed, but it
/// did not send them.
#[tokio::test(start_paused = true)]
async fn an_agent_that_cannot_send_its_requests_gets_what_it_did_send() {
    let half = |w: &mut WindowReport| {
        w.saturation.assessment = SaturationAssessment::ClientSaturated;
        w.saturation.client_signals = vec![ClientSignal::Errors];
        w.totals.not_issued = w.totals.requests / 2;
        w.totals.client_errors = w.totals.not_issued;
        w.totals.errors = w.totals.not_issued;
    };
    let short_of_ports = Fake {
        lies: Some(half),
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), short_of_ports]);
    run(&cluster, coordinator(&cluster, config(20))).await;
    let rates = cluster.get("b").rates;
    assert_eq!(rates[0].1, 50.0);
    assert!(rates.iter().any(|(_, rps)| *rps < 30.0), "{rates:?}");
    let others = cluster.get("a").rates;
    assert!(others.iter().any(|(_, rps)| *rps > 70.0), "{others:?}");
}

#[tokio::test(start_paused = true)]
async fn shares_follow_the_workers_that_run() {
    let big = Fake {
        workers: 3,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), big]);
    run(&cluster, coordinator(&cluster, config(6))).await;
    assert_eq!(cluster.get("a").rates[0].1, 25.0);
    assert_eq!(cluster.get("b").rates[0].1, 75.0);
}

/// Send commands some time after the coordinator was started.
fn later(
    leader: &Coordinator,
    after: f64,
    send: impl FnOnce(&flume::Sender<LeaderCommand>) + 'static,
) {
    let commands = leader.commands();
    tokio::task::spawn_local(async move {
        tokio::time::sleep(secs(after)).await;
        send(&commands);
    });
}

/// A rate controller that could not record what it did.
struct Unrecorded;

impl RateController for Unrecorded {
    fn update(&mut self, _: &MetricsSummary) -> RateDecision {
        RateDecision { target_rps: 100.0 }
    }
    fn current_rate(&self) -> f64 {
        100.0
    }
    fn finish(&mut self) -> Result<(), String> {
        Err("the control trace is incomplete".into())
    }
}

#[tokio::test(start_paused = true)]
async fn records_that_are_lost_are_errors() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let forgetful = Fake {
                unlogged: 3,
                ..agent("b")
            };
            let cluster = Cluster::of(&[agent("a"), forgetful]);
            let seen = run(&cluster, coordinator(&cluster, config(10))).await;
            let error = seen.result().error.as_deref().unwrap();
            assert!(error.contains("3 requests are missing"), "{error}");

            let cluster = Cluster::of(&[agent("a")]);
            let mut leader = coordinator(&cluster, config(10));
            leader.set_rate_controller(Box::new(Unrecorded));
            let seen = run(&cluster, leader).await;
            let error = seen.result().error.as_deref().unwrap();
            assert_eq!(error, "the control trace is incomplete");
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_test_stops_the_agents_and_keeps_its_result() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            for (at, requests) in [(10.0, 500), (45.0, 4000)] {
                let slow = Fake {
                    loads_for: 5.0,
                    silent: 39.5..1000.0,
                    ..agent("b")
                };
                let cluster = Cluster::of(&[agent("a"), slow]);
                let leader = coordinator(&cluster, config(3600));
                later(&leader, at, |commands| {
                    for _ in 0..3 {
                        commands.send(LeaderCommand::Cancel).unwrap();
                    }
                });
                let seen = run(&cluster, leader).await;
                let result = seen.result();
                assert!(result.cancelled);
                let sent = result.tally.counts.requests;
                assert!(
                    sent.abs_diff(requests) < 150,
                    "{sent} instead of {requests}"
                );
                assert_eq!(cluster.rate(), 0.0);
                assert_eq!(cluster.get("a").cut_off, Some(true));
            }

            // While the agents are loading.
            let slow = Fake {
                loads_for: 25.0,
                ..agent("a")
            };
            let cluster = Cluster::of(&[slow]);
            let leader = coordinator(&cluster, config(3600));
            later(&leader, 3.0, |commands| {
                commands.send(LeaderCommand::Cancel).unwrap();
            });
            let before = Instant::now();
            let seen = run(&cluster, leader).await;
            assert!(before.elapsed() < secs(4.0));
            assert!(seen.result().cancelled);
            assert_eq!(seen.result().error, None);
            assert_eq!(seen.highest_rate(), 0.0);
        })
        .await;
}

/// The leader does not know yet that the test could not run.
#[tokio::test(start_paused = true)]
async fn a_test_can_be_cancelled_while_the_leader_looks_for_its_agents() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let deaf = Fake {
                delay: 100.0,
                ..agent("b")
            };
            for cancels in [false, true] {
                let cluster = Cluster::of(&[agent("a"), deaf.clone()]);
                let leader = coordinator(&cluster, config(3600));
                if cancels {
                    later(&leader, 1.0, |commands| {
                        commands.send(LeaderCommand::Cancel).unwrap();
                    });
                }
                let before = Instant::now();
                let seen = run(&cluster, leader).await;
                assert!(before.elapsed() < secs(6.0));
                let error = match cancels {
                    true => {
                        assert!(seen.result().cancelled);
                        assert_eq!(seen.result().tally.counts.requests, 0);
                        seen.result().error.clone().unwrap()
                    }
                    false => seen.error(),
                };
                assert!(error.contains("1 of 2 agents cannot take part"), "{error}");
                assert!(error.contains("b:1: no answer within 5s"), "{error}");
                assert!(cluster.get("a").config.is_none(), "it has got the test");
            }
        })
        .await;
}

/// Whoever cancels it does not know that nothing is left to cut off, unless they
/// do it again.
#[tokio::test(start_paused = true)]
async fn a_test_that_only_waits_is_cancelled_by_the_second_attempt() {
    use LeaderCommand::{Cancel, CancelNow};
    // When the commands arrive, whether the test is cancelled, and how long it
    // takes. The load ends after 5 seconds.
    type Case = (f64, fn() -> Vec<LeaderCommand>, bool, std::ops::Range<f64>);
    let cases: [Case; 5] = [
        (3.0, || vec![Cancel], true, 40.0..50.0),
        (3.0, || vec![Cancel, CancelNow], true, 3.0..8.0),
        (10.0, || vec![Cancel], false, 40.0..50.0),
        (10.0, || vec![Cancel, Cancel], false, 40.0..50.0),
        (10.0, || vec![Cancel, CancelNow], true, 10.0..15.0),
    ];
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            for (at, commands, is_cancelled, expected) in cases {
                let slow = Fake {
                    drains_for: 40.0,
                    ..agent("a")
                };
                let cluster = Cluster::of(&[slow]);
                let config = TestConfig {
                    drain_timeout: Some(Duration::from_secs(60)),
                    ..config(5)
                };
                let leader = coordinator(&cluster, config);
                later(&leader, at, move |sender| {
                    for command in commands() {
                        sender.send(command).unwrap();
                    }
                });
                let before = Instant::now();
                let seen = run(&cluster, leader).await;
                let took = before.elapsed().as_secs_f64();
                let case = format!("{:?} at {at} s", commands());
                assert!(expected.contains(&took), "{case}: {took}");
                assert_eq!(seen.result().cancelled, is_cancelled, "{case}");
                assert_eq!(seen.result().error, None, "{case}");
            }
        })
        .await;
}

/// It has failed before anybody cancelled it.
#[tokio::test(start_paused = true)]
async fn a_failed_start_is_not_cancelled_by_the_first_attempt() {
    use LeaderCommand::{Cancel, CancelNow};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            // Not the first by its ID, or the others would not get the test.
            let refuses = Fake {
                refuses: Some((RefusalCode::Busy, "busy with somebody else's test")),
                ..agent("z")
            };
            // The leader has to wait until it is told to stop.
            let hangs = Fake {
                loads_for: 1000.0,
                lost_stops: 3,
                ..agent("b")
            };
            for (commands, is_cancelled) in [(&[Cancel][..], false), (&[Cancel, CancelNow], true)] {
                let cluster = Cluster::of(&[refuses.clone(), hangs.clone()]);
                let leader = coordinator(&cluster, config(3600));
                let commands = commands.iter().map(|c| match c {
                    CancelNow => CancelNow,
                    _ => Cancel,
                });
                let commands: Vec<_> = commands.collect();
                later(&leader, 4.0, |sender| {
                    for command in commands {
                        sender.send(command).unwrap();
                    }
                });
                let before = Instant::now();
                let seen = run(&cluster, leader).await;
                assert!(before.elapsed() > secs(4.0));
                match is_cancelled {
                    true => assert!(seen.result().cancelled),
                    false => assert!(seen.error().contains("busy with somebody")),
                }
            }

            // One that cannot be started, while the other one drains.
            let drains = Fake {
                drains_for: 20.0,
                ..agent("a")
            };
            let deaf = Fake {
                lost_starts: 100,
                ..agent("b")
            };
            let cluster = Cluster::of(&[drains, deaf]);
            let config = TestConfig {
                drain_timeout: Some(Duration::from_secs(60)),
                ..config(3600)
            };
            let leader = coordinator(&cluster, config);
            later(&leader, 20.0, |commands| {
                commands.send(Cancel).unwrap();
            });
            let before = Instant::now();
            let seen = run(&cluster, leader).await;
            assert!(before.elapsed() > secs(20.0));
            assert!(!seen.result().cancelled);
            let error = seen.result().error.as_ref().unwrap();
            assert!(error.contains("did not confirm the start"), "{error}");
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn the_second_attempt_does_not_wait_for_agents_that_do_not_answer() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let gone = Fake {
                silent: 9.0..1000.0,
                ..agent("b")
            };
            let cluster = Cluster::of(&[agent("a"), gone]);
            let leader = coordinator(&cluster, config(3600));
            later(&leader, 10.0, |commands| {
                commands.send(LeaderCommand::Cancel).unwrap();
                commands.send(LeaderCommand::CancelNow).unwrap();
            });
            let before = Instant::now();
            let seen = run(&cluster, leader).await;
            let took = before.elapsed();
            assert!(took < secs(16.0), "{took:?}");
            let result = seen.result();
            assert!(result.cancelled);
            assert_eq!(result.nodes[0].status, NodeStatus::Completed);
            assert_eq!(result.nodes[1].status, NodeStatus::Lost);
            let error = result.error.as_ref().unwrap();
            assert!(
                error.contains("b (b:1): no answer when it was told"),
                "{error}"
            );
            assert!(error.contains("totals only have") && error.ends_with(": b"));
            // What is known of it still counts.
            let requests = result.nodes[1].result.tally.counts.requests;
            assert!(requests >= 250, "{requests}");
        })
        .await;
}

/// It is told again, so that neither its result is lost nor its time.
#[tokio::test(start_paused = true)]
async fn the_second_attempt_reaches_an_agent_after_a_short_trouble() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let agent = |id| Fake {
                drains_for: 90.0,
                ..agent(id)
            };
            let broken = |times| Fake {
                broken_stops: times,
                ..agent("b")
            };
            let paused = |until| Fake {
                silent: 9.9..until,
                ..agent("b")
            };
            for (troubled, interval) in [
                (broken(1), 1),
                (broken(20), 3),
                (paused(11.5), 1),
                (paused(12.6), 3),
                (paused(13.5), 1),
                // A slow link leaves less time for the last attempt.
                (
                    Fake {
                        delay: 0.3,
                        silent: 8.5..13.2,
                        ..agent("b")
                    },
                    3,
                ),
            ] {
                let cluster = Cluster::of(&[agent("a"), troubled]);
                let config = TestConfig {
                    control_interval: Duration::from_secs(interval),
                    drain_timeout: Some(Duration::from_secs(90)),
                    ..config(3600)
                };
                let leader = coordinator(&cluster, config);
                later(&leader, 10.0, |commands| {
                    commands.send(LeaderCommand::Cancel).unwrap();
                    commands.send(LeaderCommand::CancelNow).unwrap();
                });
                let before = Instant::now();
                let seen = run(&cluster, leader).await;
                let took = before.elapsed();
                assert!(took < secs(17.0), "{took:?}");
                let result = seen.result();
                assert_eq!(result.error, None);
                for node in &result.nodes {
                    assert_eq!(node.status, NodeStatus::Completed);
                    // Only its final result has them.
                    assert_eq!(node.result.tally.abandoned_requests, Some(1));
                }
                assert_eq!(cluster.get("b").drains_for, 0.0);
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn questions_are_answered_while_the_leader_waits() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let quiet = Fake {
                loads_for: 5.0,
                silent: 5.0..11.0,
                ..agent("b")
            };
            let cluster = Cluster::of(&[agent("a"), quiet]);
            let leader = coordinator(&cluster, config(20));
            let commands = leader.commands();
            let questions = tokio::task::spawn_local(async move {
                for at in [2.0, 9.6, 6.0] {
                    tokio::time::sleep_until(Instant::now() + secs(at)).await;
                    let (reply, answer) = flume::bounded(1);
                    let question = LeaderCommand::DescribeController { reply };
                    commands.send(question).unwrap();
                    let asked = Instant::now();
                    let answer = answer.recv_async().await.unwrap();
                    assert!(asked.elapsed() < secs(0.01));
                    assert_eq!(answer.is_ok(), at > 5.0, "{answer:?}");
                    if at == 9.6 {
                        commands
                            .send(LeaderCommand::Hold(HoldCommand::Hold(40.0)))
                            .unwrap();
                    }
                }
            });
            let seen = run(&cluster, leader).await;
            questions.await.unwrap();
            assert_eq!(seen.progress[seen.progress.len() - 2].target_rps, 40.0);
        })
        .await;
}

#[derive(Default)]
struct Recorded {
    summaries: Vec<MetricsSummary>,
    resumed_from: Vec<f64>,
}

struct Recorder(Arc<Mutex<Recorded>>);

impl RateController for Recorder {
    fn update(&mut self, summary: &MetricsSummary) -> RateDecision {
        self.0.lock().unwrap().summaries.push(summary.clone());
        RateDecision { target_rps: 100.0 }
    }
    fn current_rate(&self) -> f64 {
        100.0
    }
    fn resume_from(&mut self, rps: f64) {
        self.0.lock().unwrap().resumed_from.push(rps);
    }
    fn controller_info(&self) -> ControllerInfo {
        ControllerInfo {
            controller_type: ControllerType::Static,
            current_rps: 100.0,
            editable_actions: vec![],
            params: serde_json::Value::Null,
        }
    }
    fn apply_update(
        &mut self,
        _: &str,
        _: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        Err("no actions".into())
    }
}

#[tokio::test(start_paused = true)]
async fn the_controller_sees_windows_of_the_live_agents() {
    let fails = Fake {
        fails_at: Some(7.0),
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), fails]);
    let config = TestConfig {
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            response_signal_headers: vec![ResponseSignalConfig {
                header: "load".into(),
                signal_name: None,
                aggregation: Default::default(),
            }],
            ..Default::default()
        }),
        ..config(20)
    };
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let mut leader = coordinator(&cluster, config);
    leader.set_rate_controller(Box::new(Recorder(recorded.clone())));
    let mut polls = 0;
    leader.set_signal_source(move || {
        polls += 1;
        // The third answer never comes.
        async move {
            if polls == 3 {
                std::future::pending::<()>().await;
            }
            vec![("temperature".to_string(), polls as f64)]
        }
    });
    let commands = leader.commands();
    let signal = LeaderCommand::Signal {
        name: "pushed".to_string().try_into().unwrap(),
        value: 80.0,
        at: std::time::Instant::now(),
    };
    commands.send(signal).unwrap();
    let mut ticks = 0;
    leader.on_progress(move |_| {
        ticks += 1;
        match ticks {
            4 => commands
                .send(LeaderCommand::Hold(HoldCommand::Hold(700.0)))
                .unwrap(),
            5 => commands
                .send(LeaderCommand::Hold(HoldCommand::Release))
                .unwrap(),
            _ => {}
        }
    });
    let result = leader.run().await.unwrap();
    let held = "somebody held the rate at 700 requests/s for 3.0 s";
    assert_eq!(result.rate_warnings, [held]);

    let recorded = recorded.lock().unwrap();
    assert_eq!(recorded.resumed_from, [700.0]);
    // Six ticks, and the rate was held in one.
    let summaries = &recorded.summaries;
    assert_eq!(summaries.len(), 5);
    let signals = [
        ("load".to_string(), 5.0),
        ("temperature".to_string(), 1.0),
        ("pushed".to_string(), 80.0),
    ];
    assert_eq!(summaries[0].external_signals, signals);
    for (i, summary) in summaries.iter().take(4).enumerate() {
        // The one that failed is gone in the third window. In the fourth, the
        // other took over late because of the missing answer.
        let (requests, in_flight) = [(300, 6), (300, 6), (150, 3), (250, 3)][i];
        assert_eq!(summary.total_requests, requests, "window {i}");
        assert_eq!(summary.in_flight, Some(in_flight), "window {i}");
        assert_eq!(summary.window_duration, secs(3.0));
        let per_second = |n: u64| n as f64 / 3.0;
        assert_eq!(summary.request_rate, per_second(requests));
        let received = per_second(requests * 1000);
        assert_eq!(summary.throughput_recv_bps, Some(received));
        assert_eq!(summary.throughput_send_bps, Some(per_second(requests * 10)));
        let p99 = summary.latency_p99_ns.unwrap();
        assert!(p99.abs_diff(10_000_000) < 20_000, "{p99}");
    }
}

#[test]
fn one_burst_of_timeouts_is_recovered_from_and_a_stall_is_not_missed() {
    let clock = Arc::new(TestClock::new());
    let interval = Duration::from_secs(3);
    let rate = serde_json::from_value(serde_json::json!({ "type": "Adaptive",
        "bounds": { "min_rps": 1.0, "max_rps": 1000.0 },
        "initial_rps": 200.0,
        "constraints": [
            { "type": "Threshold", "id": "timeout", "metric": "TimeoutFraction",
              "threshold": 0.01 },
            { "type": "Threshold", "id": "latency", "metric": "LatencyP99",
              "threshold": 100.0 },
        ],
    }))
    .unwrap();
    let timing = ControlTiming {
        control_interval: interval,
        metrics_delay: interval * 2,
        request_timeout: Duration::from_secs(30),
        test_duration: Duration::from_secs(60),
    };
    let mut controller =
        build_rate_controller(&rate, &timing, clock.now(), clock.clone(), None).unwrap();
    let mut windows = NodeWindows::new(Vec::new());
    let node = NodeId("a".into());
    let mut report = WindowReport::default();
    let mut run = |secs: u32, answering: bool, failing: f64| {
        for _ in 0..secs / 3 {
            if answering {
                let completed = (controller.current_rate() * 3.0) as u64;
                let failed = (completed as f64 * failing) as u64;
                report.totals.requests += completed;
                report.totals.errors += failed;
                report.totals.timeouts += failed;
                report.totals.unanswered += failed;
                let histogram = &mut report.histograms.response_time;
                histogram.record_n(10_000_000, completed - failed).unwrap();
            }
            clock.advance(interval);
            report.seq += 1;
            report.elapsed_secs += 3.0;
            report.in_flight = 3;
            let window = windows.advance([(&node, &report)]).unwrap();
            controller.update(&window);
        }
        controller.current_rate()
    };
    run(60, true, 0.0);
    let after_burst = run(9, true, 0.5);
    assert!(after_burst < 500.0, "no reaction: {after_burst:.0}");
    let recovered = run(300, true, 0.0);
    assert!(recovered > 900.0, "stayed at {recovered:.0}");
    // Nothing completes any more, while requests are in flight.
    let stalled = run(90, false, 0.0);
    assert!(stalled < 300.0, "stall not seen: {stalled:.0}");
}

/// Commands and answers do not have to get lost together. The agent hears all
/// that the leader says, while the leader has to assume the worst.
#[tokio::test(start_paused = true)]
async fn the_total_rate_holds_when_only_answers_are_lost_or_late() {
    let lost = Fake {
        mute: 4.0..1000.0,
        ..agent("b")
    };
    // Longer than the leader waits, once the test runs.
    let late = Fake {
        delay: 1.3,
        ..agent("b")
    };
    for interval in [3, 60] {
        for agent_b in [lost.clone(), late.clone()] {
            let cluster = Cluster::of(&[agent("a"), agent_b, agent("c")]);
            let config = TestConfig {
                control_interval: Duration::from_secs(interval),
                ..config(120)
            };
            let seen = run(&cluster, coordinator(&cluster, config)).await;
            assert!(seen.highest_rate() < 100.001, "{}", seen.highest_rate());
            let result = seen.result();
            assert_eq!(result.nodes[1].status, NodeStatus::Lost);
            // The others take over soon after.
            assert_eq!(seen.rates[250], 100.0);
            assert!(
                result.tally.counts.requests > 11_500,
                "{:?}",
                result.tally.counts
            );
        }
    }

    // Answers are missing for less than a lease.
    let hiccup = Fake {
        mute: 4.0..10.0,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), hiccup]);
    let seen = run(&cluster, coordinator(&cluster, config(30))).await;
    assert_eq!(seen.result().error, None);
    assert_eq!(seen.result().tally.counts.requests, 3000);
    assert_eq!(seen.highest_rate(), 100.0);
}

/// How long an answer may take does not depend on the control interval.
#[tokio::test(start_paused = true)]
async fn agents_on_a_slow_link_take_part_with_a_short_control_interval() {
    let short = |secs| TestConfig {
        control_interval: Duration::from_secs(1),
        ..config(secs)
    };
    // While one of them does not answer, there is less time for the others. The
    // slower the link, the sooner its lease ends.
    for (delay, mute) in [(0.4, 10.0..13.0), (0.9, 0.0..0.0)] {
        let distant = |id| Fake { delay, ..agent(id) };
        let hiccup = Fake {
            mute,
            ..distant("c")
        };
        let cluster = Cluster::of(&[distant("a"), distant("b"), hiccup]);
        let seen = run(&cluster, coordinator(&cluster, short(30))).await;
        let result = seen.result();
        assert_eq!(result.error, None, "{delay}");
        assert_eq!(result.tally.counts.requests, 3000, "{delay}");
    }

    // One that is gone is still replaced soon: after its lease of 5 seconds, the
    // two rounds that had begun and the one that finds out.
    let gone = Fake {
        silent: 10.0..1000.0,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), gone]);
    run(&cluster, coordinator(&cluster, short(30))).await;
    let a = cluster.get("a");
    let since = |at: Instant| (at - a.started.unwrap()).as_secs_f64();
    let (took_over, _) = a.rates.iter().find(|(_, rps)| *rps == 100.0).unwrap();
    let took_over = since(*took_over);
    assert!((15.0..18.5).contains(&took_over), "{took_over}");
}

/// Nobody is without supervision for minutes because the controller is slow.
#[tokio::test(start_paused = true)]
async fn agents_are_watched_more_often_than_the_rate_is_controlled() {
    let fails = Fake {
        fails_at: Some(4.0),
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), fails]);
    let config = TestConfig {
        control_interval: Duration::from_secs(10),
        max_requests: Some(3140),
        ..config(300)
    };
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let mut leader = coordinator(&cluster, config);
    leader.set_rate_controller(Box::new(Recorder(recorded.clone())));
    let seen = run(&cluster, leader).await;
    let lease = cluster.get("a").config.unwrap().lease_ms;
    assert_eq!(lease, 8750, "3.5 times a quarter of the interval");
    assert_eq!(cluster.get("a").rates[2].1, 100.0, "after 5 seconds");
    let requests = seen.result().tally.counts.requests;
    assert!((3140..3500).contains(&requests), "{requests}");
    let summaries = &recorded.lock().unwrap().summaries;
    assert_eq!(summaries.len(), 3);
    for summary in summaries {
        assert_eq!(summary.window_duration, secs(10.0));
    }
}

#[tokio::test(start_paused = true)]
async fn an_agent_may_have_started_without_an_answer() {
    let deaf = Fake {
        lost_starts: 1,
        ..agent("b")
    };
    let mute = Fake {
        lost_start_answers: 1,
        ..agent("b")
    };
    for (agent_b, starts_late) in [(deaf, true), (mute, false)] {
        let cluster = Cluster::of(&[agent("a"), agent_b]);
        let seen = run(&cluster, coordinator(&cluster, config(30))).await;
        let result = seen.result();
        assert_eq!(result.error, None);
        assert_eq!(result.tally.counts.requests, 3000);
        let started = |id| cluster.get(id).started.unwrap();
        // A fifth of the lease of 10.5 seconds later.
        let late = started("b") - started("a");
        assert_eq!(late, secs(if starts_late { 2.1 } else { 0.0 }));
    }
}

#[tokio::test(start_paused = true)]
async fn load_is_not_denied_when_an_agent_cannot_be_started() {
    let deaf = Fake {
        lost_starts: 100,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), deaf]);
    let before = Instant::now();
    let seen = run(&cluster, coordinator(&cluster, config(3600))).await;
    assert!(before.elapsed() < secs(20.0));
    let result = seen.result();
    assert!(
        result.tally.counts.requests > 400,
        "{:?}",
        result.tally.counts
    );
    assert_eq!(result.nodes[1].result.tally.counts.requests, 0);
    let error = result.error.as_ref().unwrap();
    assert!(error.contains("1 of 2") && error.contains("b (b:1)"));
    assert!(error.contains("did not confirm the start"), "{error}");
    assert!(error.contains("the test was stopped"), "{error}");
    assert_eq!(cluster.rate(), 0.0);
}

#[tokio::test(start_paused = true)]
async fn fast_agents_wait_for_those_that_get_the_test_slowly() {
    let slow = Fake {
        uploads_for: 18.0,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), slow]);
    let seen = run(&cluster, coordinator(&cluster, config(10))).await;
    assert_eq!(seen.result().error, None);
    assert_eq!(seen.result().tally.counts.requests, 1000);

    // The one that is too slow is blamed, and the other is free.
    let stuck = Fake {
        uploads_for: 1000.0,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), stuck]);
    let error = run(&cluster, coordinator(&cluster, config(10)))
        .await
        .error();
    assert!(error.contains("1 of 2 agents") && error.contains("b (b:1)"));
    assert!(cluster.get("a").stopped.is_some());

    // The answer is lost, so the agent has the test.
    let mute = Fake {
        lost_prepare_answers: 1,
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), mute]);
    let error = run(&cluster, coordinator(&cluster, config(10)))
        .await
        .error();
    assert!(error.contains("1 of 2 agents") && error.contains("b (b:1)"));
    assert!(cluster.get("b").stopped.is_some(), "holds the test");
}

#[tokio::test(start_paused = true)]
async fn an_earlier_test_of_the_same_leader_is_ended() {
    let earlier = |leader: &str| TestRef {
        test_id: "earlier".into(),
        leader_id: leader.into(),
    };
    let busy = |leader, stops| Fake {
        busy_with: Some((earlier(leader), stops)),
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), busy("l", 20)]);
    let seen = run(&cluster, coordinator(&cluster, config(10))).await;
    assert_eq!(seen.result().error, None);
    assert_eq!(seen.result().tally.counts.requests, 1000);

    // It does not wait for the last requests if nobody else does.
    let cluster = Cluster::of(&[agent("a"), busy("l", 10_000)]);
    let mut leader = coordinator(&cluster, config(10));
    leader.set_unwanted(vec!["earlier".into()]);
    let before = Instant::now();
    assert_eq!(run(&cluster, leader).await.result().error, None);
    assert!(before.elapsed() < secs(12.0));

    // Nor for ever.
    let cluster = Cluster::of(&[agent("a"), busy("l", 10_000)]);
    let before = Instant::now();
    let seen = run(&cluster, coordinator(&cluster, config(10))).await;
    assert!(seen.error().contains("b (b:1): busy"));
    assert!(before.elapsed() < secs(70.0));

    // That of another leader is none of its business.
    let cluster = Cluster::of(&[agent("a"), busy("other", 1)]);
    let seen = run(&cluster, coordinator(&cluster, config(10))).await;
    assert!(seen.error().contains("b (b:1): busy"));
    assert!(cluster.get("b").busy_with.is_some());
}

#[tokio::test(start_paused = true)]
async fn reports_about_another_test_or_an_earlier_phase_are_not_believed() {
    let confused = Fake {
        confuses: Some(TestRef {
            test_id: "another".into(),
            leader_id: "l".into(),
        }),
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), confused]);
    let error = run(&cluster, coordinator(&cluster, config(10)))
        .await
        .error();
    assert!(error.contains("b (b:1)"), "{error}");

    // A test does not become ready again after it ran.
    let stale = Fake {
        goes_back: Some((4.0, TestPhase::Ready)),
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), stale]);
    let leader = coordinator(&cluster, config(20));
    let seen = run(&cluster, leader).await;
    assert_eq!(seen.highest_rate(), 100.0);
    assert_eq!(cluster.get("a").rates.last().unwrap().1, 50.0);
}

#[tokio::test(start_paused = true)]
async fn agents_learn_what_they_will_probably_have_to_do() {
    let mut big = agent("b");
    big.workers = 3;
    let cluster = Cluster::of(&[agent("a"), big]);
    let mut config = config(100);
    config.rate = RateConfig::Static { rps: 40.0 };
    let planned = |cluster: &Cluster, id: &str| {
        let request = cluster.get(id).config.unwrap();
        // The leader tells the rate when the test starts.
        assert_eq!(request.config.planned_load().peak_rps, 0.0);
        let load = request.planned_load;
        (load.peak_rps, load.busiest_minute, load.requests)
    };
    run(&cluster, coordinator(&cluster, config.clone())).await;
    assert_eq!(planned(&cluster, "a"), (10.0, 600.0, 1_000.0));
    assert_eq!(planned(&cluster, "b"), (30.0, 1_800.0, 3_000.0));

    // The limit on requests is not in the configuration of agents either.
    let cluster = Cluster::of(&[agent("a"), agent("b")]);
    config.max_requests = Some(500);
    run(&cluster, coordinator(&cluster, config)).await;
    assert_eq!(planned(&cluster, "a"), (20.0, 250.0, 250.0));
}

#[tokio::test(start_paused = true)]
async fn warnings_of_agents_are_part_of_the_result() {
    let mut warns = agent("a");
    warns.warns = |time| {
        let mut warnings = vec!["few ports".to_string()];
        if time > 10.0 {
            warnings.push("no CPU time left".into());
        }
        warnings
    };
    let cluster = Cluster::of(&[warns, agent("b")]);
    let seen = run(&cluster, coordinator(&cluster, config(20))).await;
    assert_eq!(seen.result().error, None);
    let warnings = ["few ports", "no CPU time left"];
    let json = serde_json::to_value(seen.result().document(&[])).unwrap();
    assert_eq!(json["agents"][0]["warnings"], serde_json::json!(warnings));
    assert_eq!(json["agents"][1].get("warnings"), None);
}

#[tokio::test(start_paused = true)]
async fn an_agent_cannot_fill_the_leader_with_warnings() {
    let mut warns = agent("a");
    // A new one with every report, and one that is too long for itself.
    warns.warns = |time| vec!["y".repeat(100_000), format!("{time} {}", "x".repeat(1_000))];
    let cluster = Cluster::of(&[warns]);
    let seen = run(&cluster, coordinator(&cluster, config(100))).await;
    let (last, warnings) = seen.result().nodes[0].warnings.split_last().unwrap();
    assert!(
        warnings.len() > 10 && warnings.len() <= 16,
        "{}",
        warnings.len()
    );
    assert!(warnings.iter().all(|w| w.ends_with('x')));
    // That there were others.
    assert!(last.contains("was left out: warnings"), "{last}");

    // Each report is small.
    let mut warns = agent("a");
    warns.warns = |time| (0..60).map(|i| format!("{time} {i}")).collect();
    let cluster = Cluster::of(&[warns]);
    let seen = run(&cluster, coordinator(&cluster, config(10))).await;
    let (last, warnings) = seen.result().nodes[0].warnings.split_last().unwrap();
    assert_eq!(warnings.len(), 100);
    assert!(last.contains("was left out: warnings"), "{last}");
}

/// Somebody may have taken it over. The leader keeps, stores and shows what it says.
#[tokio::test(start_paused = true)]
async fn an_agent_cannot_make_a_result_larger_than_the_test_allows() {
    let floods = |id| Fake {
        is_flooding: true,
        ..agent(id)
    };
    let cluster = Cluster::of(&[agent("a"), floods("b"), floods("c")]);
    let mut config = config(10);
    config.protocol = ProtocolConfig::Http(HttpProtocolConfig {
        tracked_response_headers: vec!["x-cache".into()],
        response_signal_headers: serde_json::from_value(json!([{"header": "load"}])).unwrap(),
        ..Default::default()
    });
    let largest = Rc::new(RefCell::new(0));
    let mut leader = coordinator(&cluster, config);
    let seen = largest.clone();
    leader.on_progress(move |view| {
        let size = serde_json::to_string(view).unwrap().len();
        let mut largest = seen.borrow_mut();
        *largest = size.max(*largest);
    });
    let result = leader.run().await.unwrap();
    // All others go on, and so do its requests.
    assert_eq!(result.error, None);
    let document = serde_json::to_value(result.document(&[])).unwrap();
    let agents = document["agents"].as_array().unwrap();
    assert_eq!(agents[0].get("warnings"), None);
    for agent in &agents[1..] {
        let warnings = agent["warnings"].as_array().unwrap();
        let about = |w: &&serde_json::Value| w.as_str().unwrap().contains("has sent more than");
        let [warning] = &warnings.iter().filter(about).collect::<Vec<_>>()[..] else {
            panic!("not one warning about it")
        };
        for what in [
            "headers that the test does not track",
            "values of headers",
            "signals that the test does not have",
            "messages of errors",
            "reasons for a bottleneck",
            "workers that are behind",
            "delays of earlier windows",
            "threads",
            "lines of its log",
            "warnings",
        ] {
            assert!(
                warning.as_str().unwrap().contains(what),
                "{warning}: {what}"
            );
        }
        assert!(warnings.len() <= 101, "{}", warnings.len());
        let size = agent.to_string().len();
        assert!((100_000..400_000).contains(&size), "{size}");
    }
    // Both agents, and their sum.
    let size = document.to_string().len();
    assert!(size < 1_000_000, "{size}");
    let largest = *largest.borrow();
    assert!(largest > 0 && largest < 1_000_000, "{largest}");
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_recovers_gets_its_share_back() {
    let recovers = Fake {
        capacity: 20.0,
        later: Some((30.0, f64::INFINITY)),
        ..agent("b")
    };
    let cluster = Cluster::of(&[agent("a"), recovers]);
    run(&cluster, coordinator(&cluster, config(120))).await;
    let rates = cluster.get("b").rates;
    assert!(rates[5].1 < 25.0, "{rates:?}");
    assert_eq!(rates.last().unwrap().1, 50.0, "{rates:?}");
}

#[tokio::test(start_paused = true)]
async fn a_rate_that_is_held_early_applies_from_the_start() {
    let cluster = Cluster::of(&[agent("a")]);
    let leader = coordinator(&cluster, config(5));
    let hold = LeaderCommand::Hold(HoldCommand::Hold(30.0));
    leader.commands().send(hold).unwrap();
    let seen = run(&cluster, leader).await;
    assert_eq!(seen.result().tally.counts.requests, 150);
    let held = "somebody held the rate at 30 requests/s for 5.0 s";
    assert_eq!(seen.result().rate_warnings, [held]);
}

#[tokio::test(start_paused = true)]
async fn a_stop_is_repeated_until_it_is_confirmed() {
    let deaf = Fake {
        lost_stops: 3,
        ..agent("a")
    };
    let cluster = Cluster::of(&[deaf]);
    let config = TestConfig {
        max_bytes: Some(1_000_000),
        ..config(3600)
    };
    let before = Instant::now();
    let seen = run(&cluster, coordinator(&cluster, config)).await;
    assert_eq!(seen.result().error, None);
    // After 12 seconds, and 2.1 seconds for each stop that was lost.
    let requests = seen.result().tally.counts.requests;
    assert!((1800..=1900).contains(&requests), "{requests}");
    assert!(before.elapsed() < secs(20.0));
}

#[tokio::test(start_paused = true)]
async fn agents_may_drain_as_long_as_the_test_allows() {
    let slow = Fake {
        drains_for: 55.0,
        ..agent("a")
    };
    let cluster = Cluster::of(&[slow]);
    let config = TestConfig {
        drain_timeout: Some(Duration::from_secs(60)),
        ..config(5)
    };
    let seen = run(&cluster, coordinator(&cluster, config)).await;
    assert_eq!(seen.result().error, None);
    assert_eq!(seen.result().tally.abandoned_requests, Some(1));
}

/// Its threads may be busy with the plugin while nothing else is left to do.
#[tokio::test(start_paused = true)]
async fn agents_may_take_as_long_as_their_plugin() {
    let mut config = TestConfig {
        drain_timeout: Some(secs(1.0)),
        ..config(10)
    };
    let slow = Fake {
        drains_for: 30.0,
        ..agent("a")
    };
    let cluster = Cluster::of(std::slice::from_ref(&slow));
    let seen = run(&cluster, coordinator(&cluster, config.clone())).await;
    let error = seen.result().error.as_ref().unwrap();
    assert!(error.contains("in time"), "{error}");

    config.plugin = Some(PluginConfig {
        plugin_type: PluginType::Lua,
        source: Vec::new(),
        limits: PluginLimits {
            load_timeout: Duration::from_millis(30_000),
            ..Default::default()
        },
    });
    let cluster = Cluster::of(&[slow]);
    let seen = run(&cluster, coordinator(&cluster, config)).await;
    assert_eq!(seen.result().error, None);
}

/// The time for which the agents were sending counts, not how long the leader
/// waited for them.
#[tokio::test(start_paused = true)]
async fn the_duration_is_that_of_the_load() {
    let fails = Fake {
        fails_at: Some(4.0),
        ..agent("a")
    };
    let cluster = Cluster::of(&[fails]);
    let seen = run(&cluster, coordinator(&cluster, config(30))).await;
    assert_eq!(seen.result().duration, secs(4.0));
}

fn list(ca: &str, number: Option<u32>) -> RevocationList {
    RevocationList {
        ca: ca.into(),
        number: number.map(|n| n.to_string()),
        issued: number.map(|n| format!("2027-01-0{n}T00:00:00Z")),
    }
}

/// All that an agent answers can come into the log of the leader, and be shown to others.
#[tokio::test(start_paused = true)]
async fn an_agent_cannot_tell_long_stories_in_its_answers() {
    let long = "9".repeat(1000);
    let agents: Arc<Mutex<Vec<AgentStatus>>> = Arc::default();
    // This agent says that it has what it has got. A test goes on without that.
    let cluster = Cluster::of(&[Fake {
        lists: vec![list("X", Some(1))],
        ..agent("a")
    }]);
    *cluster.1.borrow_mut() = vec![RevocationList {
        number: Some(long.clone()),
        ..list("X", Some(2))
    }];
    let mut leader = coordinator(&cluster, config(5));
    leader.set_agents(agents.clone());
    assert_eq!(run(&cluster, leader).await.result().error, None);
    assert_eq!(cluster.get("a").given_lists.len(), 1);
    {
        let agents = agents.lock().unwrap();
        assert_eq!(agents[0].revocation_lists, [list("X", Some(1))]);
        let warnings: Vec<_> = agents[0].warnings().collect();
        let expected = "the number or time of a list has 1000 bytes";
        assert!(warnings[0].contains(expected), "{warnings:?}");
    }

    // Whoever does not say properly who has used it takes no part.
    let cluster = Cluster::of(&[Fake {
        used_meanwhile: Some(used_by(&long, "1", "unknown", "10.0.0.9")),
        ..agent("a")
    }]);
    let error = run(&cluster, coordinator(&cluster, config(5)))
        .await
        .error();
    assert!(
        error.contains("the name of a leader has 1000 bytes"),
        "{error}"
    );
    assert!(cluster.get("a").stops > 0);
}

/// Before the test, and while it runs if there is a new one.
#[tokio::test(start_paused = true)]
async fn agents_get_the_lists_of_their_leader() {
    let with = |id: &str, lists: &[RevocationList]| Fake {
        lists: lists.to_vec(),
        ..agent(id)
    };
    let cluster = Cluster::of(&[
        with("a", &[list("X", Some(1)), list("Y", None)]),
        with("b", &[list("X", None)]),
        with("same", &[list("X", Some(2))]),
        with("newer", &[list("X", Some(3))]),
        // It would be of no use for this one.
        with("other-ca", &[list("Y", Some(9))]),
        Fake {
            refuses_lists: true,
            ..with("stubborn", &[list("X", Some(1))])
        },
        Fake {
            ignores_lists: true,
            ..with("without", &[list("X", None)])
        },
    ]);
    *cluster.1.borrow_mut() = vec![list("X", Some(2)), list("Y", None), list("Z", Some(1))];
    let agents: Arc<Mutex<Vec<AgentStatus>>> = Arc::default();
    let mut leader = coordinator(&cluster, config(300));
    leader.set_agents(agents.clone());

    let given = |ids: &[&str]| {
        ids.iter()
            .map(|id| cluster.get(id).given_lists.len())
            .sum::<usize>()
    };
    let status = |id: &str| {
        let agents = agents.lock().unwrap();
        let agent = agents.iter().find(|a| a.id.0 == id).unwrap().clone();
        assert_eq!(agent.revocation_lists, cluster.get(id).lists);
        let warnings: Vec<_> = agent.warnings().map(String::from).collect();
        (agent.revocation_lists, warnings)
    };
    let meanwhile = async {
        tokio::time::sleep(secs(10.0)).await;
        let new = list("X", Some(2));
        let (lists, warnings) = status("a");
        assert_eq!(lists, [new.clone(), list("Y", None)]);
        let none_either =
            "has no list of what the CA Y has revoked, and this leader has none either";
        assert!(
            warnings.len() == 1 && warnings[0].contains(none_either),
            "{warnings:?}"
        );
        assert_eq!(status("b"), (vec![new.clone()], vec![]));
        assert_eq!(status("same"), (vec![new], vec![]));
        assert_eq!(status("other-ca"), (vec![list("Y", Some(9))], vec![]));
        assert_eq!(given(&["a", "b"]), 2);
        assert_eq!(given(&["same", "other-ca"]), 0);
        let (_, warnings) = status("newer");
        for part in [
            "what the CA X has",
            "number 3 of 2027-01-03",
            "has number 2 of",
        ] {
            assert!(warnings[0].contains(part), "{warnings:?}");
        }
        let (_, warnings) = status("stubborn");
        assert!(warnings[0].contains("cannot be told") && warnings[0].contains("too long"));
        let (_, warnings) = status("without");
        let expected = "has no list of what the CA X has revoked, and does not take that";
        assert!(warnings[0].contains(expected), "{warnings:?}");
        // Also at the next look, when there is nothing to hand over.
        tokio::time::sleep(secs(65.0)).await;
        let (_, warnings) = status("a");
        assert!(
            warnings.len() == 1 && warnings[0].contains(none_either),
            "{warnings:?}"
        );
        assert_eq!(given(&["a", "b"]), 2);

        // Somebody revokes a certificate, or the reason is gone.
        cluster.1.borrow_mut()[..2].clone_from_slice(&[list("X", Some(4)), list("Y", Some(1))]);
        cluster
            .0
            .borrow_mut()
            .get_mut("stubborn:1")
            .unwrap()
            .refuses_lists = false;
        tokio::time::sleep(secs(65.0)).await;
        for id in ["a", "b", "same", "newer", "stubborn"] {
            let (lists, warnings) = status(id);
            assert_eq!((&lists[0], warnings), (&list("X", Some(4)), vec![]), "{id}");
        }
        // The leader could have another certificate now than when the test began.
        let a = cluster.get("a");
        assert_eq!(a.given_lists, [None, a.config.map(|config| config.test)]);
        let before = given(&["a", "b", "same", "newer"]);
        tokio::time::sleep(secs(65.0)).await;
        assert_eq!(given(&["a", "b", "same", "newer"]), before);
    };
    let (seen, ()) = tokio::join!(run(&cluster, leader), meanwhile);
    assert_eq!(seen.result().error, None);
}

/// A test can take longer than the certificate of an agent, which is renewed meanwhile.
#[tokio::test(start_paused = true)]
async fn everybody_can_see_when_the_present_certificate_of_an_agent_ends() {
    let cluster = Cluster::of(&[agent("a")]);
    let agents: Arc<Mutex<Vec<AgentStatus>>> = Arc::default();
    let mut leader = coordinator(&cluster, config(60));
    leader.set_agents(agents.clone());
    let until = || {
        let agents = agents.lock().unwrap();
        agents[0].certificate.as_ref().map(|c| c.until)
    };
    let meanwhile = async {
        tokio::time::sleep(secs(10.0)).await;
        assert_eq!(until(), Some(SystemTime::UNIX_EPOCH));
        let new = SystemTime::UNIX_EPOCH + secs(1000.0);
        let renew = |agents: &mut BTreeMap<String, Fake>| {
            agents.get_mut("a:1").unwrap().certificate_until = new;
        };
        renew(&mut cluster.0.borrow_mut());
        tokio::time::sleep(secs(10.0)).await;
        assert_eq!(until(), Some(new));
    };
    let (seen, ()) = tokio::join!(run(&cluster, leader), meanwhile);
    assert_eq!(seen.result().error, None);
}

fn used_by(leader: &str, id: &str, test_id: &str, address: &str) -> LastUse {
    LastUse {
        id: id.into(),
        leader: leader.into(),
        serial: "4f2a".into(),
        address: address.parse().unwrap(),
        test: Some(TestRef {
            test_id: test_id.into(),
            leader_id: "l".into(),
        }),
        ago_ms: 60_000,
        your_address: "10.0.0.1".parse().unwrap(),
    }
}

/// What a leader knows of its own use of agents, by their addresses. If it does not know
/// that of one, the test with the ID `known` can be its own.
#[derive(Default)]
struct Notes {
    uses: RefCell<BTreeMap<String, String>>,
    cluster: Cluster,
}

impl Memory for Notes {
    fn is_own(&self, addr: &str, said: &LastUse, _: SystemTime) -> Option<bool> {
        let uses = self.uses.borrow();
        let by_test = said.test.as_ref().unwrap().test_id == "known";
        let is_other = uses.contains_key(addr);
        Some(uses.values().any(|id| *id == said.id) || !is_other && by_test)
    }

    fn forget(&self, addrs: &[String]) -> Vec<Option<String>> {
        // The leader could be killed when only some of them have answered.
        let agents = self.cluster.0.borrow();
        assert!(agents.values().all(|agent| agent.config.is_none()));
        let mut uses = self.uses.borrow_mut();
        addrs.iter().map(|addr| uses.remove(addr)).collect()
    }

    fn remember(&self, new: Vec<(String, String)>) {
        self.uses.borrow_mut().extend(new);
    }
}

/// The result of a test says that somebody else has used an agent before, and the same is
/// not counted again with each test.
#[tokio::test(start_paused = true)]
async fn a_result_says_who_else_uses_the_name_of_the_leader() {
    let used = |id: &str, test_id: &str| used_by("leader1", id, test_id, "10.0.0.9");
    // Whoever comes after the leader has asked can know the ID of its latest test.
    let thief = |test_id: &str| used("stolen", test_id);
    let agents: Arc<Mutex<Vec<AgentStatus>>> = Arc::default();
    for is_first in [true, false] {
        let of_other = used_by("leader2", "1", "unknown", "10.0.0.9");
        let cluster = Cluster::of(&[
            Fake {
                last_uses: vec![of_other.clone(), thief("unknown")],
                ..agent("a")
            },
            Fake {
                last_uses: vec![match is_first {
                    true => used("own", "known"),
                    false => thief("known"),
                }],
                used_meanwhile: Some(thief("known")),
                ..agent("b")
            },
            Fake {
                last_uses: vec![used("own", "unknown")],
                ..agent("c")
            },
            Fake {
                last_uses: vec![of_other],
                ..agent("d")
            },
            agent("e"),
        ]);
        let notes = Notes::default();
        notes.remember(vec![("c:1".into(), "own".into())]);
        let mut leader = coordinator(&cluster, config(5));
        leader.set_agents(agents.clone());
        leader.set_memory(Rc::new(notes));
        let seen = run(&cluster, leader).await;
        let warnings = |i: usize| &seen.result().nodes[i].warnings;
        for (i, test) in [(0, "test unknown"), (1, "test known")] {
            let [warning] = &warnings(i)[..] else {
                panic!("{:?}", warnings(i));
            };
            for part in [
                "by leader \"leader1\" (serial 4f2a) from 10.0.0.9, ",
                test,
                "which did not start that test at that time",
                "this leader has the address 10.0.0.1",
                "see REVOKING in netanvil-cli-certs(1)",
            ] {
                assert!(warning.contains(part), "{part}: {warning}");
            }
        }
        for i in [2, 3, 4] {
            assert_eq!(warnings(i), &Vec::<String>::new());
        }
        let agents = agents.lock().unwrap();
        let uses: Vec<_> = agents.iter().map(|agent| agent.unknown_uses).collect();
        assert_eq!(uses, [1, 1, 0, 0, 0]);
        let ids = agents.iter().map(|agent| {
            let ids = agent.last_uses.iter().map(|used| used.said.id.as_str());
            ids.collect::<Vec<_>>().join(" ")
        });
        let ids: Vec<_> = ids.collect();
        assert_eq!(ids, ["1 stolen", "stolen", "own", "1", ""]);
    }
}

/// `netanvil-cli leader` cannot say that another one on its machine did nothing.
#[tokio::test(start_paused = true)]
async fn a_leader_that_stores_nothing_only_knows_its_address() {
    for (address, is_noticed) in [("10.0.0.1", false), ("10.0.0.9", true)] {
        let used = used_by("leader1", "1", "t", address);
        for meanwhile in [false, true] {
            let cluster = Cluster::of(&[Fake {
                last_uses: (!meanwhile).then(|| used.clone()).into_iter().collect(),
                used_meanwhile: meanwhile.then(|| used.clone()),
                ..agent("a")
            }]);
            let seen = run(&cluster, coordinator(&cluster, config(5))).await;
            let warnings = seen.result().nodes[0].warnings.len();
            assert_eq!(warnings, usize::from(is_noticed), "{address} {meanwhile}");
        }
    }
}

/// So it recognizes that later, and nothing else.
#[tokio::test(start_paused = true)]
async fn a_leader_remembers_how_agents_call_its_use() {
    let refusing = |code| Fake {
        refuses: Some((code, "no")),
        ..agent("a")
    };
    let mute = Fake {
        lost_prepare_answers: 1,
        ..agent("a")
    };
    // The leader asks the first one before the others.
    for (first, expected) in [
        (agent("a"), "t at a, t at b"),
        // Nobody else was asked, and it was not used.
        (refusing(RefusalCode::Busy), "before a, before b"),
        (refusing(RefusalCode::Invalid), "before a, t at b"),
        // It can have begun by then.
        (refusing(RefusalCode::Other), "-, t at b"),
        // Nobody can say what has become of the request.
        (mute, "-, t at b"),
    ] {
        let cluster = Cluster::of(&[first, agent("b")]);
        let notes = Rc::new(Notes {
            cluster: cluster.clone(),
            ..Default::default()
        });
        let addrs = ["a", "b"].map(|id| (format!("{id}:1"), format!("before {id}")));
        notes.remember(addrs.into());
        let mut leader = coordinator(&cluster, config(5));
        leader.set_memory(notes.clone());
        run(&cluster, leader).await;
        let uses = notes.uses.borrow();
        let known = |addr: &str| uses.get(addr).map_or("-", String::as_str).to_string();
        assert_eq!([known("a:1"), known("b:1")].join(", "), expected);
    }
}
