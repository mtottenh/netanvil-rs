//! Rate control of a queue that is simulated request by request, with the
//! constraints that the command line adds by default.

mod control_sim;

use control_sim::queue::{during, RequestQueue};
use control_sim::*;
use netanvil_types::MetricsSummary;
use serde_json::{json, Value};

type Make = fn(u64) -> RequestQueue;

fn p99_setpoint(target_ms: f64, gains: Value) -> Value {
    by_default(setpoint(json!("LatencyP99"), target_ms, gains))
}

fn run(sim: &mut Loop, queue: &mut RequestQueue, secs: f64) -> Run {
    sim.run(secs, |_, rate, dt| queue.window(rate, dt))
}

fn mean(run: &[(f64, f64)]) -> f64 {
    run.iter().map(|s| s.1).sum::<f64>() / run.len() as f64
}

/// The rate of the last part of a run, which should be about `ideal`.
fn assert_steady(case: &str, run: &Run, from: f64, ideal: f64) {
    let late = after(run, from);
    assert_between(
        &format!("{case}: mean"),
        mean(late) / ideal * 100.0,
        93.0,
        106.0,
    );
    assert_between(
        &format!("{case}: lowest"),
        lowest(late) / ideal * 100.0,
        70.0,
        100.0,
    );
    assert_between(
        &format!("{case}: peak"),
        peak(late) / ideal * 100.0,
        97.0,
        115.0,
    );
}

// ---------------------------------------------------------------------------
// Setpoints
// ---------------------------------------------------------------------------

/// The rate at which p99 is as long as that is known from long simulations.
#[test]
fn autotuning_ends_on_queues_at_any_operating_point() {
    let points: [(&str, Make, f64, f64); 7] = [
        // Hardly above the 38 ms without any load.
        ("pool", RequestQueue::pool, 50.0, 995.0),
        ("pool", RequestQueue::pool, 100.0, 1000.0),
        ("pool", RequestQueue::pool, 500.0, 1003.0),
        ("single", RequestQueue::single, 50.0, 947.0),
        ("single", RequestQueue::single, 100.0, 983.0),
        ("single", RequestQueue::single, 200.0, 1001.0),
        ("single", RequestQueue::single, 500.0, 1001.0),
    ];
    for (name, make, target, ideal) in points {
        for dt in [1.0, 3.0] {
            let case = format!("{name}, {target} ms, interval {dt} s");
            let mut queue = make(2);
            let mut sim = Loop::new(p99_setpoint(target, json!({})), dt, 600.0);
            let result = run(&mut sim, &mut queue, 500.0);
            let info = sim.controller.controller_info();
            let state = &info.params["constraints"][2]["state"];
            assert_eq!(state["tuning"], 0.0, "{case}: {state}");
            assert_steady(&case, &result, 200.0, ideal);
            if target < 500.0 {
                assert_eq!(sim.controller.warnings(), Vec::<String>::new(), "{case}");
            }
        }
    }
}

#[test]
fn an_outage_during_the_tuning_is_not_the_delay_of_the_target() {
    type Happen = fn(&mut RequestQueue, f64, f64);
    let outages: [(&str, f64, f64, Happen); 3] = [
        ("hangs at first", 0.0, 40.0, |q, a, b| {
            q.servers = during(a, b, 0.0, 20.0)
        }),
        ("refuses at first", 0.0, 40.0, |q, a, b| {
            q.refused = during(a, b, 1.0, 0.0)
        }),
        ("hangs later", 60.0, 80.0, |q, a, b| {
            q.servers = during(a, b, 0.0, 20.0)
        }),
    ];
    for (case, from, to, happen) in outages {
        let mut queue = RequestQueue::pool(1);
        happen(&mut queue, from, to);
        let mut sim = Loop::new(p99_setpoint(200.0, json!({})), 3.0, 1200.0);
        let result = run(&mut sim, &mut queue, 700.0);
        assert_steady(case, &result, 500.0, 1002.0);
    }
}

/// Wherever the tuning is.
#[test]
fn a_short_outage_at_any_time_does_not_stop_the_tuning() {
    for (name, make, servers) in [
        ("pool", RequestQueue::pool as Make, 20.0),
        ("single", RequestQueue::single, 1.0),
    ] {
        for from in (20..=180).step_by(20).map(f64::from) {
            let mut queue = make(3);
            queue.servers = during(from, from + 20.0, 0.0, servers);
            let mut sim = Loop::new(p99_setpoint(200.0, json!({})), 3.0, 1200.0);
            let result = run(&mut sim, &mut queue, 900.0);
            assert_steady(&format!("{name}, from {from} s on"), &result, 700.0, 1001.0);
        }
    }
}

/// A metric that is the same at any rate up to 1000 rps, and then rises either a
/// lot or steeply. With this many percent of its target at first, and noise.
#[test]
fn autotuning_ends_if_the_metric_shows_nothing_until_the_target_is_near() {
    for (base, rises_to, noise, lag, dt, settled_after) in [
        // It looks as if the metric does not depend on the rate.
        (80.0, Some(600.0), 0.1, 0.0, 1.0, 600.0),
        // The step ends where the metric is flat.
        (60.0, Some(600.0), 0.0, 10.0, 1.0, 300.0),
        // The step tests are interrupted by noise.
        (60.0, None, 0.3, 0.0, 1.0, 500.0),
    ] {
        let mut random = Noise(if rises_to.is_some() { 9 } else { 7 });
        let mut sim = Loop::new(p99_setpoint(100.0, json!({})), dt, 120.0);
        let mut value = base;
        let mut tuned_at = f64::MAX;
        let mut result = Vec::new();
        while result.len() < (1500.0 / dt) as usize {
            result.extend(sim.run(30.0, |_, rate, dt| {
                let end = match rises_to {
                    _ if rate < 1000.0 => base,
                    Some(end) => end,
                    None => base * (rate / 1000.0).powi(6),
                };
                let follow = if lag > 0.0 {
                    1.0 - f64::exp(-dt / lag)
                } else {
                    1.0
                };
                value += (end - value) * follow;
                with_p99(window(rate, dt), value * (noise * random.next()).exp())
            }));
            let info = sim.controller.controller_info();
            if info.params["constraints"][2]["state"]["tuning"] == 0.0 {
                tuned_at = tuned_at.min(result.len() as f64 * dt);
            }
        }
        let case = format!("{base} to {rises_to:?}, noise {noise}, lag {lag} s");
        assert!(
            tuned_at <= settled_after,
            "{case}: tuned after {tuned_at} s"
        );
        let late = after(&result, 1100.0);
        assert_between(&format!("{case}: mean"), mean(late), 940.0, 1130.0);
        assert_between(&format!("{case}: lowest"), lowest(late), 850.0, 1130.0);
    }
}

/// Each refusal looks like another overshoot.
#[test]
fn autotuning_ends_although_the_target_refuses_requests_again_and_again() {
    for dt in [1.0, 3.0] {
        let mut queue = RequestQueue::pool(1);
        queue.refused = Box::new(|t| if t % 90.0 < 4.0 { 1.0 } else { 0.0 });
        let mut sim = Loop::new(p99_setpoint(200.0, json!({})), dt, 1800.0);
        run(&mut sim, &mut queue, 600.0);
        let info = sim.controller.controller_info();
        let state = &info.params["constraints"][2]["state"];
        assert_eq!(state["tuning"], 0.0, "interval {dt} s: {state}");
    }
}

/// At the lowest rate, there is no cut after which failures would be forgotten.
#[test]
fn failures_at_the_lowest_rate_are_forgotten_when_the_target_is_back() {
    let mut queue = RequestQueue::pool(1);
    queue.timeout_s = 2.0;
    queue.servers = during(0.0, 60.0, 0.0, 20.0);
    let target = json!([setpoint(json!("LatencyP99"), 200.0, json!({}))]);
    let config = adaptive(50.0, 5000.0, 100.0, target, json!({}));
    let mut sim = Loop::new(config, 1.0, 60.0);
    let result = run(&mut sim, &mut queue, 120.0);
    let grown = after(&result, 60.0).iter().find(|s| s.1 > 75.0);
    let waited = grown.expect("the rate grows").0 - 60.0;
    assert!(waited <= 26.0, "after {waited} s");
}

#[test]
fn a_test_that_ends_far_from_the_target_says_so() {
    let mut tuning = 0;
    for (target, seeds) in [(110.0, 1..=10), (60.0, 1..=3)] {
        for seed in seeds {
            // 75 ms without load, and 1000 rps.
            let mut queue = RequestQueue::pool(seed);
            queue.servers = Box::new(|_| 40.0);
            queue.slowness = Box::new(|_| 2.0);
            let mut random = Noise(seed + 50);
            let mut sim = Loop::new(p99_setpoint(target, json!({})), 3.0, 900.0);
            sim.run(900.0, |_, rate, dt| {
                let mut m = queue.window(rate, dt);
                let noisy = |ns: u64| (ns as f64 * (0.3 * random.next()).exp()) as u64;
                m.latency_of_all.p99_ns = m.latency_of_all.p99_ns.map(noisy);
                m
            });
            let warnings = sim.controller.warnings();
            let case = format!("{target} ms, {seed}: {:.0} rps, {warnings:?}", sim.rate());
            if target < 75.0 {
                assert_eq!(warnings.len(), 1, "{case}");
                assert!(
                    warnings[0].contains("worse than the target of 60"),
                    "{case}"
                );
            } else if sim.rate() < 800.0 {
                assert_eq!(warnings.len(), 1, "{case}");
                assert!(
                    warnings[0].contains(&format!("{:.0} rps", sim.rate())),
                    "{case}"
                );
                tuning += warnings[0].contains("still being tuned") as u32;
            }
        }
    }
    assert!(tuning > 0);
}

/// The error of a queue at the right rate can be large on average.
#[test]
fn a_settled_queue_is_not_far_from_the_target() {
    for (target, noise, dt) in [(1000.0, 0.0, 3.0), (200.0, 0.2, 10.0)] {
        for seed in 1..=2 {
            let mut queue = RequestQueue::pool(seed);
            let mut random = Noise(seed + 9);
            let mut sim = Loop::new(p99_setpoint(target, json!({})), dt, 3600.0);
            for end in (60..=1500).step_by(60) {
                sim.run(60.0, |_, rate, dt| {
                    let mut m = queue.window(rate, dt);
                    let noisy = |ns: u64| (ns as f64 * (noise * random.next()).exp()) as u64;
                    m.latency_of_all.p99_ns = m.latency_of_all.p99_ns.map(noisy);
                    m
                });
                let case = format!("{target} ms, interval {dt} s, seed {seed}, {end} s");
                let info = sim.controller.controller_info();
                if end < 900 || info.params["constraints"][2]["state"]["tuning"] == 1.0 {
                    continue;
                }
                assert_between(&case, sim.rate(), 900.0, 1100.0);
                assert_eq!(sim.controller.warnings(), Vec::<String>::new(), "{case}");
            }
        }
    }
}

/// A signal in proportion to the rate, 80 at 1600 rps, and what is said about it.
fn proportional(sim: &mut Loop, secs: f64) -> String {
    sim.run(secs, |_, rate, dt| {
        let mut m = window(rate, dt);
        m.external_signals.push(("load".into(), rate / 20.0));
        m
    });
    sim.controller.warnings().join("\n")
}

fn load_setpoint(ki: f64) -> Value {
    let gains = json!({ "kp": 0.05, "ki_per_s": ki });
    by_default(setpoint(json!({ "name": "load" }), 80.0, gains))
}

#[test]
fn what_kept_the_rate_below_a_setpoint_is_named() {
    let mut config = load_setpoint(0.02);
    let constraints = config["constraints"].as_array_mut().unwrap();
    constraints.push(threshold("latency", json!("LatencyP99"), 200.0, json!({})));
    let mut queue = RequestQueue::pool(1);
    let mut sim = Loop::new(config, 3.0, 1200.0);
    sim.run(1200.0, |_, rate, dt| {
        let mut m = queue.window(rate, dt);
        m.external_signals.push(("load".into(), rate / 20.0));
        m
    });
    let warnings = sim.controller.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let expected = "limit 'latency' kept the rate below what the setpoint 'pid' would allow";
    assert!(warnings[0].starts_with(expected), "{warnings:?}");
}

#[test]
fn only_what_is_known_about_the_end_is_said_about_a_setpoint() {
    let too_low = |warnings: &str| warnings.contains("may be too low");
    let set = |sim: &mut Loop, action: &str, params: Value| {
        sim.controller.apply_update(action, &params).unwrap();
    };
    let automatic = by_default(setpoint(json!({ "name": "load" }), 80.0, json!({})));
    let mut sim = Loop::new(automatic, 3.0, 1200.0);
    assert_eq!(proportional(&mut sim, 6.0), "", "only the warmup");
    assert!(proportional(&mut sim, 30.0).contains("still being tuned"));
    // Somebody else decides on the rate.
    sim.controller.pause(1600.0);
    assert_eq!(sim.controller.warnings(), Vec::<String>::new());

    let slow = || Loop::new(load_setpoint(0.001), 3.0, 1200.0);
    let mut sim = slow();
    assert!(too_low(&proportional(&mut sim, 300.0)));
    sim.controller.pause(1600.0);
    assert_eq!(sim.controller.warnings(), Vec::<String>::new());
    sim.controller.resume_from(1600.0);
    assert_eq!(proportional(&mut sim, 60.0), "", "right since then");

    // It cannot go any higher.
    let mut sim = slow();
    set(&mut sim, "set_max_rps", json!({ "max_rps": 100.0 }));
    assert_eq!(proportional(&mut sim, 300.0), "");

    // What was measured belongs to another target.
    let mut sim = slow();
    assert!(too_low(&proportional(&mut sim, 300.0)));
    let target = sim.rate() / 20.0;
    set(
        &mut sim,
        "constraint.pid.set_target",
        json!({ "target": target }),
    );
    assert_eq!(proportional(&mut sim, 3.0), "");

    // Nobody knows what became of the signal.
    let mut sim = slow();
    assert!(too_low(&proportional(&mut sim, 300.0)));
    sim.run(300.0, |_, rate, dt| window(rate, dt));
    let warnings = sim.controller.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("missing"), "{warnings:?}");
}

#[test]
fn a_target_may_be_out_of_reach_if_the_metric_was_never_better() {
    let load = |sim: &mut Loop, secs: f64, load: f64| {
        sim.run(secs, |_, rate, dt| {
            let mut m = window(rate, dt);
            m.external_signals.push(("load".into(), load));
            m
        });
        sim.controller.warnings().join("\n")
    };
    let mut sim = Loop::new(load_setpoint(0.001), 3.0, 1200.0);
    load(&mut sim, 60.0, 70.0);
    let before = load(&mut sim, 600.0, 96.0);
    assert!(
        before.contains("20% worse than the target of 80"),
        "{before}"
    );
    assert!(!before.contains("even without load"), "{before}");
    sim.controller
        .apply_update("constraint.pid.set_target", &json!({ "target": 60.0 }))
        .unwrap();
    let never = load(&mut sim, 60.0, 96.0);
    assert!(never.contains("even without load"), "{never}");
}

#[test]
fn a_signal_that_is_lost_is_not_known_to_be_too_high_at_the_end() {
    let limit = threshold("limit", json!({ "name": "load" }), 50.0, json!({}));
    let mut sim = Loop::new(by_default(limit), 3.0, 600.0);
    let mut warnings = |lost: bool| {
        sim.run(300.0, |_, rate, dt| {
            let mut m = window(rate, dt);
            if !lost {
                m.external_signals.push(("load".into(), 60.0 + rate));
            }
            m
        });
        sim.controller.warnings().join("\n")
    };
    let known = warnings(false);
    assert!(
        known.contains("beyond 50 even at the lowest rate"),
        "{known}"
    );
    let lost = warnings(true);
    assert!(
        lost.contains("missing") && !lost.contains("beyond"),
        "{lost}"
    );
}

/// As recommended in netanvil-rate-control(7).
#[test]
fn the_recommended_gains_are_steady_on_queues() {
    let gains = json!({ "kp": 0.05, "ki_per_s": 0.005 });
    for (name, make, target, ideal) in [
        ("pool", RequestQueue::pool as Make, 100.0, 1000.0),
        ("single", RequestQueue::single, 200.0, 1001.0),
    ] {
        for dt in [1.0, 3.0] {
            let mut queue = make(1);
            let mut sim = Loop::new(p99_setpoint(target, gains.clone()), dt, 60.0);
            let result = run(&mut sim, &mut queue, 1100.0);
            assert_steady(&format!("{name}, interval {dt} s"), &result, 800.0, ideal);
        }
    }
}

#[test]
fn a_queue_stays_under_control_when_the_target_rises() {
    let mut queue = RequestQueue::single(1);
    let mut sim = Loop::new(p99_setpoint(20.0, json!({})), 3.0, 600.0);
    run(&mut sim, &mut queue, 400.0);
    sim.controller
        .apply_update("constraint.pid.set_target", &json!({ "target": 200.0 }))
        .unwrap();
    let result = run(&mut sim, &mut queue, 600.0);
    assert_steady("20 to 200 ms", &result, 700.0, 1001.0);
}

/// Has a p99 of some 50 ms, whatever the rate, but does not answer from `from`
/// to `to`.
fn pausing(seed: u64, from: f64, to: f64) -> RequestQueue {
    let mut queue = RequestQueue::pool(seed);
    queue.servers = during(from, to, 0.0, 1000.0);
    queue.slowness = Box::new(|_| 1.3);
    queue
}

/// While the target pauses, requests are dropped at the in-flight limit. That is no
/// reason to call the latency infinite until hundreds of others were answered.
#[test]
fn drops_in_a_short_pause_do_not_stop_a_setpoint() {
    let gains = json!({ "kp": 0.1, "ki_per_s": 0.05 });
    for seed in 1..=5 {
        for from in [24.0, 24.7, 25.6] {
            let mut queue = pausing(seed, from, from + 0.5);
            (queue.limit, queue.timeout_s) = (20, 2.0);
            let mut config = p99_setpoint(100.0, gains.clone());
            config["warmup"]["rps"] = json!(50.0);
            config["bounds"]["min_rps"] = json!(5.0);
            let mut sim = Loop::new(config, 3.0, 200.0);
            let result = run(&mut sim, &mut queue, 200.0);
            let case = format!("seed {seed}, pause at {from} s: {result:.0?}");
            assert!(lowest(&result) > 20.0, "{case}");
            assert!(mean(after(&result, 100.0)) > 60.0, "{case}");
        }
    }
}

/// Only a setpoint of 100 ms, without the constraint for timeouts.
fn setpoint_alone(gains: &Value, max: f64) -> Value {
    let p99 = setpoint(json!("LatencyP99"), 100.0, gains.clone());
    adaptive(1.0, max, 50.0, json!([p99]), json!({}))
}

/// 0.5 s without answers are less than 1% of a minute, and 1.7% of 30 s, but only
/// the first 0.2 s of them cause timeouts.
#[test]
fn timeouts_in_short_pauses_do_not_add_up() {
    let high = json!({ "kp": 0.1, "ki_per_s": 0.05 });
    let low = json!({ "kp": 0.05, "ki_per_s": 0.005 });
    for gains in [&high, &low, &json!({})] {
        for (dt, every) in [(1.0, 30.0), (1.0, 60.0), (3.0, 30.0), (3.0, 60.0)] {
            if *gains == json!({}) && every == 30.0 {
                // The tuning takes each pause for an overshoot and waits after it.
                continue;
            }
            for seed in 1..=3 {
                let mut queue = pausing(seed, 0.0, 0.0);
                let offset = seed as f64 * 0.37;
                queue.servers = Box::new(move |t| match (t + offset) % every < 0.5 {
                    true => 0.0,
                    false => 1000.0,
                });
                queue.timeout_s = 0.3;
                let mut sim = Loop::new(setpoint_alone(gains, 50.0), dt, 1200.0);
                let result = run(&mut sim, &mut queue, 1200.0);
                let case = format!("{gains}, interval {dt} s, every {every} s, seed {seed}");
                // These gains integrate each pause for the longest time.
                let least = if *gains == high && dt == 3.0 {
                    40.0
                } else {
                    47.0
                };
                assert_between(&case, mean(after(&result, 600.0)), least, 50.0);
            }
        }
    }
}

/// There is not one in every window at a low rate, and the latency of the others is
/// far below the target.
#[test]
fn a_few_percent_of_timeouts_all_the_time_keep_the_rate_low() {
    for (lost, most) in [(0.03, 10.0), (0.1, 4.0)] {
        for dt in [1.0, 3.0] {
            for seed in 1..=3 {
                let mut queue = pausing(seed, 0.0, 0.0);
                queue.timeout_s = 0.3;
                queue.lost = Box::new(move |_| lost);
                let gains = json!({ "kp": 0.1, "ki_per_s": 0.05 });
                let mut sim = Loop::new(setpoint_alone(&gains, 1000.0), dt, 3600.0);
                let result = run(&mut sim, &mut queue, 3600.0);
                let case = format!("{lost}, interval {dt} s, seed {seed}");
                let late = after(&result, 300.0);
                assert_between(&case, mean(late), 1.0, most);
                assert!(peak(late) < 4.0 * most, "{case}: {}", peak(late));
            }
        }
    }
}

/// A steady target with so few connections that most requests give up waiting for one if
/// the rate is too high. The others are answered in time.
fn highest_with_few_connections(connections: usize, constraints: Value) -> f64 {
    let mut queue = RequestQueue::pool(1);
    queue.connections = connections;
    queue.timeout_s = 1.0;
    let config = adaptive(10.0, 10_000.0, 100.0, constraints, json!({}));
    let mut sim = Loop::with_timeout(config, 3.0, 900.0, 1.0);
    peak(&run(&mut sim, &mut queue, 900.0))
}

/// The target answers 1000 requests with 100 connections, and about 520 with 10. Nothing
/// times out there. Without a limit on errors, the rate still does not grow if most
/// requests give up.
#[test]
fn the_rate_does_not_grow_without_end_if_requests_give_up_waiting() {
    let limit = |id: &str, metric, limit| threshold(id, json!(metric), limit, json!({}));
    let timeouts = limit("timeout", "TimeoutFraction", 0.01);
    let errors = limit("error_rate", "ErrorRate", 5.0);
    for (connections, capacity) in [(100, 1000.0), (10, 520.0)] {
        let highest = |constraints| highest_with_few_connections(connections, constraints);
        let with_errors = highest(json!([timeouts, errors]));
        assert_between("limited errors", with_errors / capacity, 0.9, 1.4);
        let limits = by_default(threshold("latency", json!("LatencyP99"), 500.0, json!({})));
        let by_default = highest(limits["constraints"].clone());
        assert_between("default limits", by_default / capacity, 0.9, 1.4);
        let without = highest(json!([timeouts]));
        assert_between("only timeouts", without / capacity, 0.9, 2.2);
    }
}

/// Requests that take `ms`, or get no answer.
fn some_unanswered(requests: u64, unanswered: u64, ms: f64, dt: f64) -> MetricsSummary {
    if requests == 0 {
        return MetricsSummary {
            in_flight: Some(0),
            ..MetricsSummary::default()
        };
    }
    let window = MetricsSummary {
        total_requests: requests,
        total_errors: unanswered,
        timeout_count: unanswered,
        unanswered_count: unanswered,
        ..window(requests as f64 / dt, dt)
    };
    with_p99(window, ms)
}

/// With few connections, most requests give up waiting for one if the rate is too high.
/// The fewer get to the target, the smaller is the part of all that time out there.
#[test]
fn requests_that_give_up_waiting_do_not_hide_the_timeouts_of_the_others() {
    let mut queue = RequestQueue::pool(1);
    queue.connections = 300;
    queue.timeout_s = 1.0;
    // Twice as many as the limit allows.
    queue.lost = Box::new(|t| if t > 300.0 { 0.02 } else { 0.0 });
    let timeouts = threshold("timeout", json!("TimeoutFraction"), 0.01, json!({}));
    let config = adaptive(10.0, 10_000.0, 100.0, json!([timeouts]), json!({}));
    let mut sim = Loop::with_timeout(config, 3.0, 900.0, 1.0);
    let result = run(&mut sim, &mut queue, 900.0);
    let highest = peak(after(&result, 600.0));
    // It answers 1000.
    assert!(highest < 1500.0, "{highest}");
}

/// The error of a window counts once, for as long as the window. While it is not
/// known whether the failures go on, nothing changes.
#[test]
fn the_rate_is_held_after_requests_without_an_answer() {
    // So low that nothing else limits the changes.
    let (kp, ki, kd) = (0.001, 0.000_5, 0.002);
    for dt in [1.0, 3.0] {
        let gains = json!({ "kp": kp, "ki_per_s": ki, "kd_s": kd });
        let mut p99 = setpoint(json!("LatencyP99"), 100.0, gains);
        p99["smoother"] = json!({ "type": "None" });
        let config = adaptive(1.0, 1000.0, 10.0 / dt, json!([p99]), json!({}));
        let mut sim = Loop::new(config, dt, 600.0);
        let mut change = |requests, unanswered| {
            let before = sim.rate();
            sim.run(dt, |_, _, dt| {
                some_unanswered(requests, unanswered, 40.0, dt)
            });
            (sim.rate() / before).ln()
        };
        let near = |what: &str, change: f64, expected: f64| {
            let case = format!("{what}, interval {dt} s: {change} {expected}");
            assert!((change - expected).abs() < 1e-9, "{case}");
        };
        (0..3).for_each(|_| near("fast", change(150, 0), 0.6 * ki * dt));
        // From 60% below the target to three times the target.
        let slope = -2.6 / dt;
        near(
            "failures",
            change(150, 10),
            -2.6 * kp - 2.0 * ki * dt + slope * kd,
        );
        // 10 of 150 failed, so 44 successes prove that this is over.
        for n in 1..=4 {
            near(&format!("{n} after them"), change(10, 0), 0.0);
        }
        let slope_back = 2.6 / (5.0 * dt);
        let expected = 2.6 * kp + 0.6 * ki * dt + (slope_back - slope) * kd;
        near("over", change(10, 0), expected);
        near("next", change(10, 0), 0.6 * ki * dt - slope_back * kd);
        // Without any request, the next error stands for that time, too.
        near("none", change(0, 0), 0.0);
        near("after none", change(10, 0), 0.6 * ki * 2.0 * dt);
    }
}

/// A target that turns most requests down soon proves that this is over. Whether the
/// others get answers again takes longer.
#[test]
fn the_rate_is_held_until_all_kinds_of_failures_are_over() {
    let gains = json!({ "kp": 0.001, "ki_per_s": 0.000_5 });
    let mut p99 = setpoint(json!("LatencyP99"), 100.0, gains);
    p99["smoother"] = json!({ "type": "None" });
    let config = adaptive(1.0, 1000.0, 3.0, json!([p99]), json!({}));
    let mut sim = Loop::new(config, 1.0, 600.0);
    sim.run(3.0, |_, _, dt| some_unanswered(150, 0, 40.0, dt));
    sim.run(1.0, |_, _, dt| MetricsSummary {
        total_errors: 136,
        ..some_unanswered(150, 3, 40.0, dt)
    });
    let before = sim.rate();
    // Enough after 136 of 150, but not after 3 of the other 17.
    sim.run(1.0, |_, _, dt| some_unanswered(3, 0, 40.0, dt));
    assert_eq!(sim.rate(), before);
}

/// All of its requests were answered, so it may be an outlier.
#[test]
fn a_single_slow_window_does_not_lower_the_rate() {
    for dt in [1.0, 3.0] {
        let gains = json!({ "kp": 0.05, "ki_per_s": 0.005 });
        let mut sim = Loop::new(setpoint_alone(&gains, 1000.0), dt, 600.0);
        sim.run(30.0, |_, _, dt| some_unanswered(150, 0, 40.0, dt));
        for ms in [2000.0, 40.0, 40.0, 40.0] {
            let before = sim.rate();
            sim.run(dt, |_, _, dt| some_unanswered(150, 0, ms, dt));
            let after = sim.rate();
            assert!(
                after >= before,
                "interval {dt} s, {ms} ms: {before} {after}"
            );
        }
    }
}

/// Although two of three windows are fine, which is what a median would show.
#[test]
fn a_target_that_loses_every_third_window_gets_less_load() {
    for seed in 1..=3 {
        let mut queue = pausing(seed, 0.0, 0.0);
        queue.timeout_s = 10.0;
        queue.lost = Box::new(|t| {
            if (t as u64).is_multiple_of(3) {
                1.0
            } else {
                0.0
            }
        });
        let gains = json!({ "kp": 0.05, "ki_per_s": 0.005 });
        let mut sim = Loop::new(setpoint_alone(&gains, 1000.0), 1.0, 1800.0);
        let result = run(&mut sim, &mut queue, 1800.0);
        let late = mean(after(&result, 900.0));
        assert!(late < 10.0, "seed {seed}: {late}");
    }
}

/// The tuning looks for the rate at which a backlog has become too long. What is
/// left of the backlog afterwards belongs to the higher rate, however sure it is
/// that there are no more timeouts.
#[test]
fn timeouts_that_are_over_do_not_change_how_the_tuning_ends() {
    let mut rates = Vec::new();
    for seed in 1..=8 {
        // 10 rps. A request takes 2 s.
        let mut queue = RequestQueue::pool(seed);
        queue.slowness = Box::new(|_| 100.0);
        let mut config = p99_setpoint(10_000.0, json!({}));
        config["bounds"]["min_rps"] = json!(1.0);
        config["warmup"]["rps"] = json!(5.0);
        let mut sim = Loop::new(config, 1.0, 1500.0);
        let result = run(&mut sim, &mut queue, 1500.0);
        rates.push(mean(after(&result, 1200.0)));
    }
    // The backlog of the approach hides the rate from some of them.
    let found = rates.iter().filter(|rate| **rate > 8.0).count();
    assert!(found >= 4, "{rates:.1?}");
}

#[test]
fn a_setpoint_follows_an_outage_down_and_its_end_up() {
    let gains = json!({ "kp": 0.1, "ki_per_s": 0.05 });
    for (dt, timeout) in [(1.0, 0.3), (3.0, 0.3), (1.0, 10.0), (3.0, 10.0)] {
        let mut queue = pausing(1, 0.0, 0.0);
        queue.timeout_s = timeout;
        queue.lost = during(300.0, 900.0, 1.0, 0.0);
        let mut sim = Loop::new(setpoint_alone(&gains, 50.0), dt, 1200.0);
        let result = run(&mut sim, &mut queue, 1200.0);
        let case = format!("interval {dt} s, timeout {timeout} s");
        assert_eq!(
            peak(&result[(400.0 / dt) as usize..(900.0 / dt) as usize]),
            1.0,
            "{case}"
        );
        let back = after(&result, 900.0).iter().find(|s| s.1 > 25.0);
        let waited = back.map_or(f64::MAX, |s| s.0 - 900.0);
        assert!(waited < 180.0, "{case}: {waited} s");
    }
}

// ---------------------------------------------------------------------------
// Limits
// ---------------------------------------------------------------------------

/// Averages of the worst p99 in ms, and of the rate from 60 s on.
fn grow_into_limit(make: Make, dt: f64, noise: f64) -> (f64, f64) {
    const SEEDS: u64 = 5;
    let (mut worst, mut rate) = (0.0, 0.0);
    for seed in 1..=SEEDS {
        let mut queue = make(seed);
        let mut random = Noise(seed + 100);
        let limit = threshold(
            "latency",
            json!("LatencyP99"),
            100.0,
            json!({ "persistence": 2, "self_caused_cap": 1.5 }),
        );
        let mut sim = Loop::new(by_default(limit), dt, 120.0);
        let mut longest: f64 = 0.0;
        let result = sim.run(240.0, |_, rate, dt| {
            let mut m = queue.window(rate, dt);
            let ns = m.latency_of_all.p99_ns.unwrap_or(0) as f64;
            longest = longest.max(ns / 1e6);
            m.latency_of_all.p99_ns = Some((ns * (noise * random.next()).exp()) as u64);
            m
        });
        worst += longest / SEEDS as f64;
        rate += mean(after(&result, 120.0)) / SEEDS as f64;
    }
    (worst, rate)
}

#[test]
fn growth_ends_as_soon_as_the_limit_is_exceeded() {
    for (name, make) in [
        ("pool", RequestQueue::pool as Make),
        ("single", RequestQueue::single),
    ] {
        for (dt, noise, most) in [(1.0, 0.0, 450.0), (3.0, 0.0, 650.0), (3.0, 0.3, 700.0)] {
            let case = format!("{name}, interval {dt} s, noise {noise}");
            let (worst, rate) = grow_into_limit(make, dt, noise);
            assert!(worst < most, "{case}: p99 reached {worst:.0} ms");
            assert_between(&format!("{case}: rate"), rate, 800.0, 1000.0);
        }
    }
}

#[test]
fn a_noisy_metric_below_its_limit_does_not_slow_down_the_growth() {
    for noise in [0.1, 0.2, 0.3] {
        let mut random = Noise(1);
        let limit = threshold("t", json!({ "name": "load" }), 100.0, json!({}));
        let mut sim = Loop::new(by_default(limit), 3.0, 60.0);
        let result = sim.run(120.0, |_, rate, dt| {
            let mut m = window(rate, dt);
            let load = 60.0 * (noise * random.next()).exp();
            m.external_signals.push(("load".into(), load));
            m
        });
        assert!(peak(&result) > 700.0, "noise {noise}: {:.0}", peak(&result));
        let falls = result.windows(2).any(|w| w[1].1 < w[0].1);
        assert!(!falls, "noise {noise}: a cut");
    }
}

#[test]
fn half_of_the_capacity_is_found_again() {
    let mut queue = RequestQueue::pool(1);
    queue.servers = during(300.0, 600.0, 10.0, 20.0);
    let mut sim = Loop::new(latency_limit(200.0, 10_000.0, json!({})), 3.0, 600.0);
    let result = run(&mut sim, &mut queue, 900.0);
    let part = |from: f64, to: f64| -> Run {
        let within = result.iter().filter(|s| s.0 > from && s.0 <= to);
        within.copied().collect()
    };
    assert_between("before", mean(&part(200.0, 300.0)), 850.0, 1010.0);
    assert_between("half", mean(&part(420.0, 600.0)), 400.0, 510.0);
    assert_between("after", mean(&part(750.0, 900.0)), 800.0, 1010.0);
}

// ---------------------------------------------------------------------------
// External signals
// ---------------------------------------------------------------------------

/// The load of a target with a capacity of 1000 rps, in percent, every
/// `every`-th window. Lost from `lost` on.
fn with_signal(sim: &mut Loop, secs: f64, every: usize, lost: f64) -> Run {
    let mut windows = 0;
    sim.run(secs, |t, rate, dt| {
        windows += 1;
        let mut m = window(rate, dt);
        if t < lost && windows % every == 0 {
            m.external_signals.push(("load".into(), rate / 10.0));
        }
        m
    })
}

#[test]
fn a_lost_signal_does_not_let_the_rate_grow() {
    let load = || json!({ "name": "load" });
    let manual = json!({ "kp": 0.05, "ki_per_s": 0.02 });
    for constraint in [
        threshold("limit", load(), 50.0, json!({})),
        setpoint(load(), 50.0, manual),
        setpoint(load(), 50.0, json!({})),
    ] {
        let mut sim = Loop::new(by_default(constraint.clone()), 3.0, 120.0);
        let result = with_signal(&mut sim, 1200.0, 1, 600.0);
        let before = mean(&result[180..200]);
        assert_between("before", before, 400.0, 520.0);
        assert!(peak(&result[200..]) < before * 1.15, "{constraint}");
        assert!(lowest(&result[200..]) > before * 0.7, "{constraint}");
        let warnings = sim.controller.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("'load' was missing for 60") && warnings[0].contains("not grow"),
            "{warnings:?}"
        );
    }
}

/// No news will lower the rate any more.
#[test]
fn a_signal_that_was_too_high_when_it_was_lost_lowers_the_rate_once() {
    let load = || json!({ "name": "load" });
    let idle = || json!({ "name": "idle", "direction": "LowerIsWorse" });
    let manual = json!({ "kp": 0.05, "ki_per_s": 0.02 });
    for constraint in [
        threshold("limit", load(), 50.0, json!({})),
        setpoint(load(), 50.0, manual),
        setpoint(load(), 50.0, json!({})),
        threshold("limit", idle(), 50.0, json!({})),
    ] {
        for (last, factor) in [(65.0, 50.0 / 65.0), (400.0, 0.5)] {
            let mut sim = Loop::new(by_default(constraint.clone()), 3.0, 120.0);
            let result = sim.run(1200.0, |t, rate, dt| {
                let mut m = window(rate, dt);
                let load = match t {
                    t if t < 594.0 => Some(rate / 10.0),
                    t if t < 600.0 => Some(last),
                    _ => None,
                };
                if let Some(load) = load {
                    m.external_signals.push(("load".into(), load));
                    let idle = if load < 60.0 {
                        100.0 - load
                    } else {
                        2500.0 / load
                    };
                    m.external_signals.push(("idle".into(), idle));
                }
                m
            });
            let case = format!("{constraint}, {last} at last");
            let expected = result[199].1 * factor;
            // It is waited for at first.
            let late = after(&result, 640.0);
            assert_between(&case, peak(late), 0.9 * expected, 1.02 * expected);
            assert_eq!(peak(late), lowest(late), "{case}");
        }
    }
}

#[test]
fn the_rate_goes_down_from_the_one_that_was_too_high_when_the_signal_is_lost() {
    // The signal is there for 60 s.
    let run = |hold: Option<f64>, values: fn(f64) -> f64| {
        let limit = threshold("limit", json!({ "name": "load" }), 50.0, json!({}));
        let extra = json!({ "cooldown": { "feedback_delay": secs(12.0) } });
        let config = adaptive(10.0, 5000.0, 100.0, json!([limit]), extra);
        let mut sim = Loop::new(config, 3.0, 60.0);
        let result = sim.run(60.0, |t, rate, dt| {
            let mut m = window(rate, dt);
            m.external_signals.push(("load".into(), values(t)));
            m
        });
        if let Some(rate) = hold {
            sim.controller.pause(rate);
            sim.controller.resume_from(rate);
        }
        let before = sim.rate();
        sim.run(60.0, |_, rate, dt| window(rate, dt));
        (result, before, sim.rate())
    };
    // One outlier, or a source that breaks with a last wrong value.
    let (_, before, after) = run(None, |t| if t < 57.0 { 10.0 } else { 400.0 });
    assert_eq!(after, before);
    // The rate has grown since the one that caused the values.
    let (result, before, after) = run(None, |t| if t < 54.0 { 10.0 } else { 60.0 });
    let cause = result[result.len() - 4].1;
    assert!(cause < 0.95 * before, "{cause} {before}");
    assert_between("after", after / (cause * 50.0 / 60.0), 0.9, 1.01);
    // The values from before a hold say nothing about the present rate.
    let (_, before, after) = run(Some(3000.0), |t| if t < 48.0 { 10.0 } else { 90.0 });
    assert_eq!((before, after), (3000.0, 3000.0));
}

#[test]
fn a_signal_every_18_seconds_is_enough() {
    let load = || json!({ "name": "load" });
    let manual = json!({ "kp": 0.05, "ki_per_s": 0.01 });
    for constraint in [
        threshold("limit", load(), 50.0, json!({})),
        setpoint(load(), 50.0, manual),
        setpoint(load(), 50.0, json!({})),
    ] {
        for (dt, every) in [(3.0, 6), (1.0, 18)] {
            let mut sim = Loop::new(by_default(constraint.clone()), dt, 120.0);
            let result = with_signal(&mut sim, 2000.0, every, f64::MAX);
            let late = after(&result, 1200.0);
            let case = format!("{constraint}, interval {dt} s");
            assert_between(&format!("{case}: mean"), mean(late), 420.0, 520.0);
            assert_between(&format!("{case}: peak"), peak(late), 450.0, 560.0);
            assert_between(&format!("{case}: lowest"), lowest(late), 320.0, 500.0);
        }
    }
}

/// The rate reaches its bound before the signal reaches its goal, and that is all.
#[test]
fn noise_does_not_look_like_the_wrong_direction() {
    let count = |direction: &str, goal: f64, at: fn(f64) -> f64, noise: f64| {
        let runs = (0..40).filter(|seed| {
            let signal = json!({ "name": "s", "direction": direction });
            let limit = threshold("t", signal, goal, json!({}));
            let config = adaptive(10.0, 1000.0, 100.0, json!([limit]), json!({}));
            let mut sim = Loop::new(config, 3.0, 120.0);
            let mut random = Noise(*seed);
            sim.run(600.0, |_, rate, dt| {
                let mut m = window(rate, dt);
                let value = at(rate) * (1.0 + noise * random.next());
                m.external_signals.push(("s".into(), value));
                m
            });
            let warnings = sim.controller.warnings();
            warnings.iter().any(|w| w.contains("other way round"))
        });
        runs.count()
    };
    assert_eq!(count("LowerIsWorse", 20.0, |r| 95.0 - r / 40.0, 0.1), 0);
    assert_eq!(count("HigherIsWorse", 80.0, |r| 5.0 + r / 40.0, 0.2), 0);
    let unrelated = count("LowerIsWorse", 20.0, |_| 60.0, 0.1);
    assert!(unrelated <= 1, "{unrelated} of 40");
    // It does rise.
    assert_eq!(count("LowerIsWorse", 20.0, |r| 25.0 + r / 20.0, 0.1), 40);
}

#[test]
fn idle_time_can_be_a_setpoint_if_it_is_known_to_fall() {
    let run = |direction: &str| {
        let idle = json!({ "name": "idle", "direction": direction });
        let config = by_default(setpoint(idle, 20.0, json!({})));
        let mut sim = Loop::new(config, 3.0, 120.0);
        sim.run(500.0, |_, rate, dt| {
            let mut m = window(rate, dt);
            let idle = (100.0 - rate / 10.0).max(0.0);
            m.external_signals.push(("idle".into(), idle));
            m
        });
        (sim.rate(), sim.controller.warnings())
    };
    let (rate, warnings) = run("LowerIsWorse");
    assert_between("rate", rate, 780.0, 820.0);
    assert_eq!(warnings, Vec::<String>::new());

    let (rate, warnings) = run("HigherIsWorse");
    assert_eq!(rate, 10.0);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("lowest") && warnings[0].contains("'idle'"));
}
