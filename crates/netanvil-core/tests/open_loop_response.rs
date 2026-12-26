//! Responses of the adaptive controller to given metric traces.
//!
//! The traces do not depend on the rate, so these tests check direction and
//! steadiness. See closed_loop_control.rs for behaviour against simulated
//! targets.

#[path = "control_sim/recorder.rs"]
mod recorder;

use std::sync::Arc;
use std::time::Duration;

use netanvil_core::{Clock, ControlTiming, TestClock};
use netanvil_types::{LatencyPercentiles, MetricsSummary, RateConfig};
use recorder::build_rate_controller;
use serde_json::{json, Value};

/// Run the configuration over a trace of p99 values in milliseconds, one per
/// second, and return the rate after each.
fn replay(config: &Value, p99_ms: &[f64]) -> Vec<f64> {
    let config: RateConfig = serde_json::from_value(config.clone()).unwrap();
    let interval = Duration::from_secs(1);
    let clock = Arc::new(TestClock::new());
    let mut controller = build_rate_controller(
        &config,
        // A test this short opens the progressive ceiling at once.
        &ControlTiming {
            control_interval: interval,
            metrics_delay: Duration::ZERO,
            request_timeout: Duration::from_secs(30),
            test_duration: Duration::from_millis(2),
        },
        clock.now(),
        clock.clone(),
        None,
    )
    .unwrap();
    p99_ms
        .iter()
        .map(|ms| {
            clock.advance(interval);
            let summary = MetricsSummary {
                // The target answers whatever it is asked.
                total_requests: controller.current_rate() as u64,
                latency_of_all: LatencyPercentiles {
                    p50_ns: Some((ms * 0.5e6) as u64),
                    p90_ns: Some((ms * 0.9e6) as u64),
                    p99_ns: Some((ms * 1e6) as u64),
                },
                window_duration: interval,
                ..Default::default()
            };
            controller.update(&summary).target_rps
        })
        .collect()
}

fn trace(phases: &[(f64, usize)]) -> Vec<f64> {
    phases.iter().flat_map(|&(ms, n)| vec![ms; n]).collect()
}

fn around(ms: f64, amplitude: f64, n: usize) -> Vec<f64> {
    (0..n)
        .map(|i| ms + amplitude * (i as f64 * 0.7).sin())
        .collect()
}

/// Changes of direction between moves of more than `least`.
fn reversals(rates: &[f64], least: f64) -> usize {
    let changes: Vec<f64> = rates
        .windows(2)
        .map(|w| w[1] - w[0])
        .filter(|d| d.abs() > least)
        .collect();
    changes.windows(2).filter(|w| w[0] * w[1] < 0.0).count()
}

/// 5 s of warmup, then a limit of 3 times the baseline.
fn ramp() -> Value {
    json!({ "type": "Adaptive",
        "bounds": { "min_rps": 10.0, "max_rps": 50_000.0 },
        "warmup": { "rps": 100.0, "duration": "5s" },
        "constraints": [
            { "type": "Threshold", "id": "timeout", "metric": "TimeoutFraction", "threshold": 0.01 },
            { "type": "Threshold", "id": "latency", "metric": "LatencyP99", "persistence": 3,
              "threshold_from_baseline": { "multiplier": 3.0 } },
            { "type": "Threshold", "id": "error_rate", "metric": "ErrorRate", "threshold": 5.0 },
        ],
    })
}

fn pid(target: f64, gains: Value) -> Value {
    json!({ "type": "Setpoint", "id": "p99", "metric": "LatencyP99", "target": target,
            "gains": gains })
}

fn setpoints(constraints: Value) -> Value {
    json!({ "type": "Adaptive",
        "bounds": { "min_rps": 10.0, "max_rps": 50_000.0 },
        "initial_rps": 500.0,
        "constraints": constraints,
    })
}

#[test]
fn clean_ramp_is_monotonic() {
    let rates = replay(&ramp(), &trace(&[(5.0, 205)]));
    assert_eq!(rates[..4], [100.0; 4], "held during warmup");
    assert!(rates.windows(2).all(|w| w[1] >= w[0]), "{rates:?}");
    // 10% per 3 s for 200 s, less a few windows for the warmup to end.
    assert!(*rates.last().unwrap() > 40_000.0, "{rates:?}");
}

#[test]
fn spike_backs_off_and_recovers() {
    let rates = replay(&ramp(), &trace(&[(5.0, 105), (80.0, 20), (5.0, 100)]));
    let (before, during, end) = (rates[104], rates[124], rates[224]);
    assert!(before > 500.0, "{before}");
    assert!(during < before / 2.0, "{during} after {before}");
    assert!(end > during * 1.5, "{end} after {during}");
}

#[test]
fn growth_continues_below_the_limit() {
    let mut p99 = trace(&[(5.0, 35)]);
    p99.extend(around(11.0, 2.0, 200));
    let rates = replay(&ramp(), &p99);
    assert!(
        rates[234] > rates[34] * 1.5,
        "{} to {}",
        rates[34],
        rates[234]
    );
}

#[test]
fn setpoint_moves_the_rate_in_the_right_direction() {
    // (target, phases of p99)
    let cases: [(f64, &[f64]); 4] = [
        (100.0, &[150.0, 50.0]),
        (100.0, &[120.0, 80.0, 110.0, 90.0]),
        (20.0, &[25.0, 15.0, 22.0, 18.0]),
        (100.0, &[200.0, 50.0, 150.0, 70.0]),
    ];
    let other = json!({ "type": "Setpoint", "id": "errors", "metric": "ErrorRate", "target": 5.0,
                        "gains": { "kp": 0.3, "ki_per_s": 0.02 } });
    for (target, levels) in cases {
        let p99 = pid(target, json!({ "kp": 0.3, "ki_per_s": 0.03, "kd_s": 0.1 }));
        for constraints in [json!([p99]), json!([p99, other])] {
            let phases: Vec<_> = levels.iter().map(|&ms| (ms, 40)).collect();
            let rates = replay(&setpoints(constraints), &trace(&phases));
            for (i, &ms) in levels.iter().enumerate() {
                // The smoother needs a few windows to follow a new level.
                let (first, last) = (rates[i * 40 + 8], rates[i * 40 + 39]);
                assert!(
                    if ms > target {
                        last < first
                    } else {
                        last > first
                    },
                    "target {target}, p99 {ms}: {first:.1} to {last:.1}"
                );
            }
        }
    }
}

#[test]
fn small_noise_does_not_cause_large_oscillation() {
    let gains = json!({ "kp": 0.3, "ki_per_s": 0.03, "kd_s": 0.1 });
    let rates = replay(
        &setpoints(json!([pid(100.0, gains)])),
        &around(100.0, 5.0, 200),
    );
    // The input swings by 5% either way.
    assert!(
        rates.iter().all(|r| (485.0..515.0).contains(r)),
        "{rates:?}"
    );
    let n = reversals(&rates, 5.0);
    assert!(n <= 30, "{n} reversals of 1% or more, the input has 44");
}

#[test]
fn autotuning_on_a_foreign_trace_stays_reasonable() {
    // The rise is not caused by the rate.
    let rates = replay(
        &setpoints(json!([pid(100.0, json!({}))])),
        &trace(&[(80.0, 30), (120.0, 60), (100.0, 100)]),
    );
    assert!(rates.iter().any(|r| *r != rates[0]));
    let (low, high) = rates
        .iter()
        .fold((f64::MAX, 0.0f64), |(l, h), r| (l.min(*r), h.max(*r)));
    assert!(high / low < 5.0, "from {low} to {high}");
}
