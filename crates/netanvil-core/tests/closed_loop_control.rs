//! Closed-loop behaviour of the adaptive controller against simulated targets.
//!
//! Everything runs on a `TestClock` with fixed seeds, so the tests are
//! deterministic and take no real time. The controllers are built from
//! configuration with `build_rate_controller`, the way the engine does it.

mod control_sim;

use std::time::Duration;

use control_sim::*;
use netanvil_core::AggregateMetrics;
use netanvil_metrics::HdrMetricsCollector;
use netanvil_types::{
    ClientError, ExecutionError, ExecutionResult, MetricsCollector, MetricsSummary, TimingBreakdown,
};
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};
use serde_json::{json, Value};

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
                _ => m.error_rate = Some(value / 100.0),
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
        m.unanswered_count = m.timeout_count;
        m.total_errors = m.timeout_count;
        m.error_rate = Some(0.5);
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
        m.unanswered_count = m.timeout_count;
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
    let manual = json!({ "kp": 0.1, "ki_per_s": 0.02 });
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
    let rate_with = |signal: Value| {
        let constraints = json!([
            threshold("load", signal, 100.0, json!({})),
            threshold("latency", json!("LatencyP99"), 100.0, json!({})),
        ]);
        let mut sim = Loop::new(
            adaptive(10.0, 1000.0, 100.0, constraints, json!({})),
            1.0,
            10.0,
        );
        sim.run(120.0, |_, rate, dt| with_p99(window(rate, dt), 10.0));
        sim.rate()
    };
    // Only on request: a limit that nobody checks any more is not kept.
    let ignored = json!({ "name": "load", "on_missing": "Ignore" });
    assert_eq!(rate_with(ignored), 1000.0);
    assert_eq!(rate_with(json!({ "name": "load" })), 100.0);
}

#[test]
fn throughput_that_is_not_measured_does_not_raise_the_rate() {
    let gains = json!({ "kp": 0.1, "ki_per_s": 0.02 });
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
        m.unanswered_count = m.timeout_count;
        m
    });
    assert!(sim.rate() < 500.0, "rate is {:.0}", sim.rate());
}

/// What the metrics pipeline makes of `n` requests. Of these, `failing` end like
/// `failure`, and all others take 10 ms.
fn measure(n: u64, failing: u64, failure: &ExecutionResult, dt: f64) -> MetricsSummary {
    let collector = HdrMetricsCollector::new(400, vec![], false);
    let mut success = failure.clone();
    success.status = Some(200);
    success.error = None;
    success.timing.total = Duration::from_millis(10);
    (0..failing).for_each(|_| collector.record(failure));
    (failing..n).for_each(|_| collector.record(&success));
    let mut window = AggregateMetrics::new();
    window.merge(&collector.snapshot());
    MetricsSummary {
        request_rate: n as f64 / dt,
        window_duration: Duration::from_secs_f64(dt),
        ..window.to_summary()
    }
}

fn failure(took_ms: u64, status: Option<u16>, error: Option<ExecutionError>) -> ExecutionResult {
    let now = std::time::Instant::now();
    ExecutionResult {
        request_id: 0,
        intended_time: now,
        sent_time: now,
        actual_time: now,
        dispatch_time: now,
        timing: TimingBreakdown {
            total: Duration::from_millis(took_ms),
            ..Default::default()
        },
        status,
        bytes_sent: 0,
        bytes_received: 0,
        response_size: 0,
        error,
        response_headers: None,
        response_body: None,
    }
}

/// Whether some of them are acceptable is up to an error rate constraint.
#[test]
fn requests_that_did_not_wait_do_not_make_the_target_look_slow() {
    let refused = failure(0, None, Some(ExecutionError::Connect("refused".into())));
    let invalid = ClientError::InvalidRequest("no host".into());
    let invalid = failure(0, None, Some(invalid.into()));
    for failure in [&refused, &invalid] {
        let constraints = json!([threshold("latency", json!("LatencyP99"), 100.0, json!({}))]);
        let config = adaptive(10.0, 1000.0, 1000.0, constraints, json!({}));
        let mut sim = Loop::new(config, 3.0, 120.0);
        let run = sim.run(120.0, |_, rate, dt| {
            let n = (rate * dt).round() as u64;
            measure(n, n / 5, failure, dt)
        });
        assert_eq!(lowest(&run), 1000.0, "{:?}", failure.error);
    }
}

#[test]
fn a_target_that_stops_answering_does_not_look_fast() {
    let refused = failure(0, None, Some(ExecutionError::Connect("refused".into())));
    let timed_out = failure(30_000, None, Some(ExecutionError::Timeout));
    let reset = failure(1, None, Some(ExecutionError::Protocol("reset".into())));
    let overloaded = failure(1, Some(503), None);
    let exhausted = ClientError::PoolExhausted { limit: 5 };
    let no_connection = failure(5_000, None, Some(exhausted.into()));
    let after = Duration::from_secs(1);
    let given_up = failure(1_000, None, Some(ClientError::GaveUp { after }.into()));
    for (what, failure, fraction) in [
        ("all refused", &refused, 1.0),
        ("some timed out", &timed_out, 0.2),
        ("all timed out", &timed_out, 1.0),
        ("some reset", &reset, 0.2),
        ("some without a connection", &no_connection, 0.2),
        ("all without a connection", &no_connection, 1.0),
        ("some given up", &given_up, 0.2),
        ("most refused", &refused, 0.8),
        ("most answered with an error", &overloaded, 0.8),
        ("all answered with an error", &overloaded, 1.0),
    ] {
        // Nothing but the latency is limited.
        let constraints = json!([threshold("latency", json!("LatencyP99"), 100.0, json!({}))]);
        let config = adaptive(10.0, 1000.0, 1000.0, constraints, json!({}));
        let mut sim = Loop::new(config, 3.0, 300.0);
        let fails = |t: f64| (60.0..120.0).contains(&t);
        let run = sim.run(300.0, |t, rate, dt| {
            let n = (rate * dt).round();
            let failing = if fails(t) { n * fraction } else { 0.0 };
            measure(n as u64, failing as u64, failure, dt)
        });
        assert_eq!(lowest(&run[..20]), 1000.0, "{what}: fast before");
        let outage = &run[20..40];
        assert!(outage[5].1 < 500.0, "{what}: {outage:?}");
        assert!(outage[19].1 < 100.0, "{what}: {outage:?}");
        assert!(sim.rate() > 500.0, "{what}: recovered to {}", sim.rate());
    }
}

/// A target that answers fast and loses what is too much, as many UDP servers do.
/// A lost request keeps its socket until another one needs it, and only then the
/// client knows about it. So nothing is wrong at first, however much gets lost.
#[test]
fn lost_requests_that_give_up_their_sockets_keep_the_load_near_the_capacity() {
    const CAPACITY: f64 = 1000.0;
    const SOCKETS: f64 = 600.0;
    let after = Duration::from_secs(1);
    let given_up = failure(1_000, None, Some(ClientError::GaveUp { after }.into()));
    for dt in [1.0, 3.0] {
        let constraints = json!([threshold("latency", json!("LatencyP99"), 100.0, json!({}))]);
        let config = adaptive(10.0, 10_000.0, 500.0, constraints, json!({}));
        let mut sim = Loop::new(config, dt, 600.0);
        let mut stuck = 0.0;
        let run = sim.run(600.0, |_, rate, dt| {
            let sent = rate * dt;
            let answered = sent.min(CAPACITY * dt);
            stuck += sent - answered;
            let giving_up = (stuck - SOCKETS).max(0.0);
            stuck -= giving_up;
            let ended = (answered + giving_up).round() as u64;
            measure(ended, giving_up.round() as u64, &given_up, dt)
        });
        let late = &run[run.len() / 2..];
        let late = late.iter().map(|s| s.1).sum::<f64>() / late.len() as f64;
        assert_between("peak", peak(&run), CAPACITY, 1.3 * CAPACITY);
        assert_between("mean", late, 0.75 * CAPACITY, CAPACITY);
    }
}

/// At a low rate, more than half of a window can fail by chance. That is not
/// enough to conclude that most requests do.
#[test]
fn an_unlucky_window_is_not_an_outage() {
    let refused = failure(0, None, Some(ExecutionError::Connect("refused".into())));
    for seed in 0..20 {
        let mut rng = SmallRng::seed_from_u64(seed);
        let constraints = json!([threshold("latency", json!("LatencyP99"), 100.0, json!({}))]);
        let mut sim = Loop::new(adaptive(1.0, 10.0, 5.0, constraints, json!({})), 3.0, 600.0);
        let run = sim.run(600.0, |t, rate, dt| {
            let n = (rate * dt).round() as u64;
            let chance = if t < 540.0 { 0.4 } else { 1.0 };
            let failing = (0..n).filter(|_| rng.gen_bool(chance)).count();
            measure(n, failing as u64, &refused, dt)
        });
        assert_eq!(lowest(&run[..180]), 5.0, "seed {seed}: {run:?}");
        // A real outage is noticed after three windows, like at any rate.
        assert!(run[182].1 < 10.0, "seed {seed}: {:?}", &run[178..]);
    }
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
        m.unanswered_count = m.timeout_count;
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
    let gains = json!({ "kp": 0.2, "ki_per_s": 0.1 });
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
    let gains = json!({ "kp": 0.3, "ki_per_s": 0.02 });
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
    for gains in [json!({ "kp": 0.2, "ki_per_s": 0.05 }), json!({})] {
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
        json!({ "kp": 0.2, "ki_per_s": 0.03 }),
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
    let mut pid = setpoint(
        json!("LatencyP99"),
        100.0,
        json!({ "kp": 2.0, "ki_per_s": 1.0 }),
    );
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
            m.unanswered_count = m.timeout_count;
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
    let mut pid = setpoint(
        json!("LatencyP99"),
        100.0,
        json!({ "kp": 0.3, "ki_per_s": 0.02 }),
    );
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
    let gains = json!({ "kp": 0.8, "ki_per_s": 0.03 });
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
    let pid = setpoint(
        json!("LatencyP99"),
        100.0,
        json!({ "kp": 0.5, "ki_per_s": 0.02 }),
    );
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
                assert!(settled < 310.0, "{case}: settled at {settled}");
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
    // The metric reaches 90% of the target through drift that does not depend on
    // the rate, so the step test sees no response.
    let c = json!([setpoint(json!("LatencyP99"), 100.0, json!({}))]);
    let mut sim = Loop::new(adaptive(10.0, 1000.0, 100.0, c, json!({})), 1.0, 1.0);
    sim.run(200.0, |t, rate, dt| {
        with_p99(window(rate, dt), 90.0 * (t / 60.0).min(1.0))
    });
    let info = sim.controller.controller_info();
    let state = &info.params["constraints"][0]["state"];
    assert_eq!(state["tuning"], 0.0, "{state}");
    assert!(state["ki_per_s"].as_f64().unwrap() > 0.0);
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
    let gains = json!({ "kp": 0.3, "ki_per_s": 0.05 });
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
    while sim.time < 100.0 {
        let before = sim.rate();
        sim.run(1.0, |_, rate, dt| {
            with_p99(window(rate, dt), target.step(rate, dt))
        });
        if sim.rate() < before * 0.95 {
            break;
        }
    }
    let info = sim.controller.controller_info();
    assert_eq!(info.params["constraints"][0]["state"]["tuning"], 1.0);
    assert_between("rate after the step", sim.rate(), 750.0, 900.0);
    sim.controller.resume_from(300.0);
    let run = sim.run(400.0, |_, rate, dt| {
        with_p99(window(rate, dt), target.step(rate, dt))
    });
    assert_between("first step", run[1].1, 290.0, 330.0);
    assert_between("final rate", sim.rate(), 950.0, 1050.0);
}

const PARTS: [f64; 3] = [0.1, 0.5, 0.9];
const INTERVALS: [f64; 3] = [1.0, 3.0, 30.0];

/// A limit of 100 ms on p99, or p99 kept at 100 ms, from 1000 rps on.
fn limited(kind: &str) -> Value {
    let c = match kind {
        "threshold" => threshold("latency", json!("LatencyP99"), 100.0, json!({})),
        _ => setpoint(
            json!("LatencyP99"),
            100.0,
            json!({ "kp": 0.3, "ki_per_s": 0.05 }),
        ),
    };
    adaptive(10.0, 5000.0, 1000.0, json!([c]), json!({}))
}

fn set_max(sim: &mut Loop, max: f64) -> f64 {
    let params = json!({ "max_rps": max });
    sim.controller.apply_update("set_max_rps", &params).unwrap();
    sim.rate()
}

fn hold_and_release(sim: &mut Loop, rate: f64) -> f64 {
    sim.controller.pause(rate);
    sim.controller.resume_from(rate);
    sim.rate()
}

type Command = fn(&mut Loop, f64) -> f64;
const COMMANDS: [(&str, Command); 2] = [("max", set_max), ("hold", hold_and_release)];

#[test]
fn a_rate_lowered_by_command_is_not_judged_by_the_requests_before() {
    for kind in ["threshold", "setpoint"] {
        for (name, command) in COMMANDS {
            for (dt, part) in INTERVALS.iter().flat_map(|dt| PARTS.map(|p| (*dt, p))) {
                let case = format!("{kind}, {name}, {part} of {dt} s");
                let mut sim = Loop::new(limited(kind), dt, 100.0 * dt);
                let mut queue = Queue::new(5.0);
                sim.run_with_command(part, &mut queue, [500.0; 2], |sim| command(sim, 200.0));
                assert_eq!(sim.rate(), 200.0, "{case}");
                let run = sim.run(8.0 * dt, |_, rate, dt| queue.step(rate, 500.0, dt));
                assert_eq!(lowest(&run), 200.0, "{case}: {run:?}");
            }
        }
    }
}

/// Everything above 50 rps takes `ms`.
fn overloaded(rate: f64, dt: f64, ms: f64) -> MetricsSummary {
    with_p99(window(rate, dt), if rate > 50.0 { ms } else { 10.0 })
}

/// For how many windows the rate stays where it is.
fn windows_until_lower(sim: &mut Loop, ms: f64) -> usize {
    let rate = sim.rate();
    let dt = sim.dt;
    for windows in 1..=20 {
        sim.run(dt, |_, rate, dt| overloaded(rate, dt, ms));
        if sim.rate() < rate {
            return windows;
        }
    }
    panic!("still at {rate:.0}");
}

#[test]
fn an_overload_that_goes_on_after_a_command_is_cut_as_soon_as_after_a_cut() {
    for (dt, ms) in INTERVALS
        .iter()
        .flat_map(|dt| [(*dt, 150.0), (*dt, 1000.0)])
    {
        let mut sim = Loop::new(limited("threshold"), dt, 100.0 * dt);
        windows_until_lower(&mut sim, ms);
        // A cut can take several windows. The wait starts with the last one.
        let mut after_a_cut = 1;
        while after_a_cut == 1 {
            after_a_cut = windows_until_lower(&mut sim, ms);
        }
        for kind in ["threshold", "setpoint"] {
            for (name, command) in COMMANDS {
                for part in PARTS {
                    let case = format!("{kind}, {name}, {ms} ms, {part} of {dt} s");
                    let mut sim = Loop::new(limited(kind), dt, 100.0 * dt);
                    let before = Duration::from_secs_f64(part * dt);
                    sim.clock.advance(before);
                    let rate = command(&mut sim, 200.0);
                    sim.clock.advance(Duration::from_secs_f64(dt) - before);
                    sim.controller.update(&overloaded(rate, dt, ms));
                    assert_eq!(sim.rate(), 200.0, "{case}: too early");
                    let windows = windows_until_lower(&mut sim, ms);
                    // The rest of the window with the command may count or not.
                    assert!(
                        (after_a_cut - 1..=after_a_cut).contains(&windows),
                        "{case}: {windows} windows, {after_a_cut} after a cut"
                    );
                }
            }
        }
    }
}

/// The wait for the old requests must not cover up what happens to the new ones,
/// however slow those get.
#[test]
fn a_target_that_collapses_after_a_command_gets_a_cut() {
    for kind in ["threshold", "setpoint"] {
        for (name, command) in COMMANDS {
            for (dt, part) in INTERVALS.iter().flat_map(|dt| PARTS.map(|p| (*dt, p))) {
                for healthy in [0, 1, 2, 4, 8] {
                    let case = format!("{kind}, {name}, {part} of {dt} s, {healthy} windows");
                    let mut sim = Loop::new(limited(kind), dt, 100.0 * dt);
                    set_max(&mut sim, 400.0);
                    let mut queue = Queue::new(5.0);
                    sim.run_with_command(part, &mut queue, [500.0; 2], |sim| command(sim, 200.0));
                    let healthy = f64::from(healthy) * dt;
                    sim.run(healthy, |_, rate, dt| queue.step(rate, 500.0, dt));
                    let rate = sim.rate();
                    assert!(rate >= 200.0, "{case}: {rate:.0} before the collapse");
                    // As after a cut. A setpoint relies on several short windows.
                    let windows = match (kind, dt) {
                        ("setpoint", 1.0) => 4.0,
                        _ => 2.0,
                    };
                    let run = sim.run(windows * dt, |_, rate, dt| queue.step(rate, 10.0, dt));
                    assert!(sim.rate() < rate, "{case}: {run:?}");
                }
            }
        }
    }
}

/// For how many windows the rate stays, when only `capacity` is left.
fn windows_until_cut(sim: &mut Loop, queue: &mut Queue, capacity: f64) -> usize {
    let (rate, dt) = (sim.rate(), sim.dt);
    let cut = (1..=60).find(|_| {
        sim.run(dt, |_, rate, dt| queue.step(rate, capacity, dt));
        sim.rate() < rate
    });
    cut.expect("a cut")
}

/// People lower the rate at the very moment at which the target gets into
/// trouble. So the first window after the command looks bad already.
#[test]
fn a_target_that_collapses_during_a_command_gets_a_cut() {
    for kind in ["threshold", "setpoint"] {
        for (name, command) in COMMANDS {
            for (dt, part) in INTERVALS.iter().flat_map(|dt| PARTS.map(|p| (*dt, p))) {
                for (capacity, timeout_s) in [(50.0, 300.0), (10.0, 30.0), (0.001, 30.0)] {
                    let case = format!("{kind}, {name}, {part} of {dt} s, {capacity} left");
                    let mut sim = Loop::new(limited(kind), dt, 100.0 * dt);
                    set_max(&mut sim, 380.0);
                    let mut queue = Queue::new(5.0);
                    queue.timeout_s = timeout_s;
                    sim.run(5.0 * dt, |_, rate, dt| queue.step(rate, 500.0, dt));
                    let after = [500.0, capacity];
                    sim.run_with_command(part, &mut queue, after, |sim| command(sim, 200.0));
                    assert_eq!(sim.rate(), 200.0, "{case}: too early");
                    let windows = windows_until_cut(&mut sim, &mut queue, capacity);
                    assert!(windows <= 2, "{case}: {windows} windows");
                }
            }
        }
    }
}

/// A window of a queue with room for 300 requests. All others fail at once: they
/// are not sent, as at an in-flight limit, or the target rejects them.
fn step_with_little_room(
    queue: &mut Queue,
    rejects: bool,
    rate: f64,
    capacity: f64,
    dt: f64,
) -> MetricsSummary {
    queue.timeout_s = 300.0 / capacity;
    let mut summary = queue.step(rate, capacity, dt);
    let excess = std::mem::take(&mut summary.unanswered_count);
    summary.timeout_count = 0;
    if !rejects {
        summary.total_requests -= excess;
        summary.total_errors = 0;
        summary.in_flight_drops = excess;
    }
    let total = summary.total_requests.max(1) as f64;
    summary.error_rate = Some(summary.total_errors as f64 / total);
    summary
}

/// Requests that fail at once do not wait for long, but they are no sign either
/// that the target keeps up.
#[test]
fn a_collapse_is_noticed_if_new_requests_are_dropped_or_rejected() {
    for (rejects, metric, limit) in [
        (false, "InFlightDropFraction", 0.01),
        (true, "ErrorRate", 5.0),
    ] {
        for (name, command) in COMMANDS {
            for (dt, part) in INTERVALS.iter().flat_map(|dt| PARTS.map(|p| (*dt, p))) {
                let case = format!("{metric}, {name}, {part} of {dt} s");
                let failures = threshold("failures", json!(metric), limit, json!({}));
                let mut config = limited("threshold");
                let constraints = config["constraints"].as_array_mut();
                constraints.unwrap().push(failures);
                let mut sim = Loop::new(config, dt, 100.0 * dt);
                set_max(&mut sim, 380.0);
                let mut queue = Queue::new(5.0);
                let mut step = |rate, capacity, dt| {
                    step_with_little_room(&mut queue, rejects, rate, capacity, dt)
                };
                sim.run(5.0 * dt, |_, rate, dt| step(rate, 500.0, dt));
                // It collapses, and somebody lowers the rate because of that.
                sim.clock.advance(Duration::from_secs_f64(part * dt));
                let mut first = step(380.0, 10.0, part * dt);
                let rate = command(&mut sim, 200.0);
                let rest = (1.0 - part) * dt;
                sim.clock.advance(Duration::from_secs_f64(rest));
                let second = step(rate, 10.0, rest);
                first.total_requests += second.total_requests;
                first.total_errors += second.total_errors;
                first.in_flight_drops += second.in_flight_drops;
                first.latency_p99_ns = second.latency_p99_ns;
                first.latency_of_all = second.latency_of_all;
                first.window_duration = Duration::from_secs_f64(dt);
                let total = first.total_requests.max(1) as f64;
                first.error_rate = Some(first.total_errors as f64 / total);
                sim.controller.update(&first);
                let windows = (1..=60).find(|_| {
                    sim.rate() < 200.0 || {
                        sim.run(dt, |_, rate, dt| step(rate, 10.0, dt));
                        sim.rate() < 200.0
                    }
                });
                assert!(windows.is_some_and(|n| n <= 2), "{case}: {windows:?}");
            }
        }
    }
}

/// A controller works close to the limit, so the first window after a command is
/// often a little beyond it, for no particular reason.
#[test]
fn a_slight_violation_at_the_command_does_not_hide_a_collapse() {
    for kind in ["threshold", "setpoint"] {
        for (name, command) in COMMANDS {
            for dt in INTERVALS {
                for healthy in [0, 1, 3] {
                    let case = format!("{kind}, {name}, {dt} s, {healthy} windows");
                    let mut sim = Loop::new(limited(kind), dt, 100.0 * dt);
                    set_max(&mut sim, 380.0);
                    sim.clock.advance(Duration::from_secs_f64(dt));
                    let rate = command(&mut sim, 200.0);
                    sim.controller.update(&with_p99(window(380.0, dt), 110.0));
                    let mut queue = Queue::new(5.0);
                    let healthy = f64::from(healthy) * dt;
                    sim.run(healthy, |_, rate, dt| queue.step(rate, 500.0, dt));
                    assert!(sim.rate() >= rate, "{case}: too early");
                    let windows = windows_until_cut(&mut sim, &mut queue, 10.0);
                    // Four are what a setpoint needs without any command.
                    let most = if (kind, dt) == ("setpoint", 1.0) {
                        4
                    } else {
                        2
                    };
                    assert!(windows <= most, "{case}: {windows} windows");
                }
            }
        }
    }
}

#[test]
fn a_collapse_between_two_commands_is_not_hidden_by_the_second() {
    for kind in ["threshold", "setpoint"] {
        for (name, command) in COMMANDS {
            for dt in INTERVALS {
                let case = format!("{kind}, {name}, {dt} s");
                let mut sim = Loop::new(limited(kind), dt, 100.0 * dt);
                set_max(&mut sim, 380.0);
                let mut queue = Queue::new(5.0);
                sim.run_with_command(0.5, &mut queue, [500.0; 2], |sim| command(sim, 300.0));
                sim.run_with_command(0.5, &mut queue, [10.0; 2], |sim| command(sim, 250.0));
                sim.run_with_command(0.5, &mut queue, [10.0; 2], |sim| command(sim, 200.0));
                if sim.rate() >= 200.0 {
                    let windows = windows_until_cut(&mut sim, &mut queue, 10.0);
                    assert!(windows <= 1, "{case}: {windows} windows");
                }
            }
        }
    }
}

/// Every answer takes 10 s, so the answers after the command are still as few as
/// the requests were before the rate went up. That is not a sign of trouble.
#[test]
fn few_answers_behind_a_long_latency_are_no_reason_for_a_cut() {
    let load = threshold("load", json!({ "name": "load" }), 100.0, json!({}));
    let config = adaptive(10.0, 100.0, 100.0, json!([load]), json!({}));
    let mut sim = Loop::new(config, 1.0, 1000.0);
    // The load is high because of the rate before the command, for 6 s.
    let answers = |rate: f64, load: f64| {
        let mut summary = with_p99(window(rate, 1.0), 10_000.0);
        summary.external_signals = vec![("load".into(), load)];
        summary
    };
    sim.run(20.0, |_, _, _| answers(100.0, 50.0));
    set_max(&mut sim, 400.0);
    sim.controller.resume_from(400.0);
    sim.clock.advance(Duration::from_millis(900));
    assert_eq!(set_max(&mut sim, 200.0), 200.0);
    sim.clock.advance(Duration::from_millis(100));
    sim.controller.update(&answers(100.0, 150.0));
    let start = sim.time;
    let run = sim.run(30.0, |time, _, _| match time - start {
        ..6.0 => answers(100.0, 150.0),
        ..9.0 => answers(100.0, 50.0),
        ..10.0 => answers(380.0, 50.0),
        _ => answers(200.0, 50.0),
    });
    assert_eq!((lowest(&run), sim.rate()), (200.0, 200.0), "{run:?}");
}

/// No request was sent at the rate that a hold from the start replaces.
#[test]
fn a_hold_from_the_start_lowers_nothing() {
    let held = |from: f64| {
        let mut config = limited("threshold");
        config["initial_rps"] = json!(from);
        let mut sim = Loop::new(config, 3.0, 300.0);
        hold_and_release(&mut sim, 200.0);
        windows_until_lower(&mut sim, 1000.0)
    };
    assert_eq!(held(1000.0), held(200.0));
}

/// The last requests from before the command are the slowest: they had the longest
/// queue in front of them. Here they take less than 60 s, the longest that the
/// controller waits for.
#[test]
fn a_queue_from_before_a_command_may_get_slower_until_it_is_gone() {
    let mut failures = vec![];
    for (old, failing) in [1000.0, 2000.0, 3000.0, 5000.0]
        .map(|r| [(r, 0.0), (r, 0.3)])
        .as_flattened()
        .iter()
        .copied()
    {
        for (dt, part) in [1.0, 3.0].iter().flat_map(|dt| PARTS.map(|p| (*dt, p))) {
            let mut config = limited("threshold");
            config["initial_rps"] = json!(old);
            let mut sim = Loop::new(config, dt, 100.0 * dt);
            // When how many requests had been sent. 500 per second are served.
            let mut sent = vec![(0.0, 0.0)];
            let (mut now, mut arrived, mut served) = (0.0, 0.0_f64, 0.0_f64);
            let step = dt / 100.0;
            let (mut slowest, mut reported) = (0.0_f64, 0.0);
            let mut rates = vec![];
            for i in 0..1000 {
                if i == (part * 100.0) as usize {
                    set_max(&mut sim, 200.0);
                }
                now += step;
                sim.clock.advance(Duration::from_secs_f64(step));
                arrived += sim.rate() * step;
                sent.push((now, arrived));
                served = (served + 500.0 * step).min(arrived);
                let last = sent.partition_point(|(_, n)| *n < served - 1e-9);
                slowest = slowest.max((now - sent[last].0) * 1000.0 + 5.0);
                if i % 100 == 99 {
                    let p99 = std::mem::take(&mut slowest);
                    let mut summary = with_p99(window(served - reported, 1.0), p99);
                    summary.window_duration = Duration::from_secs_f64(dt);
                    summary.total_errors = (summary.total_requests as f64 * failing) as u64;
                    reported = served;
                    sim.controller.update(&summary);
                    rates.push(sim.rate().round());
                }
            }
            if rates.iter().any(|rate| *rate < 200.0) {
                failures.push(format!(
                    "{old} rps, {failing} fail, {part} of {dt} s: {rates:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Once the requests from before the command are done, what happens is news, even
/// if the target was overloaded at the time of the command.
#[test]
fn a_wait_that_is_over_does_not_begin_again_when_the_target_collapses() {
    for (name, command) in COMMANDS {
        for (dt, part) in INTERVALS.iter().flat_map(|dt| PARTS.map(|p| (*dt, p))) {
            for healthy in [4.0, 8.0] {
                let case = format!("{name}, {part} of {dt} s, {healthy} windows");
                let mut sim = Loop::new(limited("threshold"), dt, 100.0 * dt);
                let mut queue = Queue::new(5.0);
                sim.run_with_command(part, &mut queue, [500.0; 2], |sim| command(sim, 200.0));
                sim.run(healthy * dt, |_, rate, dt| queue.step(rate, 500.0, dt));
                let rate = sim.rate();
                assert!(rate >= 200.0, "{case}: {rate:.0} before the collapse");
                let run = sim.run(2.0 * dt, |_, rate, dt| queue.step(rate, 10.0, dt));
                assert!(sim.rate() < rate, "{case}: {run:?}");
            }
        }
    }
}

#[test]
fn a_second_short_hold_does_not_hide_the_rate_before_the_first() {
    for (dt, part) in INTERVALS.iter().flat_map(|dt| PARTS.map(|p| (*dt, p))) {
        let mut sim = Loop::new(limited("threshold"), dt, 100.0 * dt);
        let mut queue = Queue::new(5.0);
        sim.run_with_command(part, &mut queue, [500.0; 2], |sim| {
            hold_and_release(sim, 200.0);
            hold_and_release(sim, 195.0)
        });
        let run = sim.run(8.0 * dt, |_, rate, dt| queue.step(rate, 500.0, dt));
        assert!(lowest(&run) >= 195.0, "{part} of {dt} s: {run:?}");
    }
}

#[test]
fn commands_that_hardly_change_the_rate_do_not_put_off_a_cut() {
    for kind in ["threshold", "setpoint"] {
        let mut sim = Loop::new(limited(kind), 3.0, 300.0);
        for i in 1..=5 {
            sim.clock.advance(Duration::from_secs(1));
            set_max(&mut sim, 1000.0 * 0.99_f64.powi(i));
            sim.clock.advance(Duration::from_secs(2));
            let rate = sim.rate();
            sim.controller.update(&overloaded(rate, 3.0, 150.0));
        }
        assert!(sim.rate() < 900.0, "{kind}: {:.1}", sim.rate());
    }
    // Many small steps are a large one.
    let mut sim = Loop::new(limited("threshold"), 3.0, 300.0);
    let mut queue = Queue::new(5.0);
    sim.run_with_command(0.5, &mut queue, [500.0; 2], |sim| {
        (0..40).for_each(|i| {
            set_max(sim, 1000.0 - 20.0 * f64::from(i + 1));
        });
        sim.rate()
    });
    assert_eq!(sim.rate(), 200.0);
}

#[test]
fn an_overload_during_a_long_hold_is_cut_right_after_the_release() {
    let mut sim = Loop::new(limited("threshold"), 3.0, 300.0);
    sim.controller.pause(200.0);
    sim.clock.advance(Duration::from_secs(60));
    sim.controller.resume_from(200.0);
    sim.run(3.0, |_, rate, dt| overloaded(rate, dt, 150.0));
    assert!(sim.rate() < 200.0, "{:.1}", sim.rate());
}

#[test]
fn a_lower_maximum_does_not_end_a_cut_that_leads_further_down() {
    let extra = json!({ "rate_change_limits": { "max_decrease_pct": 0.1 } });
    let c = threshold("latency", json!("LatencyP99"), 100.0, json!({}));
    let mut sim = Loop::new(
        adaptive(10.0, 5000.0, 1000.0, json!([c]), extra),
        3.0,
        300.0,
    );
    sim.run(3.0, |_, rate, dt| overloaded(rate, dt, 1000.0));
    assert_between("on the way", sim.rate(), 890.0, 910.0);
    set_max(&mut sim, 800.0);
    sim.run(3.0, |_, rate, dt| overloaded(rate, dt, 1000.0));
    assert_between("further down", sim.rate(), 710.0, 730.0);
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
        setpoint(
            json!({ "name": "s" }),
            1.0,
            json!({ "kp": 0.1, "ki_per_s": 0.1 })
        ),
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
            json!({ "kp": 1, "ki_per_s": 1, "kd_s": 0 }),
        ),
        ("constraint.pid.set_target", json!({ "target": -5.0 })),
        (
            "constraint.pid.set_gains",
            json!({ "kp": 1, "ki_per_s": 0, "kd_s": 0 }),
        ),
        // The names of the old units.
        (
            "constraint.pid.set_gains",
            json!({ "kp": 1, "ki": 1, "kd": 0 }),
        ),
        (
            "constraint.pid.set_gains",
            json!({ "kp": 1, "ki_per_s": 1, "kd_s": 1, "ki": 1 }),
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
