//! Throwaway experiments for the assessment of the rate control. Not for main.
//!
//! Run one with
//! `cargo test --locked -p netanvil-core --test scratch_rate_control <name> -- --nocapture`.

mod control_sim;

use std::sync::Arc;
use std::time::Duration;

use control_sim::queue::{during, RequestQueue};
use control_sim::*;
use netanvil_core::{build_rate_controller, Clock, ControlTiming, TestClock};
use netanvil_types::{MetricsSummary, RateConfig};
use serde_json::{json, Value};

/// A loop that writes the control trace to `trace`, if given.
fn traced(config: Value, dt: f64, test_secs: f64, trace: Option<&str>) -> Loop {
    let config: RateConfig = serde_json::from_value(config).expect("config");
    let clock = Arc::new(TestClock::new());
    let controller = build_rate_controller(
        &config,
        &ControlTiming {
            control_interval: Duration::from_secs_f64(dt),
            metrics_delay: Duration::ZERO,
            request_timeout: Duration::from_secs(30),
            test_duration: Duration::from_secs_f64(test_secs),
        },
        clock.now(),
        clock.clone(),
        trace,
    )
    .expect("valid config");
    Loop {
        controller,
        clock,
        dt,
        time: 0.0,
    }
}

fn scratch(name: &str) -> String {
    let dir = std::env::var("SCRATCH_OUT").unwrap_or_else(|_| "/tmp/scratch-rate-control".into());
    std::fs::create_dir_all(&dir).unwrap();
    format!("{dir}/{name}")
}

fn p99_ms(s: &MetricsSummary) -> f64 {
    s.latency_of_all.p99_ns.unwrap_or(0) as f64 / 1e6
}

/// One line per window: what the controller saw and did.
fn show(sim: &Loop, before: f64, s: &MetricsSummary) -> String {
    let info = sim.controller.controller_info();
    let states: Vec<String> = info.params["constraints"]
        .as_array()
        .map(|all| {
            all.iter()
                .map(|c| {
                    let sev = c["state"]["severity"].as_f64().unwrap_or(0.0);
                    format!("{}={sev:.2}", c["id"].as_str().unwrap_or("?"))
                })
                .collect()
        })
        .unwrap_or_default();
    format!(
        "t={:6.0} rate {:8.1} -> {:8.1} by {:<15} done={:5} unans={:4} drops={:4} p99={:8.1} cool={:5.1} | {}",
        sim.time,
        before,
        sim.rate(),
        sim.controller.last_binding().unwrap_or("-"),
        s.total_requests,
        s.unanswered_count,
        s.in_flight_drops,
        p99_ms(s),
        info.params["cooldown_remaining_secs"].as_f64().unwrap_or(0.0),
        states.join(" "),
    )
}

/// Run on a queue, printing the windows from `show_from` to `show_to`.
fn run_queue(
    sim: &mut Loop,
    queue: &mut RequestQueue,
    secs: f64,
    (show_from, show_to): (f64, f64),
) -> Run {
    (0..(secs / sim.dt).round() as usize)
        .map(|_| {
            let rate = sim.rate();
            let summary = queue.window(rate, sim.dt);
            sim.time += sim.dt;
            sim.clock.advance(Duration::from_secs_f64(sim.dt));
            sim.controller.update(&summary);
            if sim.time > show_from && sim.time <= show_to {
                eprintln!("{}", show(sim, rate, &summary));
            }
            (sim.time, rate)
        })
        .collect()
}

fn mean(run: &[(f64, f64)]) -> f64 {
    run.iter().map(|s| s.1).sum::<f64>() / run.len().max(1) as f64
}

fn p99_setpoint(target_ms: f64, gains: Value) -> Value {
    by_default(setpoint(json!("LatencyP99"), target_ms, gains))
}

/// What `--latency-limit` builds, as in `control_sim`, with the bounds of `by_default`.
fn p99_limit(limit_ms: f64) -> Value {
    latency_limit(limit_ms, 10_000.0, json!({}))
}

struct Hang {
    before: f64,
    lowest: f64,
    /// Seconds from the end of the hang until the rate is back at 90% of `before`
    /// for the first time.
    back_after: f64,
    mean_after: f64,
}

/// A pool of 1000 rps that does not answer for `hang` seconds from `at` on.
fn hang_once(config: Value, dt: f64, seed: u64, at: f64, hang: f64, show: bool) -> Hang {
    let mut queue = RequestQueue::pool(seed);
    queue.servers = during(at, at + hang, 0.0, 20.0);
    let total = at + 900.0;
    let mut sim = traced(config, dt, total, None);
    let window = if show { (at - 9.0, at + 120.0) } else { (0.0, 0.0) };
    let run = run_queue(&mut sim, &mut queue, total, window);
    let before = mean(&run[((at - 60.0) / dt) as usize..(at / dt) as usize]);
    let later = after(&run, at + hang);
    let lowest = lowest(later);
    // The first time it is back at 90% after its lowest point.
    let bottom = later.iter().position(|s| s.1 == lowest).unwrap_or(0);
    let back = later[bottom..].iter().find(|s| s.1 >= 0.9 * before);
    let back_after = match (lowest >= 0.9 * before, back) {
        (true, _) => 0.0,
        (false, Some(s)) => s.0 - dt - (at + hang),
        (false, None) => f64::INFINITY,
    };
    Hang {
        before,
        lowest,
        back_after,
        mean_after: mean(later),
    }
}

fn configs() -> Vec<(&'static str, Value)> {
    vec![
        ("threshold p99 < 100 ms", p99_limit(100.0)),
        (
            "setpoint p99 = 100 ms, kp 0.05 ki 0.005",
            p99_setpoint(100.0, json!({ "kp": 0.05, "ki_per_s": 0.005 })),
        ),
        (
            "setpoint p99 = 100 ms, kp 0.1 ki 0.05",
            p99_setpoint(100.0, json!({ "kp": 0.1, "ki_per_s": 0.05 })),
        ),
        ("setpoint p99 = 100 ms, autotuned", p99_setpoint(100.0, json!({}))),
    ]
}

/// Open fault A: how long it takes to come back after a hang of 5 s.
#[test]
fn fault_a_recovery_after_a_hang() {
    for (name, config) in configs() {
        for dt in [1.0, 3.0] {
            let mut all = Vec::new();
            for seed in 1..=3 {
                let h = hang_once(config.clone(), dt, seed, 1500.0, 5.0, false);
                all.push(h);
            }
            let line: Vec<String> = all
                .iter()
                .map(|h| {
                    format!(
                        "before {:.0}, lowest {:.0}, back after {:.0} s, mean after {:.0}",
                        h.before, h.lowest, h.back_after, h.mean_after
                    )
                })
                .collect();
            println!("{name}, interval {dt} s:\n    {}", line.join("\n    "));
        }
    }
}

/// The windows around the hang, for the walk through a decision.
#[test]
fn fault_a_windows() {
    let which = std::env::var("CASE").ok().and_then(|c| c.parse().ok()).unwrap_or(0);
    let (name, config) = configs().swap_remove(which);
    eprintln!("{name}");
    hang_once(config, 3.0, 1, 1500.0, 5.0, true);
}

/// Open fault B: a target that hangs again and again.
fn hang_repeatedly(config: Value, dt: f64, seed: u64, every: f64, hang: f64, show: (f64, f64)) -> f64 {
    let mut queue = RequestQueue::pool(seed);
    queue.servers = Box::new(move |t| {
        if t >= 600.0 && (t - 600.0) % every < hang {
            0.0
        } else {
            20.0
        }
    });
    let total = 2400.0;
    let mut sim = traced(config, dt, total, None);
    let run = run_queue(&mut sim, &mut queue, total, show);
    mean(after(&run, 900.0))
}

#[test]
fn fault_b_repeated_hangs() {
    for (name, config) in configs() {
        for every in [60.0, 120.0, 300.0] {
            let rates: Vec<String> = (1..=3)
                .map(|seed| format!("{:.0}", hang_repeatedly(config.clone(), 3.0, seed, every, 5.0, (0.0, 0.0))))
                .collect();
            println!("{name}, 5 s hang every {every} s: mean rate after 900 s: {}", rates.join(", "));
        }
    }
}

#[test]
fn fault_b_windows() {
    let which = std::env::var("CASE").ok().and_then(|c| c.parse().ok()).unwrap_or(0);
    let (name, config) = configs().swap_remove(which);
    eprintln!("{name}");
    hang_repeatedly(config, 3.0, 1, 120.0, 5.0, (590.0, 800.0));
}

/// Fault B in isolation: after an outage that made the latency infinite, how long
/// does a later, severe violation of the latency limit wait for its first cut?
#[test]
fn fault_b_first_cut_of_a_later_violation() {
    for with_earlier_outage in [false, true] {
        let mut sim = traced(p99_limit(100.0), 3.0, 3000.0, None);
        let mut target = Queue::new(5.0);
        target.timeout_s = 5.0;
        // An outage that ends in timeouts, long over when the second violation comes.
        let capacity = |t: f64| match t {
            t if with_earlier_outage && (300.0..330.0).contains(&t) => 20.0,
            t if t >= 900.0 => 400.0,
            _ => 20_000.0,
        };
        let mut first_cut = None;
        let mut before = 0.0;
        for _ in 0..400 {
            let rate = sim.rate();
            let summary = target.step(rate.min(1500.0), capacity(sim.time), sim.dt);
            sim.time += sim.dt;
            sim.clock.advance(Duration::from_secs_f64(sim.dt));
            sim.controller.update(&summary);
            if sim.time > 880.0 && sim.time < 990.0 {
                eprintln!("{}", show(&sim, rate, &summary));
            }
            if sim.time <= 900.0 {
                before = sim.rate();
            } else if first_cut.is_none() && sim.rate() < 0.95 * before {
                first_cut = Some(sim.time - 900.0);
            }
        }
        println!(
            "earlier outage: {with_earlier_outage}; rate before {before:.0}; first cut {:?} s after the capacity fell",
            first_cut
        );
    }
}

// ---------------------------------------------------------------------------
// The three decisions of question 2, with the control trace
// ---------------------------------------------------------------------------

/// Summarize what the JSONL trace says about the ticks from `from` to `to`.
fn print_trace(path: &str, from: u64, to: u64) {
    let text = std::fs::read_to_string(path).unwrap();
    for line in text.lines() {
        let v: Value = serde_json::from_str(line).unwrap();
        let tick = v["tick"].as_u64().unwrap();
        if tick < from || tick > to {
            continue;
        }
        let mut slim = v.clone();
        slim.as_object_mut().unwrap().remove("metrics");
        eprintln!("{slim}");
    }
}

#[test]
fn decision_first_violation() {
    let path = scratch("first_violation.jsonl");
    let _ = std::fs::remove_file(&path);
    let mut sim = traced(p99_limit(100.0), 3.0, 600.0, Some(&path));
    let mut queue = RequestQueue::pool(1);
    run_queue(&mut sim, &mut queue, 240.0, (0.0, 240.0));
    sim.controller.finish().unwrap();
    print_trace(&path, 1, 80);
}

#[test]
fn decision_hang() {
    let path = scratch("hang.jsonl");
    let _ = std::fs::remove_file(&path);
    let mut queue = RequestQueue::pool(1);
    queue.servers = during(600.0, 605.0, 0.0, 20.0);
    let mut sim = traced(p99_limit(100.0), 3.0, 1500.0, Some(&path));
    run_queue(&mut sim, &mut queue, 720.0, (590.0, 720.0));
    sim.controller.finish().unwrap();
    print_trace(&path, 198, 215);
}

#[test]
fn decision_command_during_a_cut() {
    let path = scratch("command.jsonl");
    let _ = std::fs::remove_file(&path);
    // The limits spread a cut over several windows, so that a command can come
    // in between.
    let mut config = p99_limit(100.0);
    config["rate_change_limits"] = json!({ "max_increase_pct": 0.2, "max_decrease_pct": 0.1 });
    let mut sim = traced(config, 3.0, 1500.0, Some(&path));
    let mut target = Queue::new(5.0);
    let capacity = |t: f64| if t < 300.0 { 5000.0 } else { 1000.0 };
    let mut commanded = false;
    for _ in 0..140 {
        let rate = sim.rate();
        let cutting = sim.controller.controller_info().params["in_cooldown"] == json!(true);
        if !commanded && sim.time > 300.0 && cutting {
            // A third into the next window, the user lowers the highest rate.
            commanded = true;
            let cap = capacity(sim.time);
            sim.run_with_command(1.0 / 3.0, &mut target, [cap, cap], |sim| {
                let max = (sim.rate() * 0.8).round();
                let answer = sim
                    .controller
                    .apply_update("set_max_rps", &json!({ "max_rps": max }));
                eprintln!(
                    "  command at t={:.0}: set_max_rps {max} -> {answer:?}, rate now {:.1}",
                    sim.time + 1.0,
                    sim.rate()
                );
                sim.rate()
            });
            eprintln!(
                "t={:6.0} rate {:8.1} -> {:8.1} by {:?} (window with the command)",
                sim.time,
                rate,
                sim.rate(),
                sim.controller.last_binding()
            );
            continue;
        }
        let summary = target.step(rate, capacity(sim.time), sim.dt);
        sim.time += sim.dt;
        sim.clock.advance(Duration::from_secs_f64(sim.dt));
        sim.controller.update(&summary);
        if sim.time > 290.0 {
            eprintln!("{}", show(&sim, rate, &summary));
        }
    }
    sim.controller.finish().unwrap();
    print_trace(&path, 100, 112);
}

// ---------------------------------------------------------------------------
// A transition that nobody seems to have intended
// ---------------------------------------------------------------------------

fn state_of(sim: &Loop, id: &str, name: &str) -> Option<f64> {
    let info = sim.controller.controller_info();
    info.params["constraints"]
        .as_array()?
        .iter()
        .find(|c| c["id"] == json!(id))?["state"][name]
        .as_f64()
}

fn metric_of(sim: &Loop, name: &str) -> Option<f64> {
    sim.controller
        .controller_state()
        .iter()
        .find(|m| m.name == name)
        .map(|m| m.value)
}

const BACKOFFS: &str = "netanvil_arbiter_backoffs_total";
const FAILURE_RATE: &str = "netanvil_arbiter_failure_rate_requests_per_second";

/// `set_gains` while the autotuning is recovering from an overshoot.
///
/// The command makes the constraint `Tuned`, but the overshoot is not ended, so
/// the constraint reports a violation in every window from then on, whatever the
/// metric says. The arbiter then never ends the episode of violations: it does
/// not learn where the target fails again, nor how long a recovery takes.
///
/// `delay` is the number of windows between the first cut for the overshoot and
/// the command. With enough of them the overshoot is over, and all is well.
///
/// Returns the rate at which the target is believed to fail, 300 s after each of
/// the two later drops of the capacity, and the number of cuts and the highest
/// rate after the last drop.
fn gains_during_an_overshoot(delay: usize, verbose: bool) -> ([Option<f64>; 2], f64, f64) {
    let config = p99_setpoint(100.0, json!({}));
    let mut sim = traced(config, 3.0, 3600.0, None);
    let mut queue = RequestQueue::pool(1);
    // Two later, unrelated violations: the capacity falls from 1000 rps to 500
    // at 1200 s, and to 250 at 2100 s.
    queue.servers = Box::new(|t: f64| match t {
        t if t < 1200.0 => 20.0,
        t if t < 2100.0 => 10.0,
        _ => 5.0,
    });
    let mut overshoot_at = None;
    let mut commanded = false;
    let mut believed = [None; 2];
    let (mut cuts_before, mut highest): (f64, f64) = (0.0, 0.0);
    for _ in 0..1000 {
        let rate = sim.rate();
        let summary = queue.window(rate, sim.dt);
        sim.time += sim.dt;
        sim.clock.advance(Duration::from_secs_f64(sim.dt));
        let backoffs = metric_of(&sim, BACKOFFS).unwrap_or(0.0);
        sim.controller.update(&summary);
        let cut_by_pid = metric_of(&sim, BACKOFFS).unwrap_or(0.0) > backoffs
            && sim.controller.last_binding() == Some("pid");
        let tuning = state_of(&sim, "pid", "tuning") == Some(1.0);
        if overshoot_at.is_none() && cut_by_pid && tuning {
            overshoot_at = Some(sim.time);
        }
        if let Some(at) = overshoot_at {
            if !commanded && sim.time >= at + delay as f64 * sim.dt {
                commanded = true;
                let gains = json!({ "kp": 0.05, "ki_per_s": 0.005, "kd_s": 0.0 });
                let answer = sim.controller.apply_update("constraint.pid.set_gains", &gains);
                if verbose {
                    eprintln!("  t={:.0}: set_gains -> {answer:?}", sim.time);
                }
            }
        }
        if sim.time == 1500.0 {
            believed[0] = metric_of(&sim, FAILURE_RATE);
        }
        if sim.time == 2400.0 {
            believed[1] = metric_of(&sim, FAILURE_RATE);
        }
        if sim.time <= 2100.0 {
            cuts_before = metric_of(&sim, BACKOFFS).unwrap_or(0.0);
        } else {
            highest = highest.max(rate);
        }
        let shown = sim.time < 200.0
            || (sim.time > 1190.0 && sim.time < 1300.0)
            || (sim.time > 2090.0 && sim.time < 2200.0);
        if verbose && shown {
            eprintln!(
                "{} | tuning={:?} failure_rate={:?} backoffs={:?}",
                show(&sim, rate, &summary),
                state_of(&sim, "pid", "tuning"),
                metric_of(&sim, FAILURE_RATE),
                metric_of(&sim, BACKOFFS),
            );
        }
    }
    assert!(commanded, "there was no overshoot to interrupt");
    let cuts = metric_of(&sim, BACKOFFS).unwrap_or(0.0) - cuts_before;
    (believed, cuts, highest)
}

#[test]
fn unintended_gains_during_an_overshoot_windows() {
    let delay = std::env::var("DELAY").ok().and_then(|d| d.parse().ok()).unwrap_or(0);
    let result = gains_during_an_overshoot(delay, true);
    eprintln!("{result:?}");
}

/// The same command, in the window of the first cut for the overshoot and three
/// windows later, when the overshoot is over. In both runs the rate is cut again
/// when the capacity falls to 250 rps, at about 500 rps. Only the second run
/// learns from it where the target fails now.
#[test]
fn unintended_gains_during_an_overshoot() {
    let mut believed_at_the_end = Vec::new();
    for delay in [0, 3] {
        let (believed, cuts, highest) = gains_during_an_overshoot(delay, false);
        println!(
            "set_gains {delay} windows after the cut: failure rate believed after the drop to \
             500 rps: {:?}, after the drop to 250 rps: {:?}; {cuts} cuts after that drop, from \
             at most {highest:.0} rps",
            believed[0].map(f64::round),
            believed[1].map(f64::round),
        );
        assert!(cuts >= 1.0);
        assert!(highest < 600.0);
        believed_at_the_end.push(believed[1].unwrap());
    }
    // During the overshoot: still the rate of the very first failure.
    assert_between("failure rate, stuck", believed_at_the_end[0], 900.0, 1100.0);
    // After it: the rate of the last one.
    assert_between("failure rate, not stuck", believed_at_the_end[1], 400.0, 600.0);
}

// ---------------------------------------------------------------------------
// Fault B: what the direct fixes do to a violation that comes and goes
// ---------------------------------------------------------------------------

/// Number of cuts while a limit is exceeded in `bad` of every `period`
/// windows. The feedback delay is 30 s, so one cut is what the rule of "one cut
/// per feedback delay" allows within the 27 s of this run.
fn cuts_of_a_violation_that_comes_and_goes_in(period: u64, bad: u64) -> usize {
    let smoother = json!({ "smoother": { "type": "None" } });
    let limit = threshold("load", json!({ "name": "load" }), 100.0, smoother);
    let extra = json!({ "floor": null, "cooldown": { "feedback_delay": secs(30.0) } });
    let config = adaptive(1.0, 1_000_000.0, 1000.0, json!([limit]), extra);
    let mut sim = Loop::new(config, 3.0, 1.0);
    let run = sim.run(27.0, |t, rate, dt| {
        let mut m = window(rate, dt);
        let load = if ((t / 3.0).round() as u64) % period < bad { 150.0 } else { 50.0 };
        m.external_signals.push(("load".into(), load));
        m
    });
    run.windows(2).filter(|w| w[1].1 < w[0].1 * 0.99).count()
}

#[test]
fn fault_b_cuts_of_a_violation_that_comes_and_goes() {
    for (period, bad) in [(2, 1), (3, 2), (4, 3), (3, 1)] {
        println!(
            "limit exceeded in {bad} of every {period} windows: {} cuts within one feedback delay",
            cuts_of_a_violation_that_comes_and_goes_in(period, bad)
        );
    }
}
