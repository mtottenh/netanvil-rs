//! The adaptive controller under conditions that are hard to control: long
//! delays, few samples, noise, slow updates and bad data.

mod control_sim;

use std::collections::VecDeque;

use control_sim::*;
use netanvil_types::MetricsSummary;
use serde_json::{json, Value};

/// Setpoint of p99 = 100 ms with autotuning, starting at a fifth of the rate
/// that meets it.
fn autotuned(feedback_delay: Option<f64>, dt: f64) -> Loop {
    let c = json!([setpoint(json!("LatencyP99"), 100.0, json!({}))]);
    let extra = match feedback_delay {
        Some(delay) => json!({ "cooldown": { "feedback_delay": secs(delay) } }),
        None => json!({}),
    };
    Loop::new(adaptive(10.0, 5000.0, 200.0, c, extra), dt, 1.0)
}

fn with_signal(rate: f64, dt: f64, value: Option<f64>) -> MetricsSummary {
    let mut m = window(rate, dt);
    m.external_signals
        .extend(value.map(|v| ("load".to_string(), v)));
    m
}

/// `latency_limit` configuration against a queue whose metrics arrive `windows`
/// control intervals late.
fn delayed_queue(sim: &mut Loop, windows: usize, secs: f64, capacity: impl Fn(f64) -> f64) -> Run {
    let mut target = Queue::new(5.0);
    let mut pipe: VecDeque<MetricsSummary> = VecDeque::new();
    sim.run(secs, |t, rate, dt| {
        pipe.push_back(target.step(rate, capacity(t), dt));
        if pipe.len() > windows {
            pipe.pop_front().unwrap()
        } else {
            window(rate, dt)
        }
    })
}

// ---------------------------------------------------------------------------
// Delay
// ---------------------------------------------------------------------------

#[test]
fn autotuning_copes_with_dead_times_of_many_intervals() {
    for gain in [1.0, 2.0, 3.0] {
        for (lag_s, dead_s) in [(2.0, 15.0), (5.0, 30.0), (2.0, 33.0), (10.0, 45.0)] {
            for known in [true, false] {
                let mut sim = autotuned(known.then_some(dead_s + 3.0), 3.0);
                let mut target = Lagged::new(gain, lag_s, dead_s);
                let run = sim.run(2400.0, |_, rate, dt| {
                    with_p99(window(rate, dt), target.step(rate, dt))
                });
                let case = format!("gain {gain}, lag {lag_s}, dead {dead_s}, known {known}");
                let settled = settled_at(&run, 1000.0, 0.05);
                assert!(settled < 32.0 * (dead_s + lag_s), "{case}: {settled}");
                // An unknown delay is a surprise, once.
                let overshoots = run
                    .windows(2)
                    .filter(|w| w[0].1 <= 1300.0 && w[1].1 > 1300.0)
                    .count();
                assert!(overshoots <= usize::from(!known), "{case}: {overshoots}");
            }
        }
    }
}

#[test]
fn a_limit_is_kept_when_metrics_arrive_late() {
    // As on a leader: its metrics are up to two intervals older than local ones,
    // which it knows. A third one is left to be a surprise.
    let config = latency_limit(50.0, 10_000.0, json!({}));
    let mut sim = Loop::with_metrics_delay(config, 3.0, 600.0, 6.0);
    let run = delayed_queue(&mut sim, 3, 2500.0, |t| {
        if t < 1500.0 {
            5000.0
        } else {
            2500.0
        }
    });
    // One cut, or two, are right for half the capacity.
    assert_between("lowest", lowest(after(&run, 1500.0)), 650.0, 2250.0);
    // One search for the new limit, then close to it (2250).
    let late = after(&run, 1800.0);
    assert_between("late lowest", lowest(late), 1750.0, 2250.0);
    assert_between("late peak", peak(late), 2100.0, 2400.0);
}

#[test]
fn long_control_intervals_do_not_leap_over_the_limit() {
    for dt in [1.0, 3.0, 5.0, 10.0] {
        let mut sim = Loop::new(latency_limit(50.0, 10_000.0, json!({})), dt, 600.0);
        let mut target = Queue::new(5.0);
        let (mut over, mut windows, mut worst_ms) = (0, 0, 0.0f64);
        let run = sim.run(3000.0, |t, rate, dt| {
            let capacity = if t < 1500.0 { 5000.0 } else { 2500.0 };
            let m = target.step(rate, capacity, dt);
            let ms = m.latency_p99_ns.unwrap() as f64 / 1e6;
            if t > 600.0 {
                windows += 1;
                over += u32::from(ms > 50.0);
                worst_ms = worst_ms.max(ms);
            }
            m
        });
        let share = f64::from(over) / f64::from(windows);
        assert!(share < 0.10, "dt {dt}: over the limit {share:.2}");
        // The queue that builds up until the drop shows, and is confirmed.
        assert!(worst_ms < 3000.0 + 1500.0 * dt, "dt {dt}: {worst_ms:.0} ms");
        let late = after(&run, 2400.0);
        assert_between(&format!("dt {dt}: late"), lowest(late), 2000.0, 2250.0);
        assert_between(&format!("dt {dt}: late"), peak(late), 2100.0, 2300.0);
    }
}

#[test]
fn a_slow_target_is_given_until_the_request_timeout() {
    // 30 s is the timeout in these simulations.
    for latency_s in [5.0, 15.0, 29.0] {
        let c = json!([threshold(
            "timeout",
            json!("TimeoutFraction"),
            0.01,
            json!({})
        )]);
        let mut sim = Loop::new(adaptive(10.0, 1000.0, 100.0, c, json!({})), 3.0, 60.0);
        let run = sim.run(300.0, |t, rate, dt| {
            if t + dt < latency_s {
                MetricsSummary {
                    total_requests: 0,
                    in_flight: Some(100),
                    ..window(rate, dt)
                }
            } else {
                with_p99(window(rate, dt), latency_s * 1000.0)
            }
        });
        assert_eq!(lowest(&run), 100.0, "latency {latency_s}");
        assert_eq!(sim.rate(), 1000.0, "latency {latency_s}");
    }
    // One that never answers is not waited for much longer.
    let c = json!([threshold(
        "timeout",
        json!("TimeoutFraction"),
        0.01,
        json!({})
    )]);
    let mut sim = Loop::new(adaptive(10.0, 1000.0, 100.0, c, json!({})), 3.0, 60.0);
    let run = sim.run(60.0, |_, rate, dt| MetricsSummary {
        total_requests: 0,
        in_flight: Some(100),
        ..window(rate, dt)
    });
    let cut = run.iter().find(|s| s.1 < 100.0).map(|s| s.0);
    assert!(cut.is_some_and(|t| t <= 45.0), "first cut {cut:?}");
}

// ---------------------------------------------------------------------------
// Few samples and noise
// ---------------------------------------------------------------------------

/// A target without capacity limit where `failing(t)` of the requests time out.
fn unreliable(
    seed: u64,
    failing: impl Fn(f64) -> f64,
) -> impl FnMut(f64, f64, f64) -> MetricsSummary {
    let mut noise = Noise(seed);
    move |t, rate, dt| {
        let mut m = window(rate, dt);
        let p = failing(t);
        let failed = (0..m.total_requests)
            .filter(|_| noise.uniform() < p)
            .count() as u64;
        m.timeout_count = failed;
        m.unanswered_count = m.timeout_count;
        m.total_errors = failed;
        m.error_rate = Some(failed as f64 / m.total_requests as f64);
        if failed < m.total_requests {
            m = with_p99(m, 20.0);
        }
        m
    }
}

#[test]
fn random_timeouts_do_not_keep_the_rate_down_after_an_outage() {
    // 0.5% of requests time out, half of the built-in limit. At 10 rps, one is
    // 3% of a window.
    for seed in 0..10 {
        let mut sim = Loop::new(latency_limit(100.0, 10_000.0, json!({})), 3.0, 1200.0);
        let outage = |t| (900.0..960.0).contains(&t);
        let run = sim.run(
            2400.0,
            unreliable(seed, |t| if outage(t) { 1.0 } else { 0.005 }),
        );
        let at = |t| after(&run, t)[0].1;
        assert!(at(890.0) > 5000.0, "seed {seed}: {:.0} before", at(890.0));
        assert!(at(921.0) < 1500.0, "seed {seed}: {:.0} during", at(921.0));
        assert!(at(1500.0) > 5000.0, "seed {seed}: {:.0} after", at(1500.0));
    }
}

#[test]
fn an_outage_shows_at_once_at_a_low_rate_too() {
    for (metric, limit) in [("TimeoutFraction", 0.01), ("ErrorRate", 5.0)] {
        let c = json!([threshold("x", json!(metric), limit, json!({}))]);
        let mut sim = Loop::new(
            adaptive(1.0, 20.0, 20.0, c, json!({ "floor": null })),
            3.0,
            60.0,
        );
        let run = sim.run(120.0, unreliable(1, |t| if t < 60.0 { 0.002 } else { 1.0 }));
        let before = lowest(&run[..20]);
        assert_eq!(before, 20.0, "{metric}");
        let cut = after(&run, 60.0).iter().find(|s| s.1 < 20.0).unwrap().0;
        assert!(cut <= 66.0, "{metric}: cut at {cut}");
        assert!(sim.rate() < 5.0, "{metric}: {:.1}", sim.rate());
    }
}

#[test]
fn a_steady_violation_by_few_requests_is_established() {
    // 5% against a limit of 1%, at 10 rps.
    let c = json!([threshold("x", json!("TimeoutFraction"), 0.01, json!({}))]);
    let mut sim = Loop::new(adaptive(1.0, 10.0, 10.0, c, json!({})), 3.0, 60.0);
    let run = sim.run(120.0, unreliable(3, |_| 0.05));
    assert!(lowest(&run) < 6.0, "lowest {:.1}", lowest(&run));
}

#[test]
fn a_failure_rate_just_below_the_limit_is_mostly_tolerated() {
    // 0.9% against a limit of 1%: chance puts a window above it now and then.
    for seed in 0..3 {
        let c = json!([threshold("x", json!("TimeoutFraction"), 0.01, json!({}))]);
        let mut sim = Loop::new(adaptive(1.0, 1000.0, 1000.0, c, json!({})), 3.0, 1.0);
        let run = sim.run(3600.0, unreliable(seed, |_| 0.009));
        let mean = run.iter().map(|s| s.1).sum::<f64>() / run.len() as f64;
        assert!(mean > 700.0, "seed {seed}: mean {mean:.0}");
    }
}

#[test]
fn autotuned_gains_are_safe_with_strong_noise() {
    for level in [0.1, 0.2] {
        for seed in 0..40 {
            let mut sim = autotuned(None, 1.0);
            let mut noise = Noise(seed * 7919 + 13);
            let mut target = Lagged::new(1.0, 5.0, 2.0);
            let run = sim.run(1500.0, |_, rate, dt| {
                let ms = target.step(rate, dt) * (1.0 + level * noise.next());
                with_p99(window(rate, dt), ms.max(1.0))
            });
            let case = format!("noise {level}, seed {seed}");
            let late = after(&run, 900.0);
            assert_between(&case, lowest(late), 750.0, 1000.0);
            assert_between(&case, peak(late), 900.0, 1300.0);
        }
    }
}

#[test]
fn a_capacity_change_is_followed_in_minutes_despite_strong_noise() {
    for dt in [1.0, 3.0] {
        let (mut halved, mut doubled) = (vec![], vec![]);
        for seed in 0..40 {
            let mut sim = autotuned(None, dt);
            let mut noise = Noise(seed * 7919 + 13);
            let mut target = Lagged::new(1.0, 5.0, 2.0);
            let run = sim.run(4500.0, |t, rate, dt| {
                let capacity = if (1500.0..3000.0).contains(&t) {
                    0.5
                } else {
                    1.0
                };
                let ms = target.step(rate / capacity, dt) * (1.0 + 0.2 * noise.next());
                with_p99(window(rate, dt), ms.max(1.0))
            });
            // When the average of 5 windows is within 15% of the new rate.
            let time_to = |ideal: f64, since: f64| {
                after(&run, since)
                    .windows(5)
                    .find(|w| {
                        let mean = w.iter().map(|s| s.1).sum::<f64>() / 5.0;
                        (mean / ideal - 1.0).abs() < 0.15
                    })
                    .map_or(f64::INFINITY, |w| w[0].0 - since)
            };
            halved.push(time_to(500.0, 1500.0));
            doubled.push(time_to(1000.0, 3000.0));
            let late = after(&run, 4000.0);
            assert!(lowest(late) > 600.0, "seed {seed}: {:.0}", lowest(late));
            assert!(peak(late) < 1400.0, "seed {seed}: {:.0}", peak(late));
        }
        for (what, times) in [("halved", &mut halved), ("doubled", &mut doubled)] {
            times.sort_by(f64::total_cmp);
            assert!(times[20] < 200.0, "dt {dt}, {what}: median {}", times[20]);
            assert!(times[39] < 600.0, "dt {dt}, {what}: worst {}", times[39]);
        }
    }
}

// ---------------------------------------------------------------------------
// Bad and sparse data
// ---------------------------------------------------------------------------

#[test]
fn one_absurd_sample_is_forgotten_quickly() {
    let run = |direction: &str, absurd: f64, later: f64| {
        let healthy = if direction == "HigherIsWorse" {
            50.0
        } else {
            200.0
        };
        let metric = json!({ "name": "load", "direction": direction });
        let c = json!([threshold("x", metric, 100.0, json!({}))]);
        let config = adaptive(10.0, 1000.0, 1000.0, c, json!({ "floor": null }));
        let mut sim = Loop::new(config, 3.0, 30.0);
        sim.run(240.0, |t, rate, dt| {
            let value = match t {
                t if t < 60.0 => healthy,
                60.0 => absurd,
                _ => later,
            };
            with_signal(rate, dt, Some(value))
        })
    };
    let first_cut = |run: Run| run.iter().find(|s| s.1 < 999.0).map(|s| s.0 - 60.0);
    for absurd in [-1e6, 1e12, f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
        // A violation right after it is not hidden.
        for (direction, violation) in [("HigherIsWorse", 250.0), ("LowerIsWorse", 40.0)] {
            let cut = first_cut(run(direction, absurd, violation));
            assert!(
                cut.is_some_and(|t| t <= 24.0),
                "{direction}, {absurd}: first cut after {cut:?}"
            );
        }
        // A healthy target is not punished for it for long.
        for (direction, healthy) in [("HigherIsWorse", 50.0), ("LowerIsWorse", 200.0)] {
            let run = run(direction, absurd, healthy);
            assert!(lowest(&run) >= 500.0, "{direction}, {absurd}");
            assert_eq!(run.last().unwrap().1, 1000.0, "{direction}, {absurd}");
        }
    }
}

#[test]
fn a_sparse_signal_is_integrated_over_its_gaps() {
    // Constant error of -10% with ki = 0.01/s: the rate falls by 0.1% per
    // second, however often the signal comes.
    for every in [1, 3, 7] {
        let mut c = setpoint(
            json!({ "name": "load", "stale_after_ticks": 10 }),
            100.0,
            json!({ "kp": 0.0, "ki_per_s": 0.01, "kd_s": 0.0 }),
        );
        c["smoother"] = json!({ "type": "None" });
        let mut sim = Loop::new(
            adaptive(1.0, 5000.0, 1000.0, json!([c]), json!({})),
            1.0,
            1.0,
        );
        sim.run(210.0, |t, rate, dt| {
            let value = (t as u64 + 1).is_multiple_of(every).then_some(110.0);
            with_signal(rate, dt, value)
        });
        let change = (sim.rate() / 1000.0).ln();
        assert_between(&format!("every {every}: change"), change, -0.215, -0.195);
    }
}

#[test]
fn the_derivative_uses_the_time_between_values() {
    // The error falls by 0.1 from one value to the next.
    let change_after = |gap: u64, kd: f64| {
        let mut c = setpoint(
            json!({ "name": "load", "stale_after_ticks": 10 }),
            100.0,
            json!({ "kp": 0.0, "ki_per_s": 1e-9, "kd_s": kd }),
        );
        c["smoother"] = json!({ "type": "None" });
        let mut sim = Loop::new(
            adaptive(1.0, 5000.0, 1000.0, json!([c]), json!({})),
            1.0,
            1.0,
        );
        sim.run(5.0 + gap as f64, |t, rate, dt| {
            let value = match t as u64 {
                0..=4 => Some(100.0),
                t if t == 4 + gap => Some(110.0),
                _ => None,
            };
            with_signal(rate, dt, value)
        });
        (sim.rate() / 1000.0).ln()
    };
    // kd * de / dt
    assert!((change_after(1, 2.0) - -0.2).abs() < 1e-3);
    assert!((change_after(4, 2.0) - -0.05).abs() < 1e-3);
    assert!(change_after(1, 0.0).abs() < 1e-3);
}

// ---------------------------------------------------------------------------
// Several constraints, and holds
// ---------------------------------------------------------------------------

#[test]
fn a_recovering_constraint_does_not_hold_back_another() {
    // `a` recovers slowly after the first cut, `b` stays violated.
    let final_rate = |order: [&str; 2]| {
        let constraints: Vec<Value> = order
            .iter()
            .map(|id| {
                let smoother = json!({ "smoother": { "type": "None" } });
                threshold(id, json!({ "name": id }), 100.0, smoother)
            })
            .collect();
        let config = adaptive(
            1.0,
            1000.0,
            1000.0,
            json!(constraints),
            json!({ "floor": null, "cooldown": { "feedback_delay": secs(6.0) } }),
        );
        let mut sim = Loop::new(config, 3.0, 30.0);
        let mut a = 900.0;
        sim.run(30.0, |_, rate, dt| {
            let mut m = window(rate, dt);
            m.external_signals = vec![("a".into(), a), ("b".into(), 180.0)];
            a *= 0.85;
            m
        });
        sim.rate()
    };
    let rate = final_rate(["a", "b"]);
    assert_eq!(rate, final_rate(["b", "a"]), "order must not matter");
    // Hard for `a`, then by 25% for `b` every 6 s.
    assert_between("rate", rate, 100.0, 300.0);
}

#[test]
fn a_baseline_is_not_learned_at_a_held_rate() {
    let mut c = threshold(
        "latency",
        json!("LatencyP99"),
        1.0,
        json!({ "threshold_from_baseline": { "multiplier": 3.0 } }),
    );
    c.as_object_mut().unwrap().remove("threshold");
    let config = adaptive(
        10.0,
        10_000.0,
        100.0,
        json!([c]),
        json!({ "warmup": { "rps": 100.0, "duration": secs(20.0) } }),
    );
    let mut sim = Loop::new(config, 1.0, 60.0);
    // Capacity 5000: 10 ms at the warmup rate, 100 ms at the held rate.
    let mut target = Queue::new(10.0);
    let mut step = |_, rate, dt| target.step(rate, 5000.0, dt);
    sim.run(1.0, &mut step);
    sim.controller.resume_from(4500.0);
    let limit = |sim: &Loop| {
        sim.controller.controller_info().params["constraints"][0]["state"]["limit"].as_f64()
    };
    sim.run(19.0, &mut step);
    assert_eq!(limit(&sim), None, "learned from a loaded target");
    // After the warmup it goes back to find out.
    sim.run(30.0, &mut step);
    assert_between("limit", limit(&sim).unwrap(), 29.0, 33.0);
}
