//! Rate control of a queue that is simulated request by request, with the
//! constraints that the command line adds by default.

mod control_sim;

use control_sim::queue::{during, RequestQueue};
use control_sim::*;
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
                m.latency_p99_ns = m.latency_p99_ns.map(noisy);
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

/// As recommended in netanvil-rate-control(7).
#[test]
fn the_recommended_gains_are_steady_on_queues() {
    let gains = json!({ "kp": 0.05, "ki": 0.005 });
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
            let ns = m.latency_p99_ns.unwrap_or(0) as f64;
            longest = longest.max(ns / 1e6);
            m.latency_p99_ns = Some((ns * (noise * random.next()).exp()) as u64);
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
    let manual = json!({ "kp": 0.05, "ki": 0.02 });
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
    let manual = json!({ "kp": 0.05, "ki": 0.02 });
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
                    t if t < 597.0 => Some(rate / 10.0),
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
fn a_signal_every_18_seconds_is_enough() {
    let load = || json!({ "name": "load" });
    let manual = json!({ "kp": 0.05, "ki": 0.01 });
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
