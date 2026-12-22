//! Closed-loop behaviour of the adaptive controller against simulated targets.
//!
//! Everything runs on a `TestClock` with fixed seeds, so the tests are
//! deterministic and take no real time. The controllers are built from
//! configuration with `build_rate_controller`, the way the engine does it.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use netanvil_core::{build_rate_controller, Clock, TestClock};
use netanvil_types::{MetricsSummary, RateConfig, RateController};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Simulated targets
// ---------------------------------------------------------------------------

/// Deterministic noise, roughly Gaussian with unit variance.
struct Noise(u64);

impl Noise {
    fn uniform(&mut self) -> f64 {
        // SplitMix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }

    fn next(&mut self) -> f64 {
        (0..12).map(|_| self.uniform()).sum::<f64>() - 6.0
    }
}

fn window(rate: f64, dt: f64) -> MetricsSummary {
    MetricsSummary {
        total_requests: (rate * dt).round().max(1.0) as u64,
        request_rate: rate,
        window_duration: Duration::from_secs_f64(dt),
        in_flight: Some(1),
        ..Default::default()
    }
}

fn with_p99(mut m: MetricsSummary, ms: f64) -> MetricsSummary {
    m.latency_p50_ns = Some((ms * 0.5e6) as u64);
    m.latency_p90_ns = Some((ms * 0.9e6) as u64);
    m.latency_p99_ns = Some((ms * 1e6) as u64);
    m
}

/// Open-loop fluid queue: latency rises towards capacity and grows without
/// bound beyond it. Requests waiting longer than the timeout are abandoned.
struct Queue {
    base_ms: f64,
    queued: f64,
    timeout_s: f64,
}

impl Queue {
    fn new(base_ms: f64) -> Self {
        Self {
            base_ms,
            queued: 0.0,
            timeout_s: 30.0,
        }
    }

    fn step(&mut self, rate: f64, capacity: f64, dt: f64) -> MetricsSummary {
        self.queued = (self.queued + (rate - capacity) * dt).max(0.0);
        let limit = capacity * self.timeout_s;
        let timeouts = (self.queued - limit).max(0.0);
        self.queued -= timeouts;
        let load = (rate / capacity).min(0.98);
        let ms = self.base_ms / (1.0 - load) + self.queued / capacity * 1000.0;
        let done = rate.min(capacity) * dt + timeouts;
        with_p99(
            MetricsSummary {
                total_requests: done.round() as u64,
                total_errors: timeouts as u64,
                timeout_count: timeouts as u64,
                error_rate: timeouts / done.max(1.0),
                request_rate: done / dt,
                window_duration: Duration::from_secs_f64(dt),
                in_flight: Some((self.queued + rate * ms / 1000.0).ceil() as u64),
                ..Default::default()
            },
            ms,
        )
    }
}

/// Metric that follows `(rate / 1000)^gain * 100` after a dead time and a lag,
/// both in seconds, so that it does not depend on the control interval.
struct Lagged {
    gain: f64,
    lag_s: f64,
    dead_s: f64,
    time: f64,
    history: VecDeque<(f64, f64)>,
    value: Option<f64>,
}

impl Lagged {
    fn new(gain: f64, lag_s: f64, dead_s: f64) -> Self {
        Self {
            gain,
            lag_s,
            dead_s,
            time: 0.0,
            history: VecDeque::new(),
            value: None,
        }
    }

    fn step(&mut self, rate: f64, dt: f64) -> f64 {
        const FINE: f64 = 0.1;
        for _ in 0..(dt / FINE).round() as usize {
            self.time += FINE;
            self.history.push_back((self.time, rate));
            while self.history.len() > 1 && self.history[1].0 <= self.time - self.dead_s {
                self.history.pop_front();
            }
            let goal = 100.0 * (self.history[0].1 / 1000.0).powf(self.gain);
            let value = self.value.get_or_insert(goal);
            *value += (goal - *value) * (1.0 - (-FINE / self.lag_s.max(1e-6)).exp());
        }
        self.value.unwrap()
    }
}

// ---------------------------------------------------------------------------
// Simulation loop
// ---------------------------------------------------------------------------

struct Loop {
    controller: Box<dyn RateController>,
    clock: Arc<TestClock>,
    dt: f64,
    time: f64,
}

/// End time of a window, and the rate applied during it.
type Run = Vec<(f64, f64)>;

impl Loop {
    fn new(config: Value, dt: f64, test_secs: f64) -> Self {
        let config: RateConfig = serde_json::from_value(config).expect("config");
        let clock = Arc::new(TestClock::new());
        let controller = build_rate_controller(
            &config,
            Duration::from_secs_f64(dt),
            clock.now(),
            Duration::from_secs_f64(test_secs),
            clock.clone(),
            None,
        )
        .expect("valid config");
        Self {
            controller,
            clock,
            dt,
            time: 0.0,
        }
    }

    fn rate(&self) -> f64 {
        self.controller.current_rate()
    }

    /// Run for `secs`. `target` gets (time, rate, dt) of each window.
    fn run(&mut self, secs: f64, mut target: impl FnMut(f64, f64, f64) -> MetricsSummary) -> Run {
        let verbose = std::env::var_os("CLOSED_LOOP_TRACE").is_some();
        (0..(secs / self.dt).round() as usize)
            .map(|_| {
                let rate = self.rate();
                let summary = target(self.time, rate, self.dt);
                self.time += self.dt;
                self.clock.advance(Duration::from_secs_f64(self.dt));
                self.controller.update(&summary);
                if verbose {
                    eprintln!(
                        "t={:6.0} rate={rate:8.1} p99={:8.1} timeouts={:5} -> {:8.1} {:?}",
                        self.time,
                        summary.latency_p99_ns.unwrap_or(0) as f64 / 1e6,
                        summary.timeout_count,
                        self.rate(),
                        self.controller.last_binding(),
                    );
                }
                (self.time, rate)
            })
            .collect()
    }
}

fn peak(run: &[(f64, f64)]) -> f64 {
    run.iter().map(|s| s.1).fold(0.0, f64::max)
}

fn lowest(run: &[(f64, f64)]) -> f64 {
    run.iter().map(|s| s.1).fold(f64::MAX, f64::min)
}

fn after(run: &Run, time: f64) -> &[(f64, f64)] {
    &run[run.partition_point(|s| s.0 <= time)..]
}

/// Time after which the rate stays within `band` (relative) of `ideal`.
fn settled_at(run: &Run, ideal: f64, band: f64) -> f64 {
    run.iter()
        .rposition(|s| (s.1 / ideal - 1.0).abs() > band)
        .map_or(0.0, |i| run.get(i + 1).map_or(f64::INFINITY, |s| s.0))
}

fn assert_between(what: &str, value: f64, low: f64, high: f64) {
    assert!(
        (low..=high).contains(&value),
        "{what} is {value:.1}, expected {low:.1} to {high:.1}"
    );
}

// ---------------------------------------------------------------------------
// Configurations
// ---------------------------------------------------------------------------

fn secs(s: f64) -> Value {
    serde_json::to_value(Duration::from_secs_f64(s)).unwrap()
}

/// `Adaptive` configuration with `extra` fields merged in.
fn adaptive(min: f64, max: f64, initial: f64, constraints: Value, extra: Value) -> Value {
    let mut body = json!({
        "bounds": { "min_rps": min, "max_rps": max },
        "initial_rps": initial,
        "constraints": constraints,
    });
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    json!({ "Adaptive": body })
}

fn threshold(id: &str, metric: Value, limit: f64, extra: Value) -> Value {
    let mut c = json!({ "type": "Threshold", "id": id, "metric": metric, "threshold": limit });
    for (key, value) in extra.as_object().unwrap() {
        c[key] = value.clone();
    }
    c
}

fn setpoint(metric: Value, target: f64, gains: Value) -> Value {
    json!({
        "type": "Setpoint", "id": "pid", "metric": metric, "target": target, "gains": gains,
    })
}

/// What `--rate-mode adaptive --latency-limit <ms>` builds.
fn latency_limit(limit_ms: f64, max: f64, extra: Value) -> Value {
    let constraints = json!([
        threshold("timeout", json!("TimeoutFraction"), 0.01, json!({})),
        threshold("inflight", json!("InFlightDropFraction"), 0.01, json!({})),
        threshold(
            "latency",
            json!("LatencyP99"),
            limit_ms,
            json!({ "persistence": 2, "self_caused_cap": 1.5 })
        ),
        threshold("error_rate", json!("ErrorRate"), 5.0, json!({})),
    ]);
    let mut all = json!({ "warmup": { "rps": 100.0, "duration": secs(10.0) } });
    for (key, value) in extra.as_object().unwrap() {
        all[key] = value.clone();
    }
    let mut config = adaptive(10.0, max, 100.0, constraints, all);
    config["Adaptive"]
        .as_object_mut()
        .unwrap()
        .remove("initial_rps");
    config
}

const NO_FLOOR: &str = "no floor";

fn floor_setting(name: &str) -> Value {
    if name == NO_FLOOR {
        json!({ "floor": null })
    } else {
        json!({})
    }
}

/// Setpoint of p99 = 100 ms with the given gains and no smoothing.
fn tracking(gains: Value, initial: f64, extra: Value) -> Value {
    let mut c = setpoint(json!("LatencyP99"), 100.0, gains);
    c["smoother"] = json!({ "type": "None" });
    adaptive(1.0, 100_000.0, initial, json!([c]), extra)
}

// ---------------------------------------------------------------------------
// Threshold (AIMD) constraints
// ---------------------------------------------------------------------------

#[test]
fn latency_limit_is_approached_and_kept() {
    // p99 = 5 / (1 - load) ms: the 50 ms limit is at 90% load, 4500 rps.
    let mut sim = Loop::new(latency_limit(50.0, 10_000.0, json!({})), 3.0, 900.0);
    let mut target = Queue::new(5.0);
    let run = sim.run(900.0, |_, rate, dt| target.step(rate, 5000.0, dt));
    assert_between("peak", peak(&run), 4000.0, 5300.0);
    let end = after(&run, 600.0);
    assert_between("lowest late rate", lowest(end), 3600.0, 4600.0);
    assert_between("highest late rate", peak(end), 4200.0, 4800.0);
}

#[test]
fn capacity_drop_is_followed_with_and_without_floor() {
    for floor in ["default floor", NO_FLOOR] {
        let config = latency_limit(50.0, 10_000.0, floor_setting(floor));
        let mut sim = Loop::new(config, 3.0, 600.0);
        let mut target = Queue::new(5.0);
        let capacity = |t| if t < 450.0 { 5000.0 } else { 2500.0 };
        let mut worst_ms: f64 = 0.0;
        let run = sim.run(1200.0, |t, rate, dt| {
            let m = target.step(rate, capacity(t), dt);
            if t > 600.0 {
                worst_ms = worst_ms.max(m.latency_p99_ns.unwrap() as f64 / 1e6);
            }
            m
        });
        // Below the new capacity soon after the drop; after one probe of the
        // new limit, for good.
        let settling = after(&run, 450.0).to_vec();
        let first = settling.iter().find(|s| s.1 < 2500.0).unwrap().0;
        assert_between("first below capacity", first - 450.0, 0.0, 15.0);
        let below = settled_at(&settling, 1250.0, 1.0);
        assert_between("for good below capacity", below - 450.0, 0.0, 75.0);
        assert!(worst_ms < 500.0, "{floor}: p99 reached {worst_ms:.0} ms");
        // Repeated cuts on old measurements would drive the rate far down.
        assert_between(
            &format!("{floor}: lowest rate"),
            lowest(&settling),
            500.0,
            2500.0,
        );
        let end = after(&run, 1000.0);
        assert_between(&format!("{floor}: late rate"), lowest(end), 1700.0, 2400.0);
        assert_between(&format!("{floor}: late peak"), peak(end), 1900.0, 2500.0);
    }
}

#[test]
fn one_cut_per_feedback_delay_on_a_lagging_signal() {
    // The signal shows the load of 12 s ago. Capacity drops so that the ideal
    // rate goes from 1000 to 600: one or two cuts are right, ten are not.
    let constraint = threshold(
        "load",
        json!({ "name": "load" }),
        100.0,
        json!({ "smoother": { "type": "None" } }),
    );
    let config = adaptive(
        10.0,
        1000.0,
        900.0,
        json!([constraint]),
        json!({ "floor": null, "cooldown": { "feedback_delay": secs(15.0) } }),
    );
    let mut sim = Loop::new(config, 3.0, 30.0);
    let mut target = Lagged::new(1.0, 0.0, 12.0);
    let run = sim.run(300.0, |t, rate, dt| {
        let load = target.step(rate, dt) * if t < 60.0 { 1.0 } else { 1.0 / 0.6 };
        let mut m = window(rate, dt);
        m.external_signals.push(("load".into(), load));
        m
    });
    assert_between("lowest rate", lowest(after(&run, 60.0)), 400.0, 600.0);
    assert_between("late rate", lowest(after(&run, 200.0)), 450.0, 600.0);
    assert_between("late peak", peak(after(&run, 200.0)), 500.0, 640.0);
}

#[test]
fn threshold_is_enforced_exactly_as_configured() {
    // (metric, threshold, measured value, whether that violates it)
    let cases = [
        ("TimeoutFraction", 0.001, 0.008, true),
        ("TimeoutFraction", 0.10, 0.06, false),
        ("InFlightDropFraction", 0.5, 0.02, false),
        ("InFlightDropFraction", 0.005, 0.02, true),
        ("ErrorRate", 5.0, 4.0, false),
        ("ErrorRate", 5.0, 6.0, true),
    ];
    for (metric, limit, value, violates) in cases {
        let constraints = json!([threshold("x", json!(metric), limit, json!({}))]);
        let mut sim = Loop::new(
            adaptive(10.0, 10_000.0, 1000.0, constraints, json!({})),
            3.0,
            30.0,
        );
        sim.run(60.0, |_, rate, dt| {
            let mut m = window(100_000.0, dt);
            let n = m.total_requests as f64;
            match metric {
                "TimeoutFraction" => m.timeout_count = (n * value) as u64,
                "InFlightDropFraction" => m.in_flight_drops = (rate * dt * value).round() as u64,
                _ => m.error_rate = value / 100.0,
            }
            m
        });
        assert_eq!(
            sim.rate() < 1000.0,
            violates,
            "{metric} limit {limit} at {value}: rate went to {:.0}",
            sim.rate()
        );
        if !violates {
            assert!(sim.rate() > 1100.0, "{metric} at {value} must allow growth");
        }
    }
}

#[test]
fn mild_violation_is_not_tolerated_forever() {
    // 20% above the limit without a recent increase, below self_caused_cap.
    let constraints = json!([threshold(
        "latency",
        json!("LatencyP99"),
        100.0,
        json!({ "persistence": 2, "self_caused_cap": 1.5 })
    )]);
    let config = adaptive(10.0, 1000.0, 1000.0, constraints, json!({}));
    let mut sim = Loop::new(config, 3.0, 30.0);
    let run = sim.run(60.0, |_, rate, dt| with_p99(window(rate, dt), 120.0));
    assert_eq!(lowest(&run[..3]), 1000.0, "patience for a foreign spike");
    assert!(sim.rate() < 950.0, "rate stayed at {:.0}", sim.rate());
}

#[test]
fn catastrophic_backoff_is_fast_and_ignores_the_floor() {
    let mut sim = Loop::new(latency_limit(200.0, 5000.0, json!({})), 3.0, 200.0);
    // Healthy long enough to prove 5000 rps.
    sim.run(400.0, |_, rate, dt| with_p99(window(rate, dt), 20.0));
    assert_eq!(sim.rate(), 5000.0);
    let failing = |_, rate, dt| {
        let mut m = with_p99(window(rate, dt), 20.0);
        m.timeout_count = m.total_requests / 2;
        m.total_errors = m.timeout_count;
        m.error_rate = 0.5;
        m
    };
    let run = sim.run(3.0, failing);
    assert_eq!(run[0].1, 5000.0);
    assert_between("rate after one bad window", sim.rate(), 2000.0, 2600.0);
    let run = sim.run(60.0, failing);
    // Keeps falling while it lasts, and nothing pushes it back up.
    assert!(run.windows(2).all(|w| w[1].1 <= w[0].1), "{run:?}");
    assert!(sim.rate() < 400.0, "rate is still {:.0}", sim.rate());
}

#[test]
fn outage_is_survived_and_recovered_from() {
    let mut sim = Loop::new(latency_limit(200.0, 5000.0, json!({})), 3.0, 600.0);
    let mut target = Queue::new(5.0);
    target.timeout_s = 5.0;
    let capacity = |t| {
        if (600.0..660.0).contains(&t) {
            500.0
        } else {
            20_000.0
        }
    };
    let run = sim.run(1500.0, |t, rate, dt| target.step(rate, capacity(t), dt));
    let outage: Vec<_> = after(&run, 640.0)[..6].to_vec();
    assert!(peak(&outage) < 1000.0, "during the outage: {outage:?}");
    assert_between("final rate", sim.rate(), 4500.0, 5000.0);
}

// ---------------------------------------------------------------------------
// Increase policy
// ---------------------------------------------------------------------------

#[test]
fn additive_increase_is_linear_in_time() {
    for dt in [1.0, 3.0] {
        let extra = json!({ "increase": { "type": "Additive", "increment": 30.0 } });
        let config = adaptive(10.0, 100_000.0, 1000.0, json!([]), extra);
        let mut sim = Loop::new(config, dt, 10.0);
        sim.run(60.0, |_, rate, dt| window(rate, dt));
        // 20 policy ticks of 3 s. The first window is slowed by the ceiling ramp.
        assert_between("rate", sim.rate(), 1570.0, 1601.0);
    }
}

#[test]
fn growth_resumes_after_capacity_returns() {
    // Congestion avoidance must not crawl past an outdated failure rate.
    let mut sim = Loop::new(latency_limit(50.0, 10_000.0, json!({})), 3.0, 200.0);
    let mut target = Queue::new(5.0);
    let capacity = |t| if t < 400.0 { 1000.0 } else { 8000.0 };
    let run = sim.run(900.0, |t, rate, dt| target.step(rate, capacity(t), dt));
    assert!(peak(after(&run, 300.0)[..30].as_ref()) < 1100.0);
    assert!(sim.rate() > 5500.0, "only reached {:.0}", sim.rate());
}

#[test]
fn a_minimum_of_zero_is_not_a_trap() {
    let constraints = json!([threshold(
        "timeout",
        json!("TimeoutFraction"),
        0.01,
        json!({})
    )]);
    let mut sim = Loop::new(
        adaptive(0.0, 1000.0, 100.0, constraints, json!({})),
        1.0,
        60.0,
    );
    sim.run(600.0, |_, rate, dt| {
        let mut m = window(rate, dt);
        m.timeout_count = m.total_requests;
        m
    });
    assert_eq!(sim.rate(), 1.0, "probes at 1 rps");
    sim.run(600.0, |_, rate, dt| with_p99(window(rate, dt), 10.0));
    assert!(sim.rate() > 500.0, "stuck at {:.1}", sim.rate());
}

// ---------------------------------------------------------------------------
// Missing data
// ---------------------------------------------------------------------------

#[test]
fn a_hung_target_is_not_healthy() {
    for in_flight in [Some(500), None] {
        let mut sim = Loop::new(latency_limit(50.0, 10_000.0, json!({})), 1.0, 60.0);
        sim.run(60.0, |_, rate, dt| with_p99(window(rate, dt), 10.0));
        let before = sim.rate();
        assert!(before > 200.0);
        let run = sim.run(60.0, |_, _, dt| MetricsSummary {
            window_duration: Duration::from_secs_f64(dt),
            in_flight,
            ..Default::default()
        });
        assert_eq!(peak(&run), before, "never grows without completions");
        assert_eq!(run[8].1, before, "a short gap only holds the rate");
        assert!(sim.rate() < before / 4.0, "still at {:.0}", sim.rate());
        assert_eq!(sim.controller.last_binding(), Some("no-completions"));
        sim.run(180.0, |_, rate, dt| with_p99(window(rate, dt), 10.0));
        assert!(sim.rate() > before, "recovers: {} of {before}", sim.rate());
    }
}

#[test]
fn an_idle_window_holds_the_rate() {
    let mut sim = Loop::new(latency_limit(50.0, 1000.0, json!({})), 1.0, 60.0);
    sim.run(60.0, |_, rate, dt| with_p99(window(rate, dt), 10.0));
    let before = sim.rate();
    sim.run(60.0, |_, _, _| MetricsSummary {
        in_flight: Some(0),
        window_duration: Duration::from_secs(1),
        ..Default::default()
    });
    assert_eq!(sim.rate(), before);
}

#[test]
fn a_lost_signal_follows_on_missing() {
    let signal = |policy: &str| json!({ "name": "load", "on_missing": policy });
    let manual = json!({ "kp": 0.1, "ki": 0.02 });
    for policy in ["Ignore", "Hold", "Backoff"] {
        let constraints = [
            setpoint(signal(policy), 80.0, manual.clone()),
            threshold("t", signal(policy), 100.0, json!({})),
        ];
        for constraint in constraints {
            let config = adaptive(10.0, 10_000.0, 1000.0, json!([constraint]), json!({}));
            let mut sim = Loop::new(config, 1.0, 10.0);
            sim.run(10.0, |_, rate, dt| {
                let mut m = window(rate, dt);
                m.external_signals.push(("load".into(), 80.0));
                m
            });
            let before = sim.rate();
            // stale_after_ticks defaults to 3, i.e. 9 s.
            sim.run(9.0, |_, rate, dt| window(rate, dt));
            assert_eq!(sim.rate(), before, "{policy}: {constraint}");
            sim.run(60.0, |_, rate, dt| window(rate, dt));
            if policy == "Backoff" {
                assert!(sim.rate() < before / 4.0, "{constraint}: {}", sim.rate());
            } else {
                // Not even `Ignore` grows without any data at all.
                assert_eq!(sim.rate(), before, "{policy}: {constraint}");
            }
        }
    }
}

#[test]
fn ignoring_a_lost_signal_leaves_the_decision_to_the_others() {
    let constraints = json!([
        threshold("load", json!({ "name": "load" }), 100.0, json!({})),
        threshold("latency", json!("LatencyP99"), 100.0, json!({})),
    ]);
    let mut sim = Loop::new(
        adaptive(10.0, 1000.0, 100.0, constraints, json!({})),
        1.0,
        10.0,
    );
    sim.run(120.0, |_, rate, dt| with_p99(window(rate, dt), 10.0));
    assert_eq!(sim.rate(), 1000.0);
}

#[test]
fn throughput_that_is_not_measured_does_not_raise_the_rate() {
    let gains = json!({ "kp": 0.1, "ki": 0.02 });
    let constraints = json!([setpoint(json!("ThroughputRecv"), 100.0, gains)]);
    let mut sim = Loop::new(
        adaptive(10.0, 10_000.0, 100.0, constraints, json!({})),
        3.0,
        10.0,
    );
    sim.run(60.0, |_, rate, dt| window(rate, dt));
    assert_eq!(sim.rate(), 100.0);
}

#[test]
fn latency_counts_as_unbounded_when_the_tail_times_out() {
    // 5% of requests time out and have no recorded latency; the rest is fast.
    let constraints = json!([threshold("latency", json!("LatencyP99"), 100.0, json!({}))]);
    let mut sim = Loop::new(
        adaptive(10.0, 1000.0, 1000.0, constraints, json!({})),
        3.0,
        10.0,
    );
    sim.run(30.0, |_, rate, dt| {
        let mut m = with_p99(window(rate, dt), 5.0);
        m.timeout_count = m.total_requests / 20;
        m
    });
    assert!(sim.rate() < 500.0, "rate is {:.0}", sim.rate());
}

// ---------------------------------------------------------------------------
// Warmup
// ---------------------------------------------------------------------------

fn from_baseline(metric: &str) -> Value {
    json!([
        threshold("timeout", json!("TimeoutFraction"), 0.01, json!({})),
        {
            "type": "Threshold", "id": "latency", "metric": metric,
            "threshold_from_baseline": { "multiplier": 3.0 },
        },
    ])
}

#[test]
fn baseline_uses_the_metric_of_the_constraint() {
    // p99 is 40 ms and p50 20 ms at the warmup rate, so 3x is 120 and 60 ms.
    for (metric, limit) in [("LatencyP99", 120.0), ("LatencyP50", 60.0)] {
        let extra = json!({ "warmup": { "rps": 100.0, "duration": secs(9.0) } });
        let config = adaptive(10.0, 1000.0, 100.0, from_baseline(metric), extra);
        let mut sim = Loop::new(config, 1.0, 30.0);
        let run = sim.run(12.0, |_, rate, dt| with_p99(window(rate, dt), 40.0));
        assert_eq!(peak(&run[..9]), 100.0, "held during warmup");
        let info = sim.controller.controller_info();
        assert_eq!(info.params["constraints"][1]["state"]["limit"], limit);
    }
}

#[test]
fn warmup_ends_without_samples_and_stays_safe() {
    let extra = json!({ "warmup": { "rps": 100.0, "duration": secs(9.0) } });
    let config = adaptive(10.0, 1000.0, 100.0, from_baseline("LatencyP99"), extra);
    let mut sim = Loop::new(config, 3.0, 30.0);
    // Requests complete, but no latency is recorded.
    let run = sim.run(30.0, |_, rate, dt| window(rate, dt));
    assert_eq!(sim.controller.controller_info().params["phase"], "active");
    assert_eq!(peak(&run), 100.0, "no growth without a limit");
    // As soon as the baseline is known, control starts.
    sim.run(60.0, |_, rate, dt| with_p99(window(rate, dt), 40.0));
    assert!(sim.rate() > 200.0, "rate is {:.0}", sim.rate());
}

#[test]
fn timeouts_during_warmup_cut_the_rate() {
    let mut sim = Loop::new(latency_limit(50.0, 1000.0, json!({})), 1.0, 600.0);
    sim.run(6.0, |_, rate, dt| {
        let mut m = window(rate, dt);
        m.timeout_count = m.total_requests;
        m
    });
    assert_eq!(sim.controller.controller_info().params["phase"], "warmup");
    assert!(sim.rate() < 60.0, "rate is {:.0}", sim.rate());
}

// ---------------------------------------------------------------------------
// Setpoint (PID) constraints
// ---------------------------------------------------------------------------

#[test]
fn pid_settles_without_overshoot_over_gains_and_delays() {
    // Ideal rate is 1000. Gains for a process gain of 1 at a delay of 2-3 s.
    let gains = json!({ "kp": 0.2, "ki": 0.1 });
    for process_gain in [0.5, 1.0, 2.0] {
        for dead_s in [0.0, 1.0, 2.0] {
            for initial in [300.0, 2000.0] {
                let mut sim = Loop::new(tracking(gains.clone(), initial, json!({})), 1.0, 1.0);
                let mut target = Lagged::new(process_gain, 0.0, dead_s);
                let run = sim.run(300.0, |_, rate, dt| {
                    with_p99(window(rate, dt), target.step(rate, dt))
                });
                let case = format!("gain {process_gain}, delay {dead_s}, from {initial}");
                assert_between(
                    &format!("{case}: peak"),
                    peak(&run),
                    990.0,
                    initial.max(1200.0),
                );
                assert_between(
                    &format!("{case}: lowest"),
                    lowest(&run),
                    initial.min(800.0),
                    1000.1,
                );
                let settled = settled_at(&run, 1000.0, 0.05);
                assert!(settled <= 120.0, "{case}: settled at {settled} s");
            }
        }
    }
}

#[test]
fn pid_behaves_the_same_at_any_control_interval() {
    let gains = json!({ "kp": 0.3, "ki": 0.02 });
    let runs: Vec<Run> = [1.0, 3.0]
        .into_iter()
        .map(|dt| {
            let mut sim = Loop::new(tracking(gains.clone(), 400.0, json!({})), dt, 1.0);
            let mut target = Lagged::new(1.0, 10.0, 0.0);
            sim.run(300.0, |_, rate, dt| {
                with_p99(window(rate, dt), target.step(rate, dt))
            })
        })
        .collect();
    for t in (30..300).step_by(15) {
        let at = |run: &Run| after(run, t as f64)[0].1;
        let ratio = at(&runs[0]) / at(&runs[1]);
        assert_between(&format!("rate ratio at {t} s"), ratio, 0.88, 1.12);
    }
}

#[test]
fn aimd_behaves_the_same_at_any_control_interval() {
    let ends: Vec<(f64, f64)> = [1.0, 3.0]
        .into_iter()
        .map(|dt| {
            let mut sim = Loop::new(latency_limit(50.0, 10_000.0, json!({})), dt, 600.0);
            let mut target = Queue::new(5.0);
            let run = sim.run(900.0, |_, rate, dt| target.step(rate, 5000.0, dt));
            let reached = run.iter().find(|s| s.1 > 2500.0).expect("reaches 2500").0;
            let end = after(&run, 600.0);
            (
                reached,
                end.iter().map(|s| s.1).sum::<f64>() / end.len() as f64,
            )
        })
        .collect();
    assert_between("time ratio", ends[0].0 / ends[1].0, 0.9, 1.1);
    assert_between("mean rate ratio", ends[0].1 / ends[1].1, 0.92, 1.08);
}

#[test]
fn direction_of_an_external_signal_is_respected() {
    // Free capacity falls as the rate rises: 100 - rate / 20, ideal rate 1000.
    let metric = json!({ "name": "free", "direction": "LowerIsWorse" });
    for gains in [json!({ "kp": 0.2, "ki": 0.05 }), json!({})] {
        for initial in [300.0, 1500.0] {
            let c = setpoint(metric.clone(), 50.0, gains.clone());
            let mut sim = Loop::new(
                adaptive(1.0, 10_000.0, initial, json!([c]), json!({})),
                1.0,
                1.0,
            );
            let run = sim.run(400.0, |_, rate, dt| {
                let mut m = window(rate, dt);
                let free = (100.0 - rate / 20.0).max(0.0);
                m.external_signals.push(("free".into(), free));
                m
            });
            assert!(
                peak(&run) <= f64::max(1300.0, initial),
                "peak {}",
                peak(&run)
            );
            assert_between("final rate", sim.rate(), 950.0, 1050.0);
        }
    }
}

#[test]
fn a_signal_pushed_every_third_window_is_enough() {
    // The signal store keeps it current in between; here it is a plain gap.
    let c = setpoint(
        json!({ "name": "load" }),
        80.0,
        json!({ "kp": 0.2, "ki": 0.03 }),
    );
    let mut sim = Loop::new(
        adaptive(10.0, 10_000.0, 500.0, json!([c]), json!({})),
        1.0,
        1.0,
    );
    let mut i = 0;
    let run = sim.run(400.0, |_, rate, dt| {
        let mut m = window(rate, dt);
        if i % 3 == 0 {
            m.external_signals.push(("load".into(), rate / 12.5));
        }
        i += 1;
        m
    });
    assert!(peak(&run) < 1100.0, "peak {}", peak(&run));
    assert_between("final rate", sim.rate(), 950.0, 1050.0);
}

#[test]
fn pid_increases_obey_cooldown_and_growth_limits() {
    let mut pid = setpoint(json!("LatencyP99"), 100.0, json!({ "kp": 2.0, "ki": 1.0 }));
    pid["smoother"] = json!({ "type": "None" });
    let constraints = json!([
        threshold(
            "timeout",
            json!("TimeoutFraction"),
            0.02,
            json!({ "smoother": { "type": "None" } })
        ),
        pid,
    ]);
    let mut sim = Loop::new(
        adaptive(10.0, 10_000.0, 1000.0, constraints, json!({})),
        1.0,
        1.0,
    );
    let run = sim.run(60.0, |t, rate, dt| {
        let mut m = with_p99(window(rate, dt), 20.0);
        if t == 20.0 {
            m.timeout_count = m.total_requests / 10;
        }
        m
    });
    let growth = 1.10f64.powf(1.0 / 3.0) + 1e-9;
    assert!(run.windows(2).all(|w| w[1].1 <= w[0].1 * growth), "{run:?}");
    // Default cooldown is 2 ticks of 3 s. The cut itself takes 3 s at 1 s ticks.
    let low = run.iter().position(|s| s.0 >= 24.0).unwrap();
    assert!(run[low].1 < run[20].1 * 0.55, "cut to {:.0}", run[low].1);
    assert_eq!(run[low].1, run[low + 2].1, "no increase during cooldown");
    assert!(sim.rate() > run[low].1 * 1.5, "growth resumes");
}

#[test]
fn an_idle_pid_does_not_wind_up() {
    // Another constraint holds the rate for a long time while p99 is far below
    // the target. After release, p99 is still below target: no reason to drop.
    let mut pid = setpoint(json!("LatencyP99"), 100.0, json!({ "kp": 0.3, "ki": 0.02 }));
    pid["smoother"] = json!({ "type": "None" });
    let constraints = json!([
        threshold(
            "ext",
            json!({ "name": "s" }),
            1.0,
            json!({ "smoother": { "type": "None" } })
        ),
        pid,
    ]);
    let config = adaptive(10.0, 1e6, 10_000.0, constraints, json!({}));
    let mut sim = Loop::new(config, 1.0, 1.0);
    let mut feed = |secs, signal: f64, ms: f64| {
        sim.run(secs, move |_, rate, dt| {
            let mut m = with_p99(window(rate, dt), ms);
            m.external_signals.push(("s".into(), signal));
            m
        })
    };
    feed(200.0, 0.97, 20.0);
    let run = feed(60.0, 0.1, 90.0);
    // The proportional part answers the jump from 20 to 90 ms once: at most
    // kp * 0.7 = 0.21 in ln(rate).
    assert!(
        lowest(&run) > 10_000.0 * (-0.22f64).exp(),
        "{}",
        lowest(&run)
    );
    assert!(run.last().unwrap().1 > lowest(&run));
}

#[test]
fn noise_does_not_ratchet_an_overridden_loop() {
    // The growth limit clips every upward move of a noisy loop. A plain
    // velocity form loses those and keeps the downward ones, so the rate sinks
    // well below the setpoint. Compare the mean with the noise-free optimum.
    let gains = json!({ "kp": 0.8, "ki": 0.03 });
    let tight = json!({ "increase": { "type": "Multiplicative", "factor": 1.02 }, "floor": null });
    let mut sim = Loop::new(tracking(gains, 1000.0, tight), 1.0, 1.0);
    let mut noise = Noise(7);
    let mut target = Lagged::new(1.0, 3.0, 0.0);
    let run = sim.run(2000.0, |_, rate, dt| {
        let ms = target.step(rate, dt) * (1.0 + 0.05 * noise.next());
        with_p99(window(rate, dt), ms.max(1.0))
    });
    let late = after(&run, 500.0);
    let mean = late.iter().map(|s| s.1).sum::<f64>() / late.len() as f64;
    assert_between("mean rate", mean, 880.0, 1050.0);
}

#[test]
fn a_noisy_loop_that_is_not_selected_leaves_the_rate_alone() {
    // The threshold holds the rate; the PID is far below its target.
    let pid = setpoint(json!("LatencyP99"), 100.0, json!({ "kp": 0.5, "ki": 0.02 }));
    let constraints = json!([
        threshold("ext", json!({ "name": "s" }), 1.0, json!({})),
        pid
    ]);
    let config = adaptive(10.0, 1e6, 1000.0, constraints, json!({}));
    let mut sim = Loop::new(config, 1.0, 1.0);
    let mut noise = Noise(3);
    sim.run(2000.0, |_, rate, dt| {
        let mut m = with_p99(window(rate, dt), 50.0 * (1.0 + 0.1 * noise.next()));
        m.external_signals.push(("s".into(), 0.97));
        m
    });
    assert_between("rate", sim.rate(), 990.0, 1000.0);
}

// ---------------------------------------------------------------------------
// Autotuning
// ---------------------------------------------------------------------------

#[test]
fn autotuned_loop_settles_over_gains_lags_and_delays() {
    for dt in [1.0, 3.0] {
        for process_gain in [0.5, 1.0, 3.0] {
            for (lag_s, dead_s) in [(0.0, 0.0), (0.0, 2.0), (10.0, 0.0), (5.0, 15.0)] {
                let c = json!([setpoint(json!("LatencyP99"), 100.0, json!({}))]);
                let config = adaptive(10.0, 5000.0, 200.0, c, json!({}));
                let mut sim = Loop::new(config, dt, 1.0);
                let mut target = Lagged::new(process_gain, lag_s, dead_s);
                let run = sim.run(1200.0, |_, rate, dt| {
                    with_p99(window(rate, dt), target.step(rate, dt))
                });
                let case = format!("dt {dt}, gain {process_gain}, lag {lag_s}, dead {dead_s}");
                assert!(peak(&run) < 1700.0, "{case}: peak {:.0}", peak(&run));
                let settled = settled_at(&run, 1000.0, 0.05);
                // A dead time this much longer than the interval is a surprise
                // on the way up: the rate overshoots before control starts.
                let allowed = if dead_s > 10.0 { 800.0 } else { 300.0 };
                assert!(settled < allowed, "{case}: settled at {settled}");
                // Steps of the target, in both directions.
                for ms in [150.0, 80.0] {
                    let ideal = 1000.0 * (ms / 100.0f64).powf(1.0 / process_gain);
                    sim.controller
                        .apply_update("constraint.pid.set_target", &json!({ "target": ms }))
                        .unwrap();
                    let run = sim.run(600.0, |_, rate, dt| {
                        with_p99(window(rate, dt), target.step(rate, dt))
                    });
                    let end = after(&run, sim.time - 200.0);
                    assert_between(
                        &format!("{case}: at {ms} ms"),
                        lowest(end),
                        ideal * 0.93,
                        ideal * 1.05,
                    );
                    assert_between(
                        &format!("{case}: at {ms} ms"),
                        peak(end),
                        ideal * 0.95,
                        ideal * 1.07,
                    );
                }
            }
        }
    }
}

#[test]
fn autotuned_loop_tolerates_noise() {
    for seed in 0..10 {
        let c = json!([setpoint(json!("LatencyP99"), 100.0, json!({}))]);
        let mut sim = Loop::new(adaptive(10.0, 5000.0, 200.0, c, json!({})), 1.0, 1.0);
        let mut noise = Noise(seed);
        let mut target = Lagged::new(1.0, 5.0, 2.0);
        let run = sim.run(1500.0, |_, rate, dt| {
            let ms = target.step(rate, dt) * (1.0 + 0.05 * noise.next());
            with_p99(window(rate, dt), ms.max(1.0))
        });
        let late = after(&run, 700.0);
        let mean = late.iter().map(|s| s.1).sum::<f64>() / late.len() as f64;
        assert_between(&format!("seed {seed}: mean"), mean, 930.0, 1070.0);
        assert_between(&format!("seed {seed}: lowest"), lowest(late), 700.0, 1000.0);
        assert_between(&format!("seed {seed}: peak"), peak(late), 1000.0, 1350.0);
    }
}

#[test]
fn autotuned_setpoint_on_a_queue_is_safe() {
    // Strongly nonlinear: p99 = 5 / (1 - load), and an integrator beyond
    // capacity. The target of 50 ms is at 4500 of 5000 rps.
    for dt in [1.0, 3.0] {
        let c = json!([setpoint(json!("LatencyP99"), 50.0, json!({}))]);
        let mut sim = Loop::new(adaptive(10.0, 20_000.0, 500.0, c, json!({})), dt, 600.0);
        let mut target = Queue::new(5.0);
        let mut worst_ms: f64 = 0.0;
        let run = sim.run(1800.0, |t, rate, dt| {
            let m = target.step(rate, 5000.0, dt);
            if t > 900.0 {
                worst_ms = worst_ms.max(m.latency_p99_ns.unwrap() as f64 / 1e6);
            }
            m
        });
        assert!(peak(&run) < 5500.0, "dt {dt}: peak {:.0}", peak(&run));
        let late = after(&run, 1200.0);
        assert_between(&format!("dt {dt}: late rate"), lowest(late), 4200.0, 4600.0);
        assert_between(&format!("dt {dt}: late peak"), peak(late), 4400.0, 4800.0);
        assert!(worst_ms < 150.0, "dt {dt}: p99 reached {worst_ms:.0} ms");
    }
}

#[test]
fn failed_autotuning_falls_back_to_gains_that_work() {
    // Growth reaches 70% of the target only through noise-free drift that does
    // not depend on the rate, so the step test sees no response.
    let c = json!([setpoint(json!("LatencyP99"), 100.0, json!({}))]);
    let mut sim = Loop::new(adaptive(10.0, 1000.0, 100.0, c, json!({})), 1.0, 1.0);
    sim.run(200.0, |_, rate, dt| with_p99(window(rate, dt), 90.0));
    let info = sim.controller.controller_info();
    let state = &info.params["constraints"][0]["state"];
    assert_eq!(state["tuning"], 0.0, "{state}");
    assert!(state["ki"].as_f64().unwrap() > 0.0);
    // The target starts to respond: the loop must still settle.
    let mut target = Lagged::new(1.0, 0.0, 2.0);
    sim.controller
        .apply_update("set_max_rps", &json!({ "max_rps": 5000.0 }))
        .unwrap();
    let run = sim.run(1200.0, |_, rate, dt| {
        with_p99(window(rate, dt), target.step(rate, dt))
    });
    assert!(peak(&run) < 1200.0, "peak {:.0}", peak(&run));
    assert_between("final rate", sim.rate(), 940.0, 1050.0);
}

// ---------------------------------------------------------------------------
// Hold and runtime changes
// ---------------------------------------------------------------------------

#[test]
fn release_after_a_hold_continues_from_the_held_rate() {
    let gains = json!({ "kp": 0.3, "ki": 0.05 });
    for held in [300.0, 1500.0] {
        let mut sim = Loop::new(tracking(gains.clone(), 1000.0, json!({})), 1.0, 1.0);
        let mut target = Lagged::new(1.0, 0.0, 1.0);
        sim.run(100.0, |_, rate, dt| {
            with_p99(window(rate, dt), target.step(rate, dt))
        });
        // While held, the controller is not updated.
        sim.clock.advance(Duration::from_secs(100));
        target.step(held, 100.0);
        sim.controller.resume_from(held);
        assert_eq!(sim.rate(), held);
        let run = sim.run(200.0, |_, rate, dt| {
            with_p99(window(rate, dt), target.step(rate, dt))
        });
        assert_between("first step", run[1].1 / held, 0.9, 1.1);
        assert_between("final rate", sim.rate(), 960.0, 1040.0);
        assert_between("peak", peak(&run), 990.0, f64::max(held, 1150.0));
    }
}

#[test]
fn release_during_exploration_keeps_the_held_rate() {
    let c = json!([setpoint(json!("LatencyP99"), 100.0, json!({}))]);
    let mut sim = Loop::new(adaptive(10.0, 5000.0, 750.0, c, json!({})), 1.0, 1.0);
    let mut target = Lagged::new(1.0, 0.0, 0.0);
    // Until the middle of the step test.
    sim.run(18.0, |_, rate, dt| {
        with_p99(window(rate, dt), target.step(rate, dt))
    });
    let info = sim.controller.controller_info();
    assert_eq!(info.params["constraints"][0]["state"]["tuning"], 1.0);
    assert!(sim.rate() < 700.0, "stepped down: {}", sim.rate());
    sim.controller.resume_from(300.0);
    let run = sim.run(400.0, |_, rate, dt| {
        with_p99(window(rate, dt), target.step(rate, dt))
    });
    assert_between("first step", run[1].1, 290.0, 330.0);
    assert_between("final rate", sim.rate(), 950.0, 1050.0);
}

#[test]
fn control_actions_are_validated_and_take_effect() {
    let c = json!([
        threshold(
            "latency",
            json!("LatencyP99"),
            100.0,
            json!({ "smoother": { "type": "None" } })
        ),
        setpoint(json!({ "name": "s" }), 1.0, json!({ "kp": 0.1, "ki": 0.1 })),
    ]);
    let mut sim = Loop::new(adaptive(10.0, 1000.0, 1000.0, c, json!({})), 3.0, 1.0);
    let rejected = [
        ("set_min_rps", json!({ "min_rps": 20_000.0 })),
        ("set_min_rps", json!({ "min_rps": -1.0 })),
        ("set_max_rps", json!({ "max_rps": 5.0 })),
        ("set_max_rps", json!({ "max_rps": "many" })),
        ("set_max_rps", json!({})),
        (
            "constraint.latency.set_threshold",
            json!({ "threshold": 0.0 }),
        ),
        (
            "constraint.latency.set_gains",
            json!({ "kp": 1, "ki": 1, "kd": 0 }),
        ),
        ("constraint.pid.set_target", json!({ "target": -5.0 })),
        (
            "constraint.pid.set_gains",
            json!({ "kp": 1, "ki": 0, "kd": 0 }),
        ),
        ("constraint.nope.set_target", json!({ "target": 5.0 })),
        ("set_rate", json!({ "rps": 5.0 })),
    ];
    for (action, params) in rejected {
        let result = sim.controller.apply_update(action, &params);
        assert!(result.is_err(), "{action} {params} gave {result:?}");
    }
    let feed = |_: f64, rate: f64, dt: f64| {
        let mut m = with_p99(window(rate, dt), 50.0);
        m.external_signals.push(("s".into(), 0.5));
        m
    };
    sim.run(30.0, feed);
    assert_eq!(sim.rate(), 1000.0, "rejected actions changed nothing");

    let mut apply = |action: &str, params: Value| {
        sim.controller.apply_update(action, &params).unwrap();
        sim.run(30.0, feed);
        sim.rate()
    };
    assert_eq!(apply("set_max_rps", json!({ "max_rps": 800.0 })), 800.0);
    assert!(
        apply(
            "constraint.latency.set_threshold",
            json!({ "threshold": 40.0 })
        ) < 800.0
    );
    apply(
        "constraint.latency.set_threshold",
        json!({ "threshold": 400.0 }),
    );
    assert_eq!(apply("set_min_rps", json!({ "min_rps": 800.0 })), 800.0);
}
