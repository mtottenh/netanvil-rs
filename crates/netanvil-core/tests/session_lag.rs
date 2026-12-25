//! PROTOTYPE: today's controllers, when the rate starts sessions instead of requests.
//! The rate is given in requests per second that it leads to: sessions/s x 7.
mod control_sim;
use control_sim::*;
use serde_json::{json, Value};
use std::collections::VecDeque;

/// Sessions of 7 requests with pauses between `think.0` and `think.1` seconds.
struct Visits { due: Vec<VecDeque<f64>>, think: (f64, f64) }
const FINE: f64 = 0.1;
impl Visits {
    fn new(mean: f64) -> Self { Self { due: vec![VecDeque::new(); 7], think: (mean * 0.5, mean * 1.5) } }
    /// Requests per second in a window in which `rate / 7` sessions start per second.
    fn step(&mut self, rate: f64, latency: f64, dt: f64) -> f64 {
        let mut total = 0.0;
        for _ in 0..(dt / FINE).round() as usize {
            for k in 0..7 {
                let n = if k == 0 { rate / 7.0 * FINE } else { self.due[k].pop_front().unwrap_or(0.0) };
                total += n;
                if k == 6 { continue; }
                let (from, to) = (((latency + self.think.0) / FINE) as usize, ((latency + self.think.1) / FINE).max(1.0) as usize);
                let to = to.max(from + 1);
                let queue = &mut self.due[k + 1];
                if queue.len() < to { queue.resize(to, 0.0); }
                for slot in from..to { queue[slot] += n / (to - from) as f64; }
            }
        }
        total / dt
    }
}

fn run(name: &str, config: Value, dt: f64, think: Option<f64>, secs: f64) {
    let mut sim = Loop::new(config, dt, secs);
    let mut target = Queue::new(5.0);
    let mut visits = think.map(Visits::new);
    let (mut latency, mut seen) = (0.005, Vec::new());
    let r = sim.run(secs, |t, rate, dt| {
        let requests = match &mut visits { Some(v) => v.step(rate, latency, dt), None => rate };
        let m = target.step(requests, 5000.0, dt);
        latency = m.latency_p50_ns.unwrap() as f64 / 1e9;
        seen.push((t, requests, m.latency_p99_ns.unwrap() as f64 / 1e6, m.timeout_count));
        m
    });
    let first = r.iter().find(|s| s.1 >= 4000.0).map_or(f64::NAN, |s| s.0);
    let over = seen.iter().filter(|s| s.2 > 100.0).count() as f64 * dt;
    let worst = seen.iter().map(|s| s.2).fold(0.0, f64::max);
    let late: Vec<_> = r.iter().filter(|s| s.0 > secs / 2.0).map(|s| s.1).collect();
    let mean = late.iter().sum::<f64>() / late.len() as f64;
    println!("{name:58} 4000/s after {first:5.0} s | peak rate {:6.0} | worst p99 {worst:8.0} ms | p99 over twice the limit for {over:5.0} s | timeouts {:7} | second half: rate {mean:5.0} ({:5.0} to {:5.0})",
        peak(&r), seen.iter().map(|s| s.3).sum::<u64>(), late.iter().cloned().fold(f64::MAX, f64::min), late.iter().cloned().fold(0.0, f64::max));
}


struct Seen { peak: f64, worst: f64, over: f64, late: f64, first: f64 }
fn measure(config: Value, dt: f64, think: Option<f64>, secs: f64, noise: Option<u64>) -> Seen {
    let mut sim = Loop::new(config, dt, secs);
    let mut target = Queue::new(5.0);
    let mut visits = think.map(Visits::new);
    let mut noise = noise.map(Noise);
    let (mut latency, mut worst, mut over) = (0.005, 0.0f64, 0.0);
    let r = sim.run(secs, |_, rate, dt| {
        let requests = match &mut visits { Some(v) => v.step(rate, latency, dt), None => rate };
        let m = target.step(requests, 5000.0, dt);
        latency = m.latency_p50_ns.unwrap() as f64 / 1e9;
        let ms = m.latency_p99_ns.unwrap() as f64 / 1e6;
        worst = worst.max(ms); if ms > 100.0 { over += dt; }
        match &mut noise { Some(n) => with_p99(m, (ms * (1.0 + 0.1 * n.next())).max(1.0)), None => m }
    });
    let late: Vec<_> = r.iter().filter(|s| s.0 > secs * 0.7).map(|s| s.1).collect();
    Seen { peak: peak(&r) / 4500.0, worst: worst / 50.0, over: 100.0 * over / secs, late: late.iter().sum::<f64>() / late.len() as f64 / 4500.0, first: r.iter().find(|s| s.1 >= 4000.0).map_or(f64::NAN, |s| s.0) }
}
#[test]
fn lengths() {
    println!("each cell: highest rate / right rate, worst p99 / limit, share of the test with p99 over twice the limit, mean rate in the last 30 % / right rate; worst of 5 runs with 10 % noise");
    for (kind, setpoint_) in [("limit on p99", false), ("setpoint (PID, tunes itself)", true)] {
        for told in [false, true] {
            println!("\n{kind}{}", if told { ", told of the length of a session" } else { "" });
            print!("{:>12}", "test"); for d in [0, 6, 20, 35, 60, 120, 180] { print!("{:>27}", if d == 0 { "plain requests".into() } else { format!("sessions of {d} s") }); } println!();
            for secs in [300.0, 600.0, 1800.0, 3600.0] {
                let row: Vec<String> = std::thread::scope(|sc| {
                    let hs: Vec<_> = [0.0f64, 6.0, 20.0, 35.0, 60.0, 120.0, 180.0].into_iter().map(|d| sc.spawn(move || {
                        let extra = if told && d > 0.0 { json!({ "cooldown": { "feedback_delay": control_sim::secs(d) } }) } else { json!({}) };
                        let runs: Vec<Seen> = (0..5).map(|seed| {
                            let c = if setpoint_ { adaptive(10.0, 20_000.0, 500.0, json!([setpoint(json!("LatencyP99"), 50.0, json!({}))]), extra.clone()) } else { latency_limit(50.0, 20_000.0, extra.clone()) };
                            measure(c, 3.0, (d > 0.0).then_some(d / 6.0), secs, Some(seed)) }).collect();
                        let max = |f: fn(&Seen) -> f64| runs.iter().map(f).fold(0.0, f64::max); let mean = |f: fn(&Seen) -> f64| runs.iter().map(f).sum::<f64>() / 5.0;
                        let _ = mean(|s| s.first);
                        format!("{:5.2} {:6.1} {:4.0} % {:5.2}", max(|s| s.peak), max(|s| s.worst), max(|s| s.over), mean(|s| s.late))
                    })).collect();
                    hs.into_iter().map(|h| h.join().unwrap()).collect()
                });
                print!("{:>10.0} s", secs); for c in row { print!("{c:>27}"); } println!();
            }
        }
    }
}

/// Do longer control intervals help? Sessions of 35 s, a limit of 50 ms on the p99, 5 runs with 10 % noise each.
#[test]
fn intervals() {
    println!("sessions of 35 s; each cell: highest rate / right rate (worst of 5), worst p99 / limit (worst of 5), minutes until the rate is within 11 % of the right one (mean of 5)");
    for secs in [600.0, 1800.0, 3600.0] {
        for dt in [3.0, 12.0, 35.0, 70.0] {
            let runs: Vec<Seen> = std::thread::scope(|sc| {
                let hs: Vec<_> = (0..5).map(|seed| sc.spawn(move || measure(latency_limit(50.0, 20_000.0, json!({})), dt, Some(35.0 / 6.0), secs, Some(seed)))).collect();
                hs.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let max = |f: fn(&Seen) -> f64| runs.iter().map(f).fold(0.0, f64::max);
            let first = runs.iter().map(|s| s.first).sum::<f64>() / 5.0 / 60.0;
            println!("test of {secs:5.0} s, control interval {dt:3.0} s: {:5.2} {:6.1} {first:6.1} min", max(|s| s.peak), max(|s| s.worst));
        }
    }
}
