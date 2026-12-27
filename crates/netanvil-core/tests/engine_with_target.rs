//! The engine against a model of a target, on a simulated clock.
//!
//! The target is `netanvil_test_servers::model`: a server with places, a queue
//! and service times, which exists only behind the executor. The thread of the
//! test is on a simulated clock, so `GenericTestBuilder::run` runs coordinator,
//! timer and workers on it, and the target answers on the same clock. What a
//! test counts is the only possible value, and a test takes as long as its code
//! needs.
//!
//! What needs a socket to be true is in `integration.rs` and in
//! `external_signal_e2e.rs`.

mod common;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{http_test, run_test};
use netanvil_clock::sim::{self, Sim};
use netanvil_core::{GenericGeneratorFactory, PoissonScheduler, TestResult, WorkerCommand};
use netanvil_metrics::histogram::new_latency_histogram;
use netanvil_test_servers::model::{Fate, Service, Target, TargetConfig, TargetStats};
use netanvil_types::{
    BoundsConfig, ConstraintConfig, ExternalMetricRef, GainsConfig, GenerateError, HttpRequestSpec,
    InternalMetric, MetricRef, MissingSignalBehavior, NetAnvilError, Placement, RateConfig,
    RequestContext, RequestGenerator, RequestScheduler, SchedulerConfig, SetpointConstraintConfig,
    SignalDirection, TestConfig,
};

/// The schedule of a test starts this long after its threads are ready, which
/// takes no time here.
const START: Duration = Duration::from_millis(5);

/// How long the workers take to end when nothing is left to wait for: ten
/// turns of 2 ms, in which what their tasks had open is closed.
const END: Duration = Duration::from_millis(20);

fn secs(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

fn ns(nanos: u64) -> Option<Duration> {
    Some(Duration::from_nanos(nanos))
}

/// What a result reports for requests that took 1 ms: its histograms keep
/// three digits, and report the largest value that they cannot tell from the
/// one recorded.
const ONE_MS: Option<Duration> = Some(Duration::from_nanos(1_000_447));

fn config(rps: f64, duration: Duration, cores: usize) -> TestConfig {
    TestConfig {
        targets: vec!["http://model.test/".into()],
        duration,
        rate: RateConfig::Static { rps },
        cores,
        timeout: Some(secs(10)),
        control_interval: secs(1),
        ..Default::default()
    }
}

/// A target whose client waits for an answer as long as `config` says, like
/// the executors of the protocols.
fn target_of(config: &TestConfig, target: TargetConfig) -> Target {
    Target::new(TargetConfig {
        timeout: Some(config.request_timeout()),
        ..target
    })
}

/// A target that answers everything after a millisecond.
fn fast_target(config: &TestConfig) -> Target {
    target_of(config, TargetConfig::default())
}

type HttpGenerator = Box<dyn RequestGenerator<Spec = HttpRequestSpec>>;

/// The built-in generators of `config`, each inside what `wrap` makes of it.
fn wrapped<G>(
    config: &TestConfig,
    wrap: impl Fn(HttpGenerator) -> G + Send + Sync + 'static,
) -> GenericGeneratorFactory<HttpRequestSpec>
where
    G: RequestGenerator<Spec = HttpRequestSpec> + 'static,
{
    let http = config.protocol.http().expect("a test over HTTP");
    let method = http.method.parse().expect("valid HTTP method");
    let inner = netanvil_http::generator_factory(config.targets.clone(), method, None);
    Box::new(move |core| Box::new(wrap(inner(core))))
}

/// Every request of the schedule is sent and recorded once, at its time: 200
/// per second for 3 seconds.
#[test]
fn every_request_of_the_schedule_is_sent_and_recorded_once() {
    let sim = Sim::start();
    let config = config(200.0, secs(3), 2);
    let target = fast_target(&config);

    let result = run_test(config, target.executors()).unwrap();

    assert_eq!(result.total_requests, 600);
    assert_eq!(result.total_errors, 0);
    assert_eq!(result.abandoned_requests, 0);
    assert_eq!(result.saturation.backpressure_drops, 0);
    assert_eq!(result.saturation.in_flight_drops, 0);
    assert_eq!(result.request_rate, 200.0);
    assert_eq!(target.served(), 600);
    let histograms = &result.histograms;
    assert_eq!(histograms.response_time.len(), 600);
    assert_eq!(histograms.service_time.len(), 600);
    // The two workers take turns, 5 ms apart, and so do the numbers of their
    // requests.
    let log = target.log();
    for (i, request) in (0..).zip(&log) {
        assert_eq!(request.arrived, START + ms(5) * i);
        assert_eq!(request.core_id, i as usize % 2);
        assert_eq!(request.request_id, u64::from(i));
    }
    assert_eq!(sim.elapsed(), START + secs(3) + END);
}

#[test]
fn rate_accuracy_across_core_counts() {
    for cores in [1, 4] {
        let sim = Sim::start();
        let config = config(150.0, secs(2), cores);
        let target = fast_target(&config);

        let result = run_test(config, target.executors()).unwrap();

        // 150 per second for 2 seconds, however many workers share them.
        assert_eq!(result.total_requests, 300, "{cores} cores");
        assert_eq!(target.served(), 300, "{cores} cores");
        let log = target.log();
        for core in 0..cores {
            let sent = log.iter().filter(|request| request.core_id == core);
            assert_eq!(sent.count(), 300 / cores, "core {core} of {cores}");
        }
        assert_eq!(result.saturation.rate_achievement, 1.0);
        assert_eq!(sim.elapsed(), START + secs(2) + END);
    }
}

/// Notes when each request was due, and stops the test once enough requests
/// have followed each other at the rate of the second step.
struct ScheduleRecorder {
    inner: HttpGenerator,
    /// When the requests of each worker were due.
    due: Arc<Mutex<[Vec<Instant>; 2]>>,
    stop: flume::Sender<WorkerCommand>,
}

/// Whether `gap` is what a worker has at `rps` in total, shared by two workers.
fn is_gap_at(gap: Duration, rps: f64) -> bool {
    gap.abs_diff(Duration::from_secs_f64(2.0 / rps)) <= Duration::from_nanos(1)
}

/// How many requests followed the one before them at `rps` in total.
fn gaps_at(due: &[Vec<Instant>; 2], rps: f64) -> usize {
    let gaps = due.iter().flat_map(|due| due.windows(2));
    gaps.filter(|pair| is_gap_at(pair[1] - pair[0], rps))
        .count()
}

impl RequestGenerator for ScheduleRecorder {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, context: &RequestContext) -> Result<Self::Spec, GenerateError> {
        let mut due = self.due.lock().unwrap();
        due[context.core_id].push(context.intended_time);
        if gaps_at(&due, 300.0) == 100 {
            let _ = self.stop.send(WorkerCommand::Stop);
        }
        self.inner.generate(context)
    }
}

/// Looks at when requests were due: a step changes the rate at its time, and
/// what is left of the interval of each worker changes with it.
#[test]
fn step_rate_changes_throughput() {
    let sim = Sim::start();
    let config = TestConfig {
        // Stopped long before, unless the second step never comes.
        duration: secs(240),
        rate: RateConfig::Step {
            steps: vec![(secs(0), 100.0), (secs(2), 300.0)],
        },
        ..config(0.0, secs(0), 2)
    };
    let target = fast_target(&config);

    let due: Arc<Mutex<[Vec<Instant>; 2]>> = Arc::default();
    let (stop, commands) = flume::unbounded();
    let recorded = due.clone();
    let generators = wrapped(&config, move |inner| ScheduleRecorder {
        inner,
        due: recorded.clone(),
        stop: stop.clone(),
    });
    let result = http_test(config, target.executors())
        .generator_factory(generators)
        .external_commands(commands)
        .run()
        .unwrap();

    // Each worker sends every 20 ms at 100 per second, half of that after the
    // other one. When the rate changes after 2 seconds, the first one has a
    // whole interval before it and the second one half of one, and an interval
    // is a third of what it was.
    let start = sim.started() + START;
    let at_first_rate = |first: u64, count: u64| (0..count).map(move |i| ms(first + 20 * i));
    let at_second_rate = |left: f64, count: u32| {
        let interval = 1e9 / 150.0;
        let since_change = move |i| ((left + f64::from(i)) * interval).round() as u64;
        (0..count).map(move |i| secs(2) + Duration::from_nanos(since_change(i)))
    };
    let expected = [
        at_first_rate(0, 101)
            .chain(at_second_rate(1.0, 50))
            .collect::<Vec<_>>(),
        at_first_rate(10, 100)
            .chain(at_second_rate(0.5, 51))
            .collect(),
    ];
    let due = due.lock().unwrap().clone();
    let due = due.map(|due| due.iter().map(|at| *at - start).collect::<Vec<_>>());
    assert_eq!(due, expected);
    // The hundredth request at the second rate has stopped the test.
    let stopped = *due[1].last().unwrap();
    assert_eq!(stopped, secs(2) + Duration::from_nanos(336_666_667));
    assert_eq!(result.duration, stopped);
    assert_eq!(result.last_sent, stopped);
    assert_eq!(sim.elapsed(), START + stopped + ms(1) + END);

    // Everything that was due was sent, and recorded once.
    assert_eq!(result.total_requests, 302);
    assert_eq!(result.total_errors, 0);
    assert_eq!(result.abandoned_requests, 0);
    assert_eq!(result.saturation.backpressure_drops, 0);
    assert_eq!(target.served(), 302);
    assert_eq!(result.histograms.response_time.len(), 302);
    let incomplete = result.incomplete.as_deref();
    assert_eq!(incomplete, Some("the test was stopped before its end"));
}

#[test]
fn error_endpoint_tracks_errors() {
    let sim = Sim::start();
    let config = config(100.0, secs(2), 1);
    let target = target_of(
        &config,
        TargetConfig {
            status: 500,
            ..Default::default()
        },
    );

    let result = run_test(config, target.executors()).unwrap();

    assert_eq!(result.total_requests, 200);
    // With the default threshold of 400, an answer of 500 is an error.
    assert_eq!(result.total_errors, 200, "{:?}", result.counts);
    assert_eq!(result.rejected, 200);
    assert_eq!(result.error_rate, Some(1.0));
    // An error has no latency.
    assert_eq!(result.latency_p50, None);
    assert_eq!(target.served(), 200);
    assert_eq!(sim.elapsed(), START + secs(2) + END);
}

#[test]
fn latency_reflects_server_delay() {
    let sim = Sim::start();
    let config = config(50.0, secs(2), 1);
    let target = target_of(
        &config,
        TargetConfig {
            service: Service::Fixed(ms(50)),
            ..Default::default()
        },
    );

    let result = run_test(config, target.executors()).unwrap();

    assert_eq!(result.total_requests, 100);
    // The delay of the server and nothing else, as the histograms keep it.
    let delay = ns(50_003_967);
    assert_eq!(result.latency_p50, delay);
    assert_eq!(result.latency_max, delay);
    assert_eq!(result.service_time_p50, delay);
    assert_eq!(result.service_time_max, delay);
    // The last request was due 20 ms before the end, and the workers wait
    // for its answer.
    assert_eq!(sim.elapsed(), START + ms(1980) + ms(50) + END);
}

/// Delays that differ from request to request, as the seed of the target has
/// them: the result has the delay of each request, and nothing else.
#[test]
fn latencies_are_the_delays_of_the_target() {
    let _sim = Sim::start();
    let config = config(50.0, secs(2), 2);
    let service = Service::Uniform {
        min: ms(20),
        max: ms(80),
        seed: 7,
    };
    let target = target_of(
        &config,
        TargetConfig {
            service,
            ..Default::default()
        },
    );

    let result = run_test(config, target.executors()).unwrap();

    let mut delays = new_latency_histogram();
    for request in target.log() {
        let Fate::Served { started, done } = request.fate else {
            panic!("not served: {request:?}");
        };
        // There is a place for everybody.
        assert_eq!(started, request.arrived);
        delays.record((done - started).as_nanos() as u64).unwrap();
    }
    assert_eq!(delays.len(), 100);
    assert!(result.histograms.response_time == delays);
    assert!(result.histograms.service_time == delays);
}

/// Holds up its worker once, as a client that cannot keep up would.
struct StallingGenerator {
    inner: HttpGenerator,
    generated: u64,
}

impl RequestGenerator for StallingGenerator {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, context: &RequestContext) -> Result<Self::Spec, GenerateError> {
        self.generated += 1;
        if self.generated == 100 {
            // The thread of the worker computes for a second.
            netanvil_clock::blocking::sleep(secs(1));
        }
        self.inner.generate(context)
    }
}

/// A target that is slow now and then, and a client that stalls once: the
/// latency of each request counts from when it was due, and the delays of the
/// target are not added to the requests that it answered quickly.
#[test]
fn coordinated_omission_detected_with_intermittent_delays() {
    const DELAY: Duration = Duration::from_millis(200);
    let sim = Sim::start();
    let config = config(200.0, secs(3), 1);
    // Every 20th request takes DELAY, beginning with the first one.
    let mut service = vec![ms(1); 20];
    service[0] = DELAY;
    let service = |i: u64| service[i as usize % 20];
    let target = target_of(
        &config,
        TargetConfig {
            service: Service::Cycle((0..20).map(service).collect()),
            ..Default::default()
        },
    );

    let generators = wrapped(&config, |inner| StallingGenerator {
        inner,
        generated: 0,
    });
    let result = http_test(config, target.executors())
        .generator_factory(generators)
        .run()
        .unwrap();

    // Each request once: one sample of each kind, and one arrival.
    assert_eq!(result.total_requests, 600);
    assert_eq!(result.total_errors, 0);
    assert_eq!(target.served(), 600);

    // Request number 99 is due after 495 ms, and the client stalls for a second
    // before it sends it. The 200 requests that become due meanwhile are sent
    // when it goes on, all at once.
    let due = |i: u64| ms(5 * i);
    let resumed = ms(1495);
    let sent = |i: u64| match i {
        99..=299 => resumed,
        _ => due(i),
    };
    // The answers to the slow requests 60 and 80 were there after 500 and
    // 600 ms, but the client only saw them when it went on. That is what a
    // client measures.
    let answered = |i: u64| match i {
        60 | 80 => resumed,
        _ => sent(i) + service(i),
    };
    let mut response_time = new_latency_histogram();
    let mut service_time = new_latency_histogram();
    for i in 0..600 {
        let nanos = |time: Duration| time.as_nanos() as u64;
        response_time.record(nanos(answered(i) - due(i))).unwrap();
        service_time.record(nanos(answered(i) - sent(i))).unwrap();
    }
    assert!(result.histograms.response_time == response_time);
    assert!(result.histograms.service_time == service_time);
    for (i, request) in (0..).zip(target.log()) {
        assert_eq!(request.arrived, START + sent(i), "request {i}");
    }

    // The delays of the server show in the high percentiles of the service
    // time, and are not added to the other requests.
    assert_eq!(result.service_time_p50, ONE_MS);
    assert_eq!(result.service_time_p90, ONE_MS);
    assert_eq!(result.service_time_p99, ns(200_015_871));
    assert_eq!(result.service_time_max, ns(1_195_376_639));
    // The requests that were due while the client stalled count their waiting
    // time: a second for number 99, the first of them, and 5 ms less for each
    // one after it. Number 100 waited 995 ms and was a slow one of the server
    // besides. Number 101 waited 990 ms, and six took longer: number 99, and
    // five slow ones of the server.
    assert_eq!(result.latency_p50, ONE_MS);
    assert_eq!(result.latency_p99, ns(991_428_607));
    assert_eq!(result.latency_max, ns(1_195_376_639));
    // The last slow request was due 100 ms before the end, and the workers
    // wait for its answer.
    assert_eq!(sim.elapsed(), START + due(580) + DELAY + END);
}

#[test]
fn poisson_scheduler_generates_load_at_target_rate() {
    let sim = Sim::start();
    let config = TestConfig {
        scheduler: SchedulerConfig::Poisson { seed: Some(42) },
        ..config(200.0, secs(3), 2)
    };
    let target = fast_target(&config);

    let result = run_test(config, target.executors()).unwrap();

    // The schedule of each worker follows from the seed. Every request of it
    // arrives at its time.
    let start = sim.started() + START;
    let mut expected = Vec::new();
    for worker in 0..2 {
        let mut schedule = PoissonScheduler::for_worker(100.0, start, Some(secs(3)), 42, worker);
        while let Some(due) = schedule.next_request_time() {
            expected.push((due - sim.started(), worker));
        }
    }
    expected.sort();
    let arrived: Vec<_> = target
        .log()
        .iter()
        .map(|r| (r.arrived, r.core_id))
        .collect();
    assert_eq!(arrived, expected);
    // Where 600 are expected, this seed gives a few more.
    assert_eq!(result.total_requests, 636);
    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
    assert_eq!(result.latency_max, ONE_MS);
}

/// 300 requests that are answered with `status`.
fn errors_with(status: u16, error_threshold: Option<u16>) -> (u64, u64) {
    let _sim = Sim::start();
    let mut config = config(100.0, secs(3), 1);
    if let Some(threshold) = error_threshold {
        config.protocol.http_mut().unwrap().error_threshold = threshold;
    }
    let target = target_of(
        &config,
        TargetConfig {
            status,
            ..Default::default()
        },
    );
    let result = run_test(config, target.executors()).unwrap();
    assert_eq!(result.total_requests, 300);
    assert_eq!(target.served(), 300);
    assert_eq!(result.total_errors, result.rejected, "{:?}", result.counts);
    (result.total_errors, result.histograms.response_time.len())
}

/// Then only failures of the transport count.
#[test]
fn error_threshold_zero_ignores_http_errors() {
    assert_eq!(errors_with(500, Some(0)), (0, 300));
}

#[test]
fn error_threshold_500_only_counts_server_errors() {
    assert_eq!(errors_with(404, Some(500)), (0, 300));
    assert_eq!(errors_with(500, Some(500)), (300, 0));
}

#[test]
fn error_threshold_default_counts_4xx_and_5xx() {
    assert_eq!(errors_with(404, None), (300, 0));
    assert_eq!(errors_with(399, None), (0, 300));
}

/// A rate that a PID controller sets to keep `metric` at `target`.
fn kept_at(metric: MetricRef, target: f64, gains: GainsConfig, rates: [f64; 3]) -> RateConfig {
    let [min_rps, initial_rps, max_rps] = rates;
    RateConfig::Adaptive {
        bounds: BoundsConfig { min_rps, max_rps },
        warmup: None,
        initial_rps: Some(initial_rps),
        constraints: vec![ConstraintConfig::Setpoint(SetpointConstraintConfig {
            id: "kept".into(),
            metric,
            smoother: None,
            target,
            gains,
        })],
        increase: None,
        cooldown: None,
        floor: None,
        rate_change_limits: None,
    }
}

/// When the target answered the last request that it got, which is after the
/// end of the test if that one was due in its last millisecond.
fn last_answer(target: &Target) -> Duration {
    match target.log().last().map(|request| request.fate) {
        Some(Fate::Served { done, .. }) => done,
        other => panic!("not served: {other:?}"),
    }
}

/// A rate in millionths of a request per second. What a controller computes is
/// compared as far as its arithmetic is exact.
fn millionths(rate: f64) -> u64 {
    (rate * 1e6).round() as u64
}

/// How many requests are due until the end of each second, if `rate(k)` is the
/// rate in second number `k`: one at the start, and one whenever the rates so
/// far add up to a whole number.
fn due_by_the_second(rate: impl Fn(u32) -> f64, seconds: u32) -> Vec<u64> {
    let mut sum = 0.0;
    let mut due = Vec::new();
    for second in 0..seconds {
        sum += rate(second);
        due.push(sum.floor() as u64 + 1);
    }
    due
}

/// A target that reports its load, and a rate that is to keep the load at 70:
/// what the target reports reaches the controller at every tick, and what the
/// controller decides is what the target gets.
#[test]
fn pid_controller_adapts_rate_based_on_external_server_load() {
    let sim = Sim::start();
    let load = MetricRef::External(ExternalMetricRef {
        name: "load".into(),
        direction: SignalDirection::default(),
        stale_after_ticks: 3,
        on_missing: MissingSignalBehavior::default(),
    });
    let gains = GainsConfig::Manual {
        kp: 0.3,
        ki_per_s: 0.1,
        kd_s: 0.1,
    };
    let config = TestConfig {
        duration: secs(18),
        // It starts well above the rate at which the load is 70.
        rate: kept_at(load, 70.0, gains, [50.0, 2000.0, 5000.0]),
        timeout: Some(secs(5)),
        ..config(0.0, secs(0), 1)
    };
    let target = fast_target(&config);

    // The load of the target is a tenth of the requests that it got in the
    // last second, and 100 at most: 70 at 700 requests per second.
    let asked = Rc::new(RefCell::new(Vec::new()));
    let decided = Rc::new(RefCell::new(Vec::new()));
    let (answers, decisions, loaded) = (asked.clone(), decided.clone(), target.clone());
    let result = http_test(config, target.executors())
        .pushed_signal_source(move || {
            let mut answers = answers.borrow_mut();
            let before = answers.last().map_or(0, |(_, served, _)| *served);
            let served = loaded.served();
            let load = ((served - before) as f64 * 0.1).min(100.0);
            answers.push((sim::elapsed(), served, load));
            vec![("load".into(), load)]
        })
        .on_progress(move |update| decisions.borrow_mut().push(update.target_rps))
        .run()
        .unwrap();

    // The target is asked at every tick.
    let asked = asked.borrow();
    let asked_at: Vec<_> = asked.iter().map(|(at, ..)| *at).collect();
    assert_eq!(
        asked_at,
        (1..=18).map(|k| START + secs(k)).collect::<Vec<_>>()
    );

    // Above 1000 requests per second the load is 100: 30 above its target, 3/7
    // of it. As long as that error does not change, only the integral gain
    // acts, and takes 0.1 of it from ln(rate) in each second.
    let rate = |tick: u32| 2000.0 * (-3.0 / 70.0 * f64::from(tick)).exp();
    let decided: Vec<_> = decided
        .borrow()
        .iter()
        .map(|rate| millionths(*rate))
        .collect();
    let expected: Vec<_> = (1..=17).map(|tick| millionths(rate(tick))).collect();
    assert_eq!(decided[..17], expected);
    // That takes 17 seconds. Then the rate is 965 per second, and the load of
    // the target is no longer at its limit: it got 966 requests in that second.
    let loads: Vec<_> = asked.iter().map(|(_, _, load)| *load).collect();
    assert_eq!(loads[..17], [100.0; 17]);
    assert_eq!(loads[17], 966.0 * 0.1);

    // The target got what the controller decided. A rate applies from the last
    // request that the timer has handed out when it hears of the decision,
    // which is due up to a millisecond after it. Until there the rate is the
    // old one, which is higher, and three times that made a whole request of
    // the fraction that was left at the end of a second: the last time in the
    // 18th second, which is why it has 966.
    let served: Vec<_> = asked.iter().map(|(_, served, _)| *served).collect();
    let by_the_rates = due_by_the_second(rate, 18);
    let more: Vec<_> = served
        .iter()
        .zip(&by_the_rates)
        .map(|(s, r)| s - r)
        .collect();
    assert_eq!(more, [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1]);
    assert_eq!(by_the_rates[17], 25_632);
    assert_eq!(result.total_requests, 25_633);
    assert_eq!(target.served(), 25_633);
    assert_eq!(result.total_errors, 0);
    assert_eq!(sim.elapsed(), last_answer(&target) + END);
}

/// A rate that is to keep the 99th percentile of the latency at 100 ms. The
/// latency is 1 ms, far below that, so the rate grows as fast as it may.
#[test]
fn pid_without_external_signal_generates_requests() {
    let sim = Sim::start();
    let gains = GainsConfig::Manual {
        kp: 0.1,
        ki_per_s: 0.05,
        kd_s: 0.05,
    };
    let latency = MetricRef::Internal(InternalMetric::LatencyP99);
    let config = TestConfig {
        duration: secs(6),
        rate: kept_at(latency, 100.0, gains, [10.0, 200.0, 5000.0]),
        timeout: Some(secs(5)),
        ..config(0.0, secs(0), 1)
    };
    let target = fast_target(&config);

    let seen = Rc::new(RefCell::new(Vec::new()));
    let (ticks, loaded) = (seen.clone(), target.clone());
    let result = http_test(config, target.executors())
        .on_progress(move |update| {
            let latency = update.window.latency_p99_ns.map(Duration::from_nanos);
            let tick = (millionths(update.target_rps), latency, loaded.served());
            ticks.borrow_mut().push(tick);
        })
        .run()
        .unwrap();

    // The error is 99 % of the target, so the integral gain alone asks for 5 %
    // more in each second. A rate may grow by 10 % in 3 seconds, which is less.
    let rate = |tick: u32| 200.0 * 1.1f64.powf(f64::from(tick) / 3.0);
    let due = due_by_the_second(rate, 6);
    assert_eq!(due, [201, 407, 620, 840, 1067, 1302]);
    let expected: Vec<_> = (1..=6)
        .map(|tick| (millionths(rate(tick)), ONE_MS, due[tick as usize - 1]))
        .collect();
    assert_eq!(*seen.borrow(), expected);
    assert_eq!(result.total_requests, 1302);
    assert_eq!(result.total_errors, 0);
    assert_eq!(result.latency_max, ONE_MS);
    assert_eq!(sim.elapsed(), last_answer(&target) + END);
}

/// Without a controller that looks at anything, the rate is the configured one
/// at every tick.
#[test]
fn external_signal_not_configured_does_not_affect_static_rate() {
    let sim = Sim::start();
    let config = TestConfig {
        timeout: Some(secs(5)),
        ..config(100.0, secs(2), 1)
    };
    let target = fast_target(&config);

    let rates = Rc::new(RefCell::new(Vec::new()));
    let ticks = rates.clone();
    let result = http_test(config, target.executors())
        .on_progress(move |update| ticks.borrow_mut().push(update.target_rps))
        .run()
        .unwrap();

    assert_eq!(*rates.borrow(), [100.0, 100.0]);
    assert_eq!(result.total_requests, 200);
    assert_eq!(result.request_rate, 100.0);
    for (i, request) in (0..).zip(target.log()) {
        assert_eq!(request.arrived, START + ms(10) * i);
    }
    assert_eq!(sim.elapsed(), START + secs(2) + END);
}

/// What a caller connects to a test is used by it: commands, the signal that
/// it is ready, a source of signals and a callback for progress.
#[test]
fn hooks_connect_the_caller_to_the_test() {
    let sim = Sim::start();
    let config = config(10.0, secs(60), 1);
    let target = fast_target(&config);
    let (stop, commands) = flume::unbounded();
    let (ready_tx, ready) = flume::bounded(1);
    let seen = Rc::new(RefCell::new(Vec::new()));
    let (signals, progress) = (seen.clone(), seen.clone());

    // Stop the test from inside, once it has reported progress.
    let result = http_test(config, target.executors())
        .external_commands(commands)
        .ready_signal(ready_tx)
        .pushed_signal_source(move || {
            signals.borrow_mut().push(("signals", sim::elapsed()));
            vec![("load".into(), 1.0)]
        })
        .on_progress(move |_| {
            progress.borrow_mut().push(("progress", sim::elapsed()));
            let _ = stop.send(WorkerCommand::Stop);
        })
        .run()
        .unwrap();

    assert_eq!(ready.try_recv(), Ok(()));
    // The first tick comes after a second. The command that it causes ends the
    // test at once, with a tick that shows what there was until then.
    let tick = START + secs(1);
    let ticks = [("signals", tick), ("progress", tick)].repeat(2);
    assert_eq!(*seen.borrow(), ticks);
    assert_eq!(result.duration, secs(1));
    // The request that was due at that instant had been sent.
    assert_eq!(result.total_requests, 11);
    assert_eq!(target.served(), 11);
    let incomplete = result.incomplete.as_deref();
    assert_eq!(incomplete, Some("the test was stopped before its end"));
    assert_eq!(sim.elapsed(), tick + ms(1) + END);
}

#[test]
fn a_ready_test_waits_for_the_go_ahead() {
    const WAIT: Duration = Duration::from_millis(1500);
    let waiting = |gate, commands| {
        let config = config(10.0, secs(1), 1);
        let target = fast_target(&config);
        let (ready_tx, ready) = flume::bounded(1);
        let test = http_test(config, target.executors())
            .ready_signal(ready_tx)
            .start_gate(gate)
            .external_commands(commands);
        (test, target, ready)
    };

    // Closing the gate or stopping the test: no load.
    let sim = Sim::start();
    let (gate_tx, gate) = flume::bounded(1);
    let (test, target, ready) = waiting(gate, flume::unbounded().1);
    sim.after(WAIT, move || {
        assert_eq!(ready.try_recv(), Ok(()));
        drop(gate_tx);
    });
    let error = test.run().unwrap_err().to_string();
    assert_eq!(
        error,
        "engine failure: the test was cancelled before it started"
    );
    assert_eq!(target.served(), 0);
    assert_eq!(sim.elapsed(), WAIT);
    drop(sim);

    let sim = Sim::start();
    let (_gate_tx, gate) = flume::bounded(1);
    let (stop, commands) = flume::unbounded();
    let (test, target, ready) = waiting(gate, commands);
    sim.after(WAIT, move || {
        assert_eq!(ready.try_recv(), Ok(()));
        stop.send(WorkerCommand::Stop).unwrap();
    });
    let error = test.run().unwrap_err();
    assert!(matches!(error, NetAnvilError::StoppedEarly), "{error}");
    assert_eq!(target.served(), 0);
    assert_eq!(sim.elapsed(), WAIT);
    drop(sim);

    let sim = Sim::start();
    let (gate_tx, gate) = flume::bounded(1);
    let (test, target, ready) = waiting(gate, flume::unbounded().1);
    let idle = target.clone();
    sim.after(WAIT, move || {
        assert_eq!(ready.try_recv(), Ok(()));
        assert_eq!(idle.served(), 0, "load before the go-ahead");
        gate_tx.send(Placement::alone(1)).unwrap();
    });
    let result = test.run().unwrap();
    // The wait is not part of the test.
    assert_eq!(result.total_requests, 10);
    assert_eq!(result.duration, secs(1));
    for (i, request) in (0..).zip(target.log()) {
        assert_eq!(request.arrived, WAIT + START + ms(100) * i);
    }
    assert_eq!(sim.elapsed(), WAIT + START + secs(1) + END);
}

#[test]
fn windows_and_final_histograms_agree_with_the_totals() {
    let sim = Sim::start();
    let config = config(100.0, secs(3), 1);
    let target = fast_target(&config);
    let windows = Rc::new(RefCell::new(Vec::new()));
    let drained = Rc::new(RefCell::new(Vec::new()));
    let (seen, at) = (windows.clone(), drained.clone());

    let result = http_test(config, target.executors())
        .on_window(move |window, measured| {
            seen.borrow_mut().push((
                window.total_requests(),
                window.histogram().len(),
                measured.total_requests(),
            ));
        })
        .on_drain(move || at.borrow_mut().push(sim::elapsed()))
        .run()
        .unwrap();

    // The workers report 50 ms before each tick, so that a tick has a whole
    // window, and once more when the sending ends. So the first window lacks
    // what the last one has besides its own. There is no warmup: everything is
    // measured.
    assert_eq!(
        *windows.borrow(),
        [(95, 95, 95), (100, 100, 195), (105, 105, 300)]
    );
    assert_eq!(result.total_requests, 300);
    assert_eq!(result.histograms.response_time.len(), 300);
    assert_eq!(result.histograms.service_time.len(), 300);
    // The caller hears of the end of the sending once, when it has ended.
    assert_eq!(*drained.borrow(), [START + secs(3)]);
    assert_eq!(sim.elapsed(), START + secs(3) + END);
}

/// The rate controller has to tell a target that hangs from an idle one.
#[test]
fn requests_in_flight_are_known_while_nothing_completes() {
    let sim = Sim::start();
    let config = TestConfig {
        drain_timeout: Some(ms(100)),
        timeout: Some(secs(5)),
        ..config(50.0, secs(2), 1)
    };
    // It takes every request and answers none.
    let target = target_of(
        &config,
        TargetConfig {
            places: 0,
            ..Default::default()
        },
    );
    let seen = Rc::new(RefCell::new(Vec::new()));
    let ticks = seen.clone();

    let result = http_test(config, target.executors())
        .on_progress(move |update| {
            let window = &update.window;
            let tick = (window.in_flight, window.latency_p99_ns);
            ticks.borrow_mut().push(tick);
        })
        .run()
        .unwrap();

    // What the workers reported 50 ms before the first tick, and at the end of
    // the sending: a request every 20 ms until then, and no answer.
    assert_eq!(*seen.borrow(), [(Some(48), None), (Some(100), None)]);
    assert_eq!(target.log().len(), 100);
    assert_eq!(target.served(), 0);
    // Nobody waits for them longer than the drain timeout.
    assert_eq!(result.total_requests, 0);
    assert_eq!(result.abandoned_requests, 100);
    assert_eq!(result.latency_p99, None);
    assert_eq!(sim.elapsed(), START + secs(2) + ms(100) + END);
}

/// Fails on every `period`-th call.
struct FailingGenerator {
    inner: HttpGenerator,
    period: u64,
    calls: u64,
}

impl RequestGenerator for FailingGenerator {
    type Spec = HttpRequestSpec;

    fn generate(&mut self, context: &RequestContext) -> Result<Self::Spec, GenerateError> {
        self.calls += 1;
        if self.calls.is_multiple_of(self.period) {
            return Err(GenerateError("boom".into()));
        }
        self.inner.generate(context)
    }
}

/// One second of 20 requests, with a generator that fails on every
/// `period`-th call.
fn failing_generate(period: u64) -> (netanvil_types::Result<TestResult>, Target) {
    let config = config(20.0, secs(1), 1);
    let target = fast_target(&config);
    let generators = wrapped(&config, move |inner| FailingGenerator {
        inner,
        period,
        calls: 0,
    });
    let result = http_test(config, target.executors())
        .generator_factory(generators)
        .run();
    (result, target)
}

#[test]
fn a_test_in_which_the_generator_always_fails_has_failed() {
    let sim = Sim::start();
    let (result, target) = failing_generate(1);
    let error = result.unwrap_err().to_string();
    let expected = "engine failure: no request was sent: the generator failed all 20 times";
    assert_eq!(error, expected);
    assert_eq!(target.log(), []);
    assert_eq!(sim.elapsed(), START + secs(1) + END);
}

/// The failures reach no target and are kept apart from what was sent.
#[test]
fn generator_failures_do_not_disturb_the_other_requests() {
    let sim = Sim::start();
    let (result, target) = failing_generate(2);
    let result = result.unwrap();
    assert_eq!(result.total_requests, 10);
    assert_eq!(result.generator_errors, 10);
    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
    // Every second request of the schedule is sent, at its time.
    for (i, request) in (0..).zip(target.log()) {
        assert_eq!(request.arrived, START + ms(100) * i);
    }
    assert_eq!(target.served(), 10);
    assert_eq!(result.latency_p50, ONE_MS);
    assert_eq!(result.latency_max, ONE_MS);
    assert_eq!(sim.elapsed(), START + secs(1) + END);
}

/// Five minutes against a target that serves 200 requests per second, with one
/// minute of 300 in the middle.
#[test]
fn an_overloaded_target_refuses_what_it_cannot_serve() {
    let sim = Sim::start();
    let config = TestConfig {
        rate: RateConfig::Step {
            steps: vec![(secs(0), 100.0), (secs(120), 300.0), (secs(180), 100.0)],
        },
        ..config(0.0, secs(300), 4)
    };
    // Four at a time, 20 ms each, and 50 may wait.
    let target = target_of(
        &config,
        TargetConfig {
            places: 4,
            backlog: 50,
            service: Service::Fixed(ms(20)),
            ..Default::default()
        },
    );
    let windows = Rc::new(RefCell::new(Vec::new()));
    let seen = windows.clone();
    let result = http_test(config, target.executors())
        .on_window(move |window, _| {
            let counts = (window.total_requests(), window.total_errors());
            seen.borrow_mut().push(counts);
        })
        .run()
        .unwrap();

    // Every request that was due was sent, at its time.
    assert_eq!(result.total_requests, 100 * 120 + 300 * 60 + 100 * 120);
    assert_eq!(result.saturation.rate_achievement, 1.0);
    assert_eq!(result.saturation.scheduling_delay_max_ns, 0);
    // The last one was due 10 ms before the end.
    assert_eq!(sim.elapsed(), START + secs(300) - ms(10) + ms(20) + END);

    // In the minute of 300 per second, 100 are too many. The first 50 of them
    // wait, which takes half a second. After that, every third is refused.
    assert_eq!(result.rejected, 100 * 60 - 50);
    assert_eq!(result.total_errors, result.rejected);
    let stats = TargetStats {
        served: 42_000 - 5950,
        refused: 5950,
        most_waiting: 50,
    };
    assert_eq!(target.stats(), stats);
    // What the coordinator sees each second, in the middle of that minute.
    let windows = windows.borrow();
    assert_eq!(windows.len(), 300);
    assert!(windows[125..175].iter().all(|w| *w == (300, 100)));

    // Latencies are those of the requests that were served. Two thirds of them
    // found a free place, and took the 20 ms of the service.
    let fast = ns(20_004_863);
    assert_eq!(result.latency_p50, fast);
    assert_eq!(result.service_time_p50, fast);
    // The others had 50 before them, which takes 250 ms, and the rest of the
    // 5 ms after which the next place is free: 273 ms at most.
    let slow = ns(273_416_191);
    assert_eq!(result.latency_p90, slow);
    assert_eq!(result.latency_p99, slow);
    assert_eq!(result.latency_max, slow);
    // Nothing was added by the client.
    assert_eq!(result.service_time_max, result.latency_max);
}

/// A target that falls behind: one request at a time takes it 30 ms, and one
/// comes every 20 ms. The client gives up on an answer after 250 ms.
#[test]
fn a_client_gives_up_on_answers_that_come_too_late() {
    let sim = Sim::start();
    let config = TestConfig {
        timeout: Some(ms(250)),
        ..config(50.0, secs(2), 1)
    };
    let target = target_of(
        &config,
        TargetConfig {
            places: 1,
            service: Service::Fixed(ms(30)),
            ..Default::default()
        },
    );

    let result = run_test(config, target.executors()).unwrap();

    // Request number k arrives after 20 ms times k, and is answered when the
    // target has served the k before it and this one: 10 ms times k later, and
    // 30 ms. For number 22 that is the timeout to the nanosecond, which is in
    // time, and for all after it the client has given up.
    assert_eq!(result.total_requests, 100);
    assert_eq!(result.timeouts, 77);
    assert_eq!(result.total_errors, 77, "{:?}", result.counts);
    assert_eq!(result.histograms.response_time.len(), 23);
    assert_eq!(result.latency_max, ns(250_085_375));
    // The target does not hear of that, and serves them all the same. When the
    // last one arrives, the 33rd before it is being served.
    let stats = TargetStats {
        served: 100,
        refused: 0,
        most_waiting: 33,
    };
    assert_eq!(target.stats(), stats);
    for (k, request) in (0..).zip(target.log()) {
        let fate = Fate::Served {
            started: START + ms(30) * k,
            done: START + ms(30) * (k + 1),
        };
        assert_eq!((request.arrived, request.fate), (START + ms(20) * k, fate));
    }
    // The workers wait until the last request has timed out.
    assert_eq!(sim.elapsed(), START + ms(1980) + ms(250) + END);
}
