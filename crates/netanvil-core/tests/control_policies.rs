//! The rules of the adaptive controller one by one, fed with chosen signals
//! instead of a simulated target.

mod control_sim;

use std::time::Duration;

use control_sim::*;
use netanvil_types::MetricsSummary;
use serde_json::{json, Value};

/// A limit of 100 on the external signal `load`, without smoothing.
fn load_limit(extra: Value) -> Value {
    let mut c = threshold(
        "load",
        json!({ "name": "load" }),
        100.0,
        json!({ "smoother": { "type": "None" } }),
    );
    for (key, value) in extra.as_object().unwrap() {
        c[key] = value.clone();
    }
    json!([c])
}

/// PI controller for `load` = 100, without smoothing.
fn load_target(kp: f64, ki: f64) -> Value {
    let mut c = setpoint(
        json!({ "name": "load", "stale_after_ticks": 100 }),
        100.0,
        json!({ "kp": kp, "ki_per_s": ki, "kd_s": 0.0 }),
    );
    c["smoother"] = json!({ "type": "None" });
    json!([c])
}

fn controller(constraints: Value, initial: f64, extra: Value, dt: f64) -> Loop {
    Loop::new(
        adaptive(1.0, 1_000_000.0, initial, constraints, extra),
        dt,
        1.0,
    )
}

fn with_load(rate: f64, dt: f64, load: impl Into<Option<f64>>) -> MetricsSummary {
    let mut m = window(rate, dt);
    m.external_signals
        .extend(load.into().map(|v| ("load".to_string(), v)));
    m
}

/// Seconds from `since` until the first window with a lower rate.
fn time_to_cut(run: &Run, since: f64) -> Option<f64> {
    run.windows(2)
        .find(|w| w[1].0 > since && w[1].1 < w[0].1 * 0.99)
        .map(|w| w[0].0 - since)
}

fn number_of_cuts(run: &Run) -> usize {
    run.windows(2).filter(|w| w[1].1 < w[0].1 * 0.99).count()
}

fn state(sim: &Loop, name: &str) -> Option<f64> {
    sim.controller
        .controller_state()
        .iter()
        .find(|metric| metric.name == name)
        .map(|metric| metric.value)
}

fn constraint_state(sim: &Loop, name: &str) -> Option<f64> {
    sim.controller.controller_info().params["constraints"][0]["state"][name].as_f64()
}

// ---------------------------------------------------------------------------
// When the rate is cut
// ---------------------------------------------------------------------------

#[test]
fn persistence_and_self_caused_cap_delay_a_cut() {
    // (persistence, self_caused_cap, load, rate is growing, seconds to the cut)
    for (persistence, cap, load, growing, expected) in [
        (1, None, 120.0, false, 1.0),
        (3, None, 120.0, false, 7.0),
        // Far beyond the limit is not waited out.
        (3, None, 400.0, false, 1.0),
        // Mild, and not our doing: 9 s more.
        (1, Some(1.5), 120.0, false, 10.0),
        (3, Some(1.5), 120.0, false, 16.0),
        (1, Some(1.5), 160.0, false, 1.0),
        // It follows an increase of the rate.
        (1, Some(1.5), 120.0, true, 1.0),
    ] {
        let mut extra = json!({ "persistence": persistence });
        if let Some(cap) = cap {
            extra["self_caused_cap"] = json!(cap);
        }
        let mut sim = controller(load_limit(extra), 1000.0, json!({ "floor": null }), 1.0);
        // At 97% of the limit the rate is held.
        let before = if growing { 10.0 } else { 97.0 };
        let run = sim.run(60.0, |t, rate, dt| {
            with_load(rate, dt, if t < 30.0 { before } else { load })
        });
        assert_eq!(
            time_to_cut(&run, 30.0),
            Some(expected),
            "persistence {persistence}, cap {cap:?}, load {load}, growing {growing}"
        );
    }
}

#[test]
fn one_cut_ahead_of_the_feedback_if_it_gets_much_worse() {
    let cuts = |loads: [f64; 4]| {
        let mut sim = controller(
            load_limit(json!({})),
            1000.0,
            json!({ "floor": null, "cooldown": { "feedback_delay": secs(30.0) } }),
            3.0,
        );
        let run = sim.run(27.0, |t, rate, dt| {
            with_load(rate, dt, loads[((t / 3.0) as usize).min(3)])
        });
        number_of_cuts(&run)
    };
    assert_eq!(cuts([150.0, 200.0, 250.0, 280.0]), 1, "wait for the effect");
    assert_eq!(cuts([150.0, 400.0, 400.0, 400.0]), 2, "much worse");
    assert_eq!(cuts([110.0, 310.0, 900.0, 900.0]), 2, "still old news");
}

#[test]
fn after_a_severe_first_cut_it_can_still_get_much_worse() {
    let cuts = |loads: [f64; 4]| {
        let extra = json!({ "floor": null, "cooldown": { "feedback_delay": secs(30.0) } });
        let mut sim = controller(load_limit(json!({})), 1000.0, extra, 3.0);
        let run = sim.run(27.0, |t, rate, dt| {
            with_load(rate, dt, loads[((t / 3.0) as usize).min(3)])
        });
        number_of_cuts(&run)
    };
    assert_eq!(cuts([600.0, 1500.0, 3000.0, 3000.0]), 2, "much worse");
    assert_eq!(
        cuts([600.0, 700.0, 900.0, 1100.0]),
        1,
        "wait for the effect"
    );
    assert_eq!(cuts([600.0, 700.0, 3000.0, 700.0]), 1, "one bad window");
}

#[test]
fn one_event_that_shows_in_several_metrics_leads_to_one_cut() {
    for bad_windows in [1, 2] {
        let mut sim = Loop::new(latency_limit(100.0, 10_000.0, json!({})), 3.0, 60.0);
        let healthy = |rate, dt| with_p99(window(rate, dt), 20.0);
        sim.run(60.0, |_, rate, dt| healthy(rate, dt));
        let mut windows = 0;
        let run = sim.run(60.0, |_, rate, dt| {
            windows += 1;
            let mut m = healthy(rate, dt);
            if windows <= bad_windows {
                m.timeout_count = m.total_requests * 3 / 10;
                m.unanswered_count = m.timeout_count;
                m.total_errors = m.timeout_count;
                m.error_rate = Some(0.3);
            }
            m
        });
        assert_eq!(number_of_cuts(&run), 1, "{bad_windows} bad windows");
    }
}

/// The number of cuts if `load` has these values and then the last one for good.
fn cuts_with_loads(limit: Value, extra: Value, loads: &[f64]) -> usize {
    let mut sim = controller(load_limit(limit), 1000.0, extra, 3.0);
    let run = sim.run(60.0, |t, rate, dt| {
        let window = (t / 3.0) as usize;
        with_load(rate, dt, loads[window.min(loads.len() - 1)])
    });
    number_of_cuts(&run)
}

#[test]
fn a_very_bad_window_counts_at_once_only_after_another_bad_one() {
    let limit = json!({ "persistence": 5, "smoother": { "type": "Median", "size": 3 } });
    let cuts = |loads: &[f64]| cuts_with_loads(limit.clone(), json!({ "floor": null }), loads);
    assert_eq!(cuts(&[120.0, 90.0, 500.0, 50.0]), 0);
    assert_eq!(cuts(&[50.0, 50.0, 120.0, 500.0, 50.0]), 1);
}

#[test]
fn a_jump_that_smoothing_hides_at_first_is_answered_with_a_hard_cut_soon() {
    let limit = json!({ "smoother": { "type": "Ema", "alpha": 0.3 } });
    let extra = json!({ "floor": null, "cooldown": { "feedback_delay": secs(30.0) } });
    let mut sim = controller(load_limit(limit), 1000.0, extra, 1.0);
    let run = sim.run(20.0, |t, rate, dt| {
        with_load(rate, dt, if t < 10.0 { 98.0 } else { 1000.0 })
    });
    // One cut may take several windows.
    assert_eq!(state(&sim, "netanvil_arbiter_backoffs_total"), Some(2.0));
    assert!(sim.rate() < 500.0, "{run:?}");
}

#[test]
fn a_window_with_few_of_the_requests_that_were_due_does_not_allow_growth() {
    for (part, grows) in [(0.03, false), (0.4, false), (0.6, true)] {
        let mut sim = controller(load_limit(json!({})), 1000.0, json!({}), 3.0);
        sim.run(30.0, |_, rate, dt| with_load(rate, dt, 10.0));
        let before = sim.rate();
        sim.run(3.0, |_, rate, dt| {
            let mut m = with_load(rate, dt, 10.0);
            m.total_requests = (m.total_requests as f64 * part) as u64;
            m
        });
        assert_eq!(sim.rate() > before, grows, "{part} of the requests");
        // The same if the others fail inside the client.
        let before = sim.rate();
        sim.run(3.0, |_, rate, dt| {
            let mut m = with_load(rate, dt, 10.0);
            m.client_errors = (m.total_requests as f64 * (1.0 - part)) as u64;
            m
        });
        assert_eq!(sim.rate() > before, grows, "all but {part} fail");
    }
}

#[test]
fn the_same_event_does_not_lead_to_a_third_cut() {
    let extra = json!({ "floor": null, "cooldown": { "feedback_delay": secs(30.0) } });
    let loads = [150.0, 400.0, 400.0, 1500.0, 1500.0, 9000.0];
    let mut sim = controller(load_limit(json!({})), 1000.0, extra, 3.0);
    sim.run(27.0, |t, rate, dt| {
        let window = (t / 3.0) as usize;
        with_load(rate, dt, loads[window.min(loads.len() - 1)])
    });
    let backoffs = state(&sim, "netanvil_arbiter_backoffs_total");
    assert_eq!(backoffs, Some(2.0));
}

#[test]
fn a_hard_cut_is_for_all_of_the_trouble_even_if_smoothing_hides_a_part() {
    // Smoothed, 1000 is 369 at first.
    let limit = json!({ "smoother": { "type": "Ema", "alpha": 0.3 } });
    let extra = json!({ "floor": null, "cooldown": { "feedback_delay": secs(30.0) } });
    let mut sim = controller(load_limit(limit), 1000.0, extra, 3.0);
    sim.run(45.0, |t, rate, dt| {
        with_load(rate, dt, if t < 27.0 { 98.0 } else { 1000.0 })
    });
    let backoffs = state(&sim, "netanvil_arbiter_backoffs_total");
    assert_eq!(backoffs, Some(1.0));
}

#[test]
fn there_is_no_other_cut_when_only_the_smoothing_remembers_the_trouble() {
    let limit = json!({ "smoother": { "type": "Ema", "alpha": 0.1 } });
    let extra = json!({ "floor": null, "cooldown": { "feedback_delay": secs(3.0) } });
    assert_eq!(cuts_with_loads(limit, extra, &[900.0, 50.0]), 1);
}

#[test]
fn a_metric_that_was_bad_at_the_last_cut_did_not_get_worse_since() {
    let limit = |name: &str| {
        let smoother = json!({ "smoother": { "type": "None" } });
        threshold(name, json!({ "name": name }), 100.0, smoother)
    };
    let extra = json!({ "floor": null, "cooldown": { "feedback_delay": secs(30.0) } });
    for names in [["load", "other"], ["other", "load"]] {
        let limits = json!([limit(names[0]), limit(names[1])]);
        let mut sim = controller(limits, 1000.0, extra.clone(), 3.0);
        let run = sim.run(27.0, |_, rate, dt| {
            let mut m = with_load(rate, dt, 400.0);
            m.external_signals.push(("other".into(), 900.0));
            m
        });
        assert_eq!(number_of_cuts(&run), 1, "{names:?}");
    }
}

#[test]
fn failures_before_a_cut_do_not_cause_another() {
    let mut c = threshold("x", json!("TimeoutFraction"), 0.01, json!({}));
    c["smoother"] = json!({ "type": "None" });
    // Few requests, so that the ones after the cut do not outweigh the failures.
    let mut sim = controller(json!([c]), 10.0, json!({}), 3.0);
    let run = sim.run(30.0, |t, rate, dt| {
        let mut m = window(rate, dt);
        if t == 0.0 {
            m.timeout_count = m.total_requests / 2;
            m.unanswered_count = m.timeout_count;
        }
        m
    });
    assert_eq!(number_of_cuts(&run), 1);
    assert_eq!(lowest(&run), 5.0);
}

#[test]
fn a_target_that_stops_answering_is_noticed_without_in_flight_counts() {
    let run = |initial: f64| {
        let mut sim = controller(json!([]), initial, json!({ "floor": null }), 3.0);
        sim.run(6.0, window_at);
        let before = sim.rate();
        sim.run(60.0, |_, rate, dt| MetricsSummary {
            total_requests: 0,
            in_flight: None,
            ..window(rate, dt)
        });
        sim.rate() / before
    };
    assert!(run(100.0) < 0.6);
    // Nothing completing is no surprise if hardly anything was sent.
    assert_eq!(run(1.0), 1.0);
}

fn window_at(_: f64, rate: f64, dt: f64) -> MetricsSummary {
    window(rate, dt)
}

#[test]
fn a_floor_that_does_not_hold_is_given_up_for_good() {
    let extra = json!({ "cooldown": { "feedback_delay": secs(9.0) } });
    let mut sim = controller(load_limit(json!({})), 1000.0, extra, 3.0);
    sim.run(60.0, |_, rate, dt| with_load(rate, dt, 97.0));
    assert_eq!(
        state(&sim, "netanvil_arbiter_floor_requests_per_second"),
        Some(800.0)
    );
    let run = sim.run(60.0, |_, rate, dt| with_load(rate, dt, 130.0));
    // 0.9 * 0.9 is just above the floor; the third cut stops at it.
    let levels: Vec<f64> = run
        .iter()
        .map(|p| p.1.round())
        .fold(Vec::new(), |mut levels, rate| {
            if levels.last() != Some(&rate) {
                levels.push(rate);
            }
            levels
        });
    assert_eq!(
        levels,
        [1000.0, 900.0, 810.0, 800.0, 720.0, 648.0, 583.0, 525.0]
    );
    assert_eq!(
        state(&sim, "netanvil_arbiter_floor_requests_per_second"),
        None
    );
}

// ---------------------------------------------------------------------------
// How it grows
// ---------------------------------------------------------------------------

#[test]
fn growth_limits_are_per_three_seconds() {
    for dt in [0.5, 1.0, 3.0] {
        let extra = json!({
            "increase": { "type": "Multiplicative", "factor": 2.0 },
            "rate_change_limits": { "max_increase_pct": 0.2 },
        });
        let mut sim = controller(load_limit(json!({})), 1000.0, extra, dt);
        sim.run(6.0, |_, rate, dt| with_load(rate, dt, 10.0));
        assert_between(&format!("dt {dt}"), sim.rate(), 1439.0, 1441.0);
    }
    // Nothing is measured between two updates, so one does not grow more.
    let mut sim = controller(load_limit(json!({})), 1000.0, json!({}), 10.0);
    sim.run(10.0, |_, rate, dt| with_load(rate, dt, 10.0));
    assert_between("one long interval", sim.rate(), 1099.0, 1101.0);
}

#[test]
fn cooldown_follows_the_time_that_recovery_took() {
    let remaining = |violated_secs: f64| {
        let mut sim = controller(
            load_limit(json!({})),
            1000.0,
            json!({ "floor": null, "cooldown": { "recovery_multiplier": 1.5 } }),
            1.0,
        );
        let load = |violated| if violated { 130.0 } else { 97.0 };
        sim.run(violated_secs, |_, r, dt| with_load(r, dt, load(true)));
        sim.run(100.0, |_, r, dt| with_load(r, dt, load(false)));
        sim.run(1.0, |_, r, dt| with_load(r, dt, load(true)));
        state(&sim, "netanvil_arbiter_cooldown_remaining_seconds").unwrap()
    };
    assert_eq!(remaining(20.0), 30.0);
    // At least two ticks, at most a minute.
    assert_eq!(remaining(2.0), 6.0);
    assert_eq!(remaining(90.0), 60.0);
}

#[test]
fn the_rate_that_caused_a_failure_is_remembered() {
    // The metric shows the rate of 9 s ago; the rate has grown by 21% since.
    let extra = json!({ "floor": null, "cooldown": { "feedback_delay": secs(9.0) } });
    let mut sim = controller(load_limit(json!({})), 1000.0, extra, 3.0);
    let run = sim.run(33.0, |t, rate, dt| {
        with_load(rate, dt, if t < 30.0 { 10.0 } else { 130.0 })
    });
    let culprit = run[run.len() - 3].1;
    let failure = state(&sim, "netanvil_arbiter_failure_rate_requests_per_second").unwrap();
    assert_eq!(failure, culprit);
    assert_between("growth since", run[run.len() - 1].1 / failure, 1.2, 1.22);
}

#[test]
fn set_max_rps_raises_the_ceiling() {
    let config = adaptive(1.0, 1000.0, 900.0, load_limit(json!({})), json!({}));
    let mut sim = Loop::new(config, 3.0, 60.0);
    let calm = |_: f64, rate: f64, dt: f64| with_load(rate, dt, 10.0);
    sim.run(60.0, calm);
    assert_eq!(sim.rate(), 1000.0);
    sim.controller
        .apply_update("set_max_rps", &json!({ "max_rps": 1500.0 }))
        .unwrap();
    assert_eq!(
        state(&sim, "netanvil_arbiter_ceiling_requests_per_second"),
        Some(1500.0)
    );
    sim.run(60.0, calm);
    assert_eq!(sim.rate(), 1500.0);
}

// ---------------------------------------------------------------------------
// Limits from a baseline
// ---------------------------------------------------------------------------

#[test]
fn a_tiny_baseline_is_raised_to_the_floor() {
    for (baseline_ms, floor_ms, limit_ms) in
        [(1.0, None, 12.0), (1.0, Some(2.0), 6.0), (10.0, None, 30.0)]
    {
        let mut rule = json!({ "multiplier": 3.0 });
        if let Some(ms) = floor_ms {
            rule["baseline_floor_ms"] = json!(ms);
        }
        let mut c = threshold(
            "latency",
            json!("LatencyP99"),
            0.0,
            json!({ "threshold_from_baseline": rule }),
        );
        c.as_object_mut().unwrap().remove("threshold");
        let extra = json!({ "warmup": { "rps": 100.0, "duration": secs(10.0) } });
        let mut sim = controller(json!([c]), 100.0, extra, 1.0);
        sim.run(15.0, |_, rate, dt| with_p99(window(rate, dt), baseline_ms));
        assert_eq!(constraint_state(&sim, "limit"), Some(limit_ms));
    }
}

#[test]
fn a_baseline_is_not_taken_from_the_first_windows_after_a_hold() {
    let mut c = threshold(
        "latency",
        json!("LatencyP99"),
        0.0,
        json!({ "threshold_from_baseline": { "multiplier": 3.0 } }),
    );
    c.as_object_mut().unwrap().remove("threshold");
    let extra = json!({
        "warmup": { "rps": 100.0, "duration": secs(10.0) },
        "cooldown": { "feedback_delay": secs(20.0) },
    });
    let mut sim = controller(json!([c]), 100.0, extra, 1.0);
    sim.controller.resume_from(5000.0);
    let mut returned = None;
    sim.run(80.0, |t, rate, dt| {
        if rate <= 100.0 {
            returned.get_or_insert(t);
        }
        // Slow until 15 s after the rate is back.
        let slow = returned.map_or(true, |since| t - since < 15.0);
        with_p99(window(rate, dt), if slow { 200.0 } else { 10.0 })
    });
    assert_eq!(constraint_state(&sim, "limit"), Some(30.0));
}

// ---------------------------------------------------------------------------
// Changing a setpoint while it runs
// ---------------------------------------------------------------------------

#[test]
fn measured_gains_never_rise_with_the_target_and_given_ones_stay() {
    let set_target = |sim: &mut Loop, target: f64| {
        sim.controller
            .apply_update("constraint.pid.set_target", &json!({ "target": target }))
            .unwrap();
    };
    let gains = |sim: &Loop| {
        (
            constraint_state(sim, "kp").unwrap(),
            constraint_state(sim, "ki_per_s").unwrap(),
        )
    };
    let c = json!([setpoint(json!("LatencyP99"), 100.0, json!({}))]);
    let mut sim = controller(c, 700.0, json!({}), 1.0);
    let mut target = Lagged::new(1.0, 0.0, 0.0);
    sim.run(200.0, |_, rate, dt| {
        with_p99(window(rate, dt), target.step(rate, dt))
    });
    let (kp, ki) = gains(&sim);
    // Closer to its capacity, a queue reacts more strongly to the rate.
    set_target(&mut sim, 400.0);
    assert_eq!(gains(&sim), (kp / 4.0, ki / 4.0));
    set_target(&mut sim, 200.0);
    assert_eq!(gains(&sim), (kp / 2.0, ki / 2.0));
    for lower in [100.0, 50.0] {
        set_target(&mut sim, lower);
        assert_eq!(gains(&sim), (kp, ki));
    }

    let mut sim = controller(load_target(0.3, 0.02), 700.0, json!({}), 1.0);
    set_target(&mut sim, 200.0);
    assert_eq!(gains(&sim), (0.3, 0.02));
}

#[test]
fn changing_target_or_gains_does_not_make_the_rate_jump() {
    let settled = |smoother: Value| {
        let mut c = load_target(0.5, 0.0001);
        c[0]["smoother"] = smoother;
        let mut sim = controller(c, 1000.0, json!({}), 3.0);
        sim.run(30.0, |_, rate, dt| with_load(rate, dt, 90.0));
        sim
    };
    for (action, params) in [
        ("set_target", json!({ "target": 200.0 })),
        ("set_target", json!({ "target": 60.0 })),
        (
            "set_gains",
            json!({ "kp": 5.0, "ki_per_s": 0.0001, "kd_s": 0.0 }),
        ),
    ] {
        let mut sim = settled(json!({ "type": "None" }));
        let before = sim.rate();
        sim.controller
            .apply_update(&format!("constraint.pid.{action}"), &params)
            .unwrap();
        sim.run(3.0, |_, rate, dt| with_load(rate, dt, 90.0));
        let step = sim.rate() / before;
        assert_between(&format!("{action} {params}: step"), step, 0.999, 1.001);
    }
    // The smoother does not mix values relative to different targets.
    let mut sim = settled(json!({ "type": "Ema", "alpha": 0.3 }));
    sim.controller
        .apply_update("constraint.pid.set_target", &json!({ "target": 200.0 }))
        .unwrap();
    sim.run(3.0, |_, rate, dt| with_load(rate, dt, 90.0));
    let smoothed = constraint_state(&sim, "smoothed").unwrap();
    assert_between("smoothed", smoothed, 89.9, 90.1);
}

#[test]
fn a_long_gap_is_not_integrated_in_full() {
    let mut sim = controller(load_target(0.0, 0.01), 1000.0, json!({}), 1.0);
    sim.run(5.0, |_, rate, dt| with_load(rate, dt, 100.0));
    let load = |t| (t >= 65.0).then_some(150.0);
    sim.run(61.0, |t, rate, dt| with_load(rate, dt, load(t)));
    // 9 s of an error of 50%, not 60 s.
    assert_between("change", (sim.rate() / 1000.0).ln(), -0.046, -0.044);
}

/// The later cuts of an episode happen at rates that did not cause it.
#[test]
fn a_failure_counts_once_however_many_cuts_it_takes() {
    let extra = json!({
        "floor": null,
        "cooldown": { "feedback_delay": secs(3.0) },
        "increase": {
            "type": "Multiplicative",
            "congestion_avoidance": { "failure_rate_alpha": 0.5 },
        },
    });
    let mut sim = controller(load_limit(json!({})), 1000.0, extra, 3.0);
    let mut fail_at = |rate: f64, windows: f64| {
        sim.controller.resume_from(rate);
        sim.run(9.0, |_, rate, dt| with_load(rate, dt, 97.0));
        let run = sim.run(3.0 * windows, |_, rate, dt| with_load(rate, dt, 130.0));
        let failure = state(&sim, "netanvil_arbiter_failure_rate_requests_per_second");
        sim.run(9.0, |_, rate, dt| with_load(rate, dt, 97.0));
        (number_of_cuts(&run), failure.unwrap())
    };
    assert_eq!(fail_at(1000.0, 6.0), (5, 1000.0));
    assert_eq!(fail_at(1080.0, 6.0), (5, 1040.0));
    assert_eq!(fail_at(1000.0, 6.0), (5, 1020.0), "another episode");
}

// ---------------------------------------------------------------------------
// The first window after a command
// ---------------------------------------------------------------------------

/// Load and p99 in milliseconds.
type Answers = (f64, f64);

/// Seconds from a command that lowers the rate until the first cut. The first window
/// after the command is `first`, the later ones are as `then` says for their number.
fn cut_after_command(
    delay: Option<f64>,
    first: Answers,
    then: impl Fn(usize) -> Answers,
) -> Option<f64> {
    let cooldown = delay.map_or(json!({}), |delay| json!({ "feedback_delay": secs(delay) }));
    let extra = json!({ "floor": null, "cooldown": cooldown });
    let mut sim = controller(load_limit(json!({})), 1000.0, extra, 3.0);
    let answers = |rate, dt, (load, ms)| with_p99(with_load(rate, dt, load), ms);
    sim.run(30.0, |_, rate, dt| answers(rate, dt, (97.0, 10.0)));
    let params = json!({ "max_rps": 200.0 });
    sim.controller.apply_update("set_max_rps", &params).unwrap();
    let start = sim.time;
    let run = sim.run(60.0, |t, rate, dt| {
        let answers_of = match ((t - start) / dt).round() as usize {
            0 => first,
            window => then(window),
        };
        answers(rate, dt, answers_of)
    });
    time_to_cut(&run, start)
}

#[test]
fn how_long_a_wait_for_a_command_is_depends_on_how_the_target_was() {
    let slow = |_| (130.0, 20_000.0);
    // All was well, so there are no old requests that get slower and slower.
    assert_eq!(cut_after_command(None, (97.0, 10.0), slow), Some(6.0));
    // There may be a queue of them.
    assert_eq!(cut_after_command(None, (130.0, 10.0), slow), Some(24.0));
}

#[test]
fn a_wait_for_a_command_that_is_over_does_not_begin_again() {
    let then = |window| match window {
        1..=3 => (97.0, 10.0),
        _ => (130.0, 20_000.0),
    };
    let first = (130.0, 10.0);
    // The first bad window ends 15 s after the command. With a latency of 20 s, the
    // wait would not be over if it still followed the latency.
    assert_eq!(cut_after_command(None, first, then), Some(15.0));
}

#[test]
fn much_worse_than_at_a_command_is_news_only_if_the_target_was_fine() {
    let then = |_| (400.0, 10.0);
    let cut_after = |first| cut_after_command(Some(30.0), (first, 10.0), then);
    assert_eq!(cut_after(97.0), Some(9.0), "after two bad windows");
    assert_eq!(cut_after(130.0), Some(30.0), "maybe the old requests");
}

// ---------------------------------------------------------------------------
// Autotuning is interrupted
// ---------------------------------------------------------------------------

/// Autotuned loop on `load`, in the middle of its step test.
fn testing(target: &mut Lagged) -> Loop {
    let mut c = setpoint(json!({ "name": "load" }), 100.0, json!({}));
    c["smoother"] = json!({ "type": "None" });
    let mut sim = controller(json!([c]), 900.0, json!({}), 1.0);
    let run = sim.run(18.0, |_, rate, dt| {
        with_load(rate, dt, target.step(rate, dt))
    });
    let base = run[8].1;
    assert!(sim.rate() < base * 0.9, "not stepped: {:.0}", sim.rate());
    sim
}

#[test]
fn a_step_test_starts_over_after_the_signal_was_lost() {
    let mut target = Lagged::new(1.0, 0.0, 0.0);
    let mut sim = testing(&mut target);
    sim.run(20.0, |_, rate, dt| with_load(rate, dt, None));
    sim.run(12.0, |_, rate, dt| {
        with_load(rate, dt, target.step(rate, dt))
    });
    assert_eq!(constraint_state(&sim, "tuning"), Some(1.0), "stale test");
    sim.run(100.0, |_, rate, dt| {
        with_load(rate, dt, target.step(rate, dt))
    });
    assert_eq!(constraint_state(&sim, "tuning"), Some(0.0));
    assert_between("rate", sim.rate(), 980.0, 1020.0);
}

#[test]
fn a_step_test_starts_over_for_a_new_target() {
    let mut target = Lagged::new(1.0, 0.0, 0.0);
    let mut sim = testing(&mut target);
    sim.controller
        .apply_update("constraint.pid.set_target", &json!({ "target": 95.0 }))
        .unwrap();
    sim.run(12.0, |_, rate, dt| {
        with_load(rate, dt, target.step(rate, dt))
    });
    assert_eq!(constraint_state(&sim, "tuning"), Some(1.0), "stale test");
    sim.run(150.0, |_, rate, dt| {
        with_load(rate, dt, target.step(rate, dt))
    });
    assert_between("rate", sim.rate(), 930.0, 970.0);
}

/// Autotuning on its way to `load` = 100, where it has seen only `load` so far.
fn approaching(load: f64, smoother: Value) -> Loop {
    let mut c = setpoint(json!({ "name": "load" }), 100.0, json!({}));
    c["smoother"] = smoother;
    let mut sim = controller(json!([c]), 1000.0, json!({ "floor": null }), 3.0);
    let run = sim.run(15.0, |_, rate, dt| with_load(rate, dt, load));
    assert!(sim.rate() > run[4].1 * 1.05, "it does not grow: {run:?}");
    sim
}

#[test]
fn an_overshoot_that_smoothing_hides_is_cut_at_once() {
    let rate_after = |load| {
        let mut sim = approaching(20.0, json!({ "type": "Ema", "alpha": 0.3 }));
        let before = sim.rate();
        sim.run(3.0, |_, rate, dt| with_load(rate, dt, load));
        sim.rate() / before
    };
    // Smoothed, this is 92.
    let cut = rate_after(260.0);
    assert!(cut < 0.7, "{cut}");
    // This may be noise, and a step test begins.
    assert_eq!(rate_after(140.0), 1.0);
}

#[test]
fn there_is_no_step_test_where_the_last_one_showed_nothing() {
    let mut sim = approaching(60.0, json!({ "type": "None" }));
    // One bad window begins a test, in which the load does not depend on the rate.
    sim.run(3.0, |_, rate, dt| with_load(rate, dt, 105.0));
    let base = sim.rate();
    let mut stepped = false;
    while !stepped || sim.rate() < base {
        assert!(sim.time < 600.0, "the test does not end");
        sim.run(3.0, |_, rate, dt| with_load(rate, dt, 60.0));
        stepped |= sim.rate() < base;
    }
    // This is near enough to the target for a test, which begins with a constant rate.
    let run = sim.run(60.0, |_, rate, dt| with_load(rate, dt, 90.0));
    let grows = run.windows(2).take_while(|w| w[1].1 > w[0].1).count();
    let grown = run[grows].1 / base;
    assert!(grown > 1.3, "only {grown:.2} times: {run:?}");
}

// ---------------------------------------------------------------------------
// After a hold
// ---------------------------------------------------------------------------

/// A loop that has just cut the rate and waits a minute for the effect.
fn just_cut(constraint: Value) -> Loop {
    let extra = json!({ "floor": null, "cooldown": { "feedback_delay": secs(60.0) } });
    let mut sim = controller(load_limit(constraint), 1000.0, extra, 1.0);
    sim.run(30.0, |_, rate, dt| with_load(rate, dt, 97.0));
    let run = sim.run(20.0, |_, rate, dt| with_load(rate, dt, 130.0));
    assert_eq!(number_of_cuts(&run), 1);
    sim
}

#[test]
fn a_cut_before_a_hold_has_no_consequences_after_it() {
    // Growth is not suppressed any more (but slow this close to the failure).
    let mut sim = just_cut(json!({}));
    sim.controller.resume_from(1000.0);
    sim.run(3.0, |_, rate, dt| with_load(rate, dt, 10.0));
    assert!(sim.rate() >= 1005.0, "{:.0}", sim.rate());
    // A new violation does not wait for the effect of the old cut.
    let mut sim = just_cut(json!({}));
    let resumed = sim.time;
    sim.controller.resume_from(1000.0);
    let run = sim.run(10.0, |_, rate, dt| with_load(rate, dt, 130.0));
    assert_eq!(time_to_cut(&run, resumed), Some(1.0));
    // Nor has it lasted since before the hold.
    let mut sim = just_cut(json!({ "persistence": 3 }));
    let resumed = sim.time;
    sim.controller.resume_from(1000.0);
    let run = sim.run(10.0, |_, rate, dt| with_load(rate, dt, 130.0));
    assert_eq!(time_to_cut(&run, resumed), Some(7.0));
}

#[test]
fn an_unfinished_descent_ends_with_a_hold() {
    // A cut to half at 10% per 3 s.
    let extra = json!({ "floor": null, "rate_change_limits": { "max_decrease_pct": 0.1 } });
    let mut sim = controller(load_limit(json!({})), 1000.0, extra, 3.0);
    sim.run(3.0, |_, rate, dt| with_load(rate, dt, 400.0));
    assert_between("on the way", sim.rate(), 890.0, 910.0);
    sim.controller.resume_from(1000.0);
    sim.run(6.0, |_, rate, dt| with_load(rate, dt, 97.0));
    assert_eq!(sim.rate(), 1000.0);
}

#[test]
fn a_hold_does_not_prove_a_rate_or_blame_an_earlier_one() {
    let floor = "netanvil_arbiter_floor_requests_per_second";
    let mut sim = controller(load_limit(json!({})), 1000.0, json!({}), 3.0);
    sim.run(9.0, |_, rate, dt| with_load(rate, dt, 97.0));
    assert_eq!(state(&sim, floor), None);
    sim.controller.resume_from(2000.0);
    sim.run(3.0, |_, rate, dt| with_load(rate, dt, 97.0));
    assert_eq!(state(&sim, floor), None, "needs new windows");
    sim.run(9.0, |_, rate, dt| with_load(rate, dt, 97.0));
    assert_eq!(state(&sim, floor), Some(1600.0));

    let extra = json!({ "cooldown": { "feedback_delay": secs(30.0) } });
    let mut sim = controller(load_limit(json!({})), 1000.0, extra, 3.0);
    sim.run(30.0, |_, rate, dt| with_load(rate, dt, 97.0));
    sim.controller.resume_from(300.0);
    sim.run(3.0, |_, rate, dt| with_load(rate, dt, 130.0));
    assert_eq!(
        state(&sim, "netanvil_arbiter_failure_rate_requests_per_second"),
        Some(300.0)
    );
}

#[test]
fn a_signal_is_not_stale_because_of_a_hold() {
    let metric = json!({ "name": "load", "on_missing": "Backoff" });
    let c = load_limit(json!({ "metric": metric }));
    let mut sim = controller(c, 1000.0, json!({}), 1.0);
    sim.run(5.0, |_, rate, dt| with_load(rate, dt, 97.0));
    sim.clock.advance(Duration::from_secs(100));
    let resumed = sim.time;
    sim.controller.resume_from(1000.0);
    let run = sim.run(30.0, |_, rate, dt| with_load(rate, dt, None));
    let cut = time_to_cut(&run, resumed).expect("stale in the end");
    assert_between("first cut", cut, 9.0, 11.0);
}

#[test]
fn failures_before_a_hold_do_not_count_after_it() {
    let rate_after = |hold: bool| {
        let mut c = threshold("x", json!("TimeoutFraction"), 0.01, json!({}));
        c["smoother"] = json!({ "type": "None" });
        let mut sim = controller(json!([c]), 10.0, json!({}), 3.0);
        // One of 30: not a violation yet, but a reason not to grow.
        sim.run(3.0, |_, rate, dt| MetricsSummary {
            timeout_count: 1,
            ..window(rate, dt)
        });
        assert_eq!(sim.rate(), 10.0);
        if hold {
            sim.controller.resume_from(10.0);
        }
        sim.run(3.0, window_at);
        sim.rate()
    };
    assert_eq!(rate_after(false), 10.0);
    assert!(rate_after(true) > 10.5);
}

// ---------------------------------------------------------------------------
// Autotuning with unknown delays
// ---------------------------------------------------------------------------

#[test]
fn cuts_after_an_overshoot_become_rarer() {
    // The load stays high whatever the rate is, as if the delay were endless.
    let mut c = setpoint(json!({ "name": "load" }), 100.0, json!({}));
    c["smoother"] = json!({ "type": "None" });
    let mut sim = controller(json!([c]), 100_000.0, json!({ "floor": null }), 3.0);
    let run = sim.run(400.0, |_, rate, dt| with_load(rate, dt, 250.0));
    let cuts: Vec<f64> = run
        .windows(2)
        .filter(|w| w[1].1 < w[0].1 * 0.99)
        .map(|w| w[0].0)
        .collect();
    let waits: Vec<f64> = cuts.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(waits.len() >= 4, "{cuts:?}");
    assert!(waits.windows(2).all(|w| w[1] >= w[0] * 1.2), "{waits:?}");
}

#[test]
fn a_target_that_did_not_respond_in_time_is_assumed_to_be_slow() {
    let mut c = setpoint(json!({ "name": "load" }), 100.0, json!({}));
    c["smoother"] = json!({ "type": "None" });
    let mut sim = controller(json!([c]), 1000.0, json!({}), 3.0);
    sim.run(15.0, |_, rate, dt| with_load(rate, dt, 40.0));
    sim.run(200.0, |_, rate, dt| with_load(rate, dt, 95.0));
    assert_eq!(constraint_state(&sim, "tuning"), Some(0.0));
    // Integral gain for a dead time of half the 36 s that it was given, plus
    // the interval, and a strong reaction (5).
    let ki = constraint_state(&sim, "ki_per_s").unwrap();
    assert_between("assumed dead time", 1.0 / (10.0 * ki), 18.0, 27.0);
}
