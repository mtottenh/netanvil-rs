//! Simulated targets and a control loop on a `TestClock`, shared by the
//! closed-loop tests.

#![allow(dead_code)] // each test binary uses a part

pub mod queue;
pub mod recorder;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use netanvil_core::{Clock, ControlTiming, TestClock};
use netanvil_types::parse::format_duration;
use netanvil_types::{LatencyPercentiles, MetricsSummary, RateConfig, RateController};
use recorder::build_rate_controller;
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Simulated targets
// ---------------------------------------------------------------------------

/// Deterministic noise, roughly Gaussian with unit variance.
pub struct Noise(pub u64);

impl Noise {
    pub fn uniform(&mut self) -> f64 {
        // SplitMix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn next(&mut self) -> f64 {
        (0..12).map(|_| self.uniform()).sum::<f64>() - 6.0
    }
}

pub fn window(rate: f64, dt: f64) -> MetricsSummary {
    MetricsSummary {
        total_requests: (rate * dt).round().max(1.0) as u64,
        request_rate: rate,
        window_duration: Duration::from_secs_f64(dt),
        in_flight: Some(1),
        ..Default::default()
    }
}

pub fn with_p99(mut m: MetricsSummary, ms: f64) -> MetricsSummary {
    m.latency_p50_ns = Some((ms * 0.5e6) as u64);
    m.latency_p90_ns = Some((ms * 0.9e6) as u64);
    m.latency_p99_ns = Some((ms * 1e6) as u64);
    m.latency_of_all = LatencyPercentiles {
        p50_ns: m.latency_p50_ns,
        p90_ns: m.latency_p90_ns,
        p99_ns: m.latency_p99_ns,
    };
    m
}

/// Open-loop fluid queue: latency rises towards capacity and grows without
/// bound beyond it. Requests waiting longer than the timeout are abandoned.
pub struct Queue {
    pub base_ms: f64,
    pub queued: f64,
    pub timeout_s: f64,
}

impl Queue {
    pub fn new(base_ms: f64) -> Self {
        Self {
            base_ms,
            queued: 0.0,
            timeout_s: 30.0,
        }
    }

    pub fn step(&mut self, rate: f64, capacity: f64, dt: f64) -> MetricsSummary {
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
                unanswered_count: timeouts as u64,
                error_rate: Some(timeouts / done.max(1.0)),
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
pub struct Lagged {
    pub gain: f64,
    pub lag_s: f64,
    pub dead_s: f64,
    pub time: f64,
    pub history: VecDeque<(f64, f64)>,
    pub value: Option<f64>,
}

impl Lagged {
    pub fn new(gain: f64, lag_s: f64, dead_s: f64) -> Self {
        Self {
            gain,
            lag_s,
            dead_s,
            time: 0.0,
            history: VecDeque::new(),
            value: None,
        }
    }

    pub fn step(&mut self, rate: f64, dt: f64) -> f64 {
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

pub struct Loop {
    pub controller: Box<dyn RateController>,
    pub clock: Arc<TestClock>,
    pub dt: f64,
    pub time: f64,
}

/// End time of a window, and the rate applied during it.
pub type Run = Vec<(f64, f64)>;

impl Loop {
    pub fn new(config: Value, dt: f64, test_secs: f64) -> Self {
        Self::with_metrics_delay(config, dt, test_secs, 0.0)
    }

    pub fn with_metrics_delay(config: Value, dt: f64, test_secs: f64, delay: f64) -> Self {
        Self::with_delays(config, dt, test_secs, delay, 30.0)
    }

    pub fn with_timeout(config: Value, dt: f64, test_secs: f64, timeout: f64) -> Self {
        Self::with_delays(config, dt, test_secs, 0.0, timeout)
    }

    fn with_delays(config: Value, dt: f64, test_secs: f64, delay: f64, timeout: f64) -> Self {
        let config: RateConfig = serde_json::from_value(config).expect("config");
        let clock = Arc::new(TestClock::new());
        let controller = build_rate_controller(
            &config,
            &ControlTiming {
                control_interval: Duration::from_secs_f64(dt),
                metrics_delay: Duration::from_secs_f64(delay),
                request_timeout: Duration::from_secs_f64(timeout),
                test_duration: Duration::from_secs_f64(test_secs),
            },
            clock.now(),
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

    pub fn rate(&self) -> f64 {
        self.controller.current_rate()
    }

    /// Run for `secs`. `target` gets (time, rate, dt) of each window.
    pub fn run(
        &mut self,
        secs: f64,
        mut target: impl FnMut(f64, f64, f64) -> MetricsSummary,
    ) -> Run {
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

impl Loop {
    /// One window on `queue`, with a command after `part` of it. The command
    /// returns the rate from then on. The capacity is one before the command and
    /// another after it.
    pub fn run_with_command(
        &mut self,
        part: f64,
        queue: &mut Queue,
        capacity: [f64; 2],
        command: impl FnOnce(&mut Self) -> f64,
    ) {
        let (before, after) = (part * self.dt, (1.0 - part) * self.dt);
        let old = queue.step(self.rate(), capacity[0], before);
        self.clock.advance(Duration::from_secs_f64(before));
        let rate = command(self);
        let new = queue.step(rate, capacity[1], after);
        self.clock.advance(Duration::from_secs_f64(after));
        self.time += self.dt;
        let slowest = old.latency_p99_ns.max(new.latency_p99_ns).unwrap();
        let total = old.total_requests + new.total_requests;
        let summary = MetricsSummary {
            total_requests: total,
            unanswered_count: old.unanswered_count + new.unanswered_count,
            request_rate: total as f64 / self.dt,
            window_duration: Duration::from_secs_f64(self.dt),
            in_flight: new.in_flight,
            ..Default::default()
        };
        self.controller
            .update(&with_p99(summary, slowest as f64 / 1e6));
    }
}

pub fn peak(run: &[(f64, f64)]) -> f64 {
    run.iter().map(|s| s.1).fold(0.0, f64::max)
}

pub fn lowest(run: &[(f64, f64)]) -> f64 {
    run.iter().map(|s| s.1).fold(f64::MAX, f64::min)
}

pub fn after(run: &Run, time: f64) -> &[(f64, f64)] {
    &run[run.partition_point(|s| s.0 <= time)..]
}

/// Time after which the rate stays within `band` (relative) of `ideal`.
pub fn settled_at(run: &Run, ideal: f64, band: f64) -> f64 {
    run.iter()
        .rposition(|s| (s.1 / ideal - 1.0).abs() > band)
        .map_or(0.0, |i| run.get(i + 1).map_or(f64::INFINITY, |s| s.0))
}

pub fn assert_between(what: &str, value: f64, low: f64, high: f64) {
    assert!(
        (low..=high).contains(&value),
        "{what} is {value:.1}, expected {low:.1} to {high:.1}"
    );
}

// ---------------------------------------------------------------------------
// Configurations
// ---------------------------------------------------------------------------

pub fn secs(s: f64) -> Value {
    format_duration(Duration::from_secs_f64(s)).into()
}

/// `Adaptive` configuration with `extra` fields merged in.
pub fn adaptive(min: f64, max: f64, initial: f64, constraints: Value, extra: Value) -> Value {
    let mut body = json!({
        "type": "Adaptive",
        "bounds": { "min_rps": min, "max_rps": max },
        "initial_rps": initial,
        "constraints": constraints,
    });
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    body
}

pub fn threshold(id: &str, metric: Value, limit: f64, extra: Value) -> Value {
    let mut c = json!({ "type": "Threshold", "id": id, "metric": metric, "threshold": limit });
    for (key, value) in extra.as_object().unwrap() {
        c[key] = value.clone();
    }
    c
}

pub fn setpoint(metric: Value, target: f64, gains: Value) -> Value {
    json!({
        "type": "Setpoint", "id": "pid", "metric": metric, "target": target, "gains": gains,
    })
}

/// What `--rate-mode adaptive --latency-limit <ms>` builds.
pub fn latency_limit(limit_ms: f64, max: f64, extra: Value) -> Value {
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
    config.as_object_mut().unwrap().remove("initial_rps");
    config
}

/// What the command line builds for this limit or setpoint.
pub fn by_default(constraint: Value) -> Value {
    let catastrophic = |id, metric| threshold(id, json!(metric), 0.01, json!({}));
    let constraints = json!([
        catastrophic("timeout", "TimeoutFraction"),
        catastrophic("inflight", "InFlightDropFraction"),
        constraint,
        threshold("error_rate", json!("ErrorRate"), 5.0, json!({})),
    ]);
    let warmup = json!({ "warmup": { "rps": 100.0, "duration": secs(10.0) } });
    let mut config = adaptive(10.0, 10_000.0, 100.0, constraints, warmup);
    config.as_object_mut().unwrap().remove("initial_rps");
    config
}

pub const NO_FLOOR: &str = "no floor";

pub fn floor_setting(name: &str) -> Value {
    if name == NO_FLOOR {
        json!({ "floor": null })
    } else {
        json!({})
    }
}

/// Setpoint of p99 = 100 ms with the given gains and no smoothing.
pub fn tracking(gains: Value, initial: f64, extra: Value) -> Value {
    let mut c = setpoint(json!("LatencyP99"), 100.0, gains);
    c["smoother"] = json!({ "type": "None" });
    adaptive(1.0, 100_000.0, initial, json!([c]), extra)
}
