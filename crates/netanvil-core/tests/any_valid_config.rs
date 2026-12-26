//! Whatever passes validation must run: with random configurations and random
//! metrics, the controller neither panics nor leaves its bounds.

mod control_sim;

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use control_sim::recorder::build_rate_controller;
use control_sim::Noise;
use netanvil_core::{Clock, ControlTiming, TestClock};
use netanvil_types::parse::format_duration;
use netanvil_types::{LatencyPercentiles, MetricsSummary, RateConfig};
use serde_json::{json, Map, Value};

/// Random choices, biased towards extreme values.
struct Dice(RefCell<Noise>);

impl Dice {
    fn pick<T: Clone>(&self, choices: &[T]) -> T {
        choices[(self.0.borrow_mut().uniform() * choices.len() as f64) as usize].clone()
    }

    fn chance(&self, p: f64) -> bool {
        self.0.borrow_mut().uniform() < p
    }

    fn positive(&self) -> f64 {
        let magnitude = self.pick(&[-15, -9, -3, -1, 0, 0, 1, 1, 2, 3, 6, 15]);
        (1.0 + 8.0 * self.0.borrow_mut().uniform()) * 10f64.powi(magnitude) / 9.0
    }

    fn fraction(&self) -> f64 {
        let any = self.0.borrow_mut().uniform();
        self.pick(&[1e-17, 0.001, 0.01, 0.3, 0.5, 0.999, 1.0, any])
    }

    fn duration(&self) -> Value {
        let secs = self.pick(&[0, 1, 5, 60, 3600, 365 * 24 * 3600, u64::MAX]);
        format_duration(Duration::new(secs, self.pick(&[0, 0, 1, 999_999_999]))).into()
    }

    fn ticks(&self) -> u32 {
        self.pick(&[1, 1, 2, 5, 1000, 10_512_000, u32::MAX])
    }

    /// Set each field with probability one half.
    fn some(&self, fields: Vec<(&str, Value)>) -> Value {
        let chosen: Map<_, _> = fields
            .into_iter()
            .filter(|_| self.chance(0.5))
            .map(|(name, value)| (name.to_string(), value))
            .collect();
        Value::Object(chosen)
    }

    fn smoother(&self) -> Value {
        match self.pick(&[0, 1, 2]) {
            0 => json!({ "type": "None" }),
            1 => json!({ "type": "Ema", "alpha": self.fraction() }),
            _ => json!({ "type": "Median", "size": self.pick(&[1u64, 2, 3, 1001, u64::MAX]) }),
        }
    }

    fn constraint(&self, id: usize) -> Value {
        let metric = match self.pick(&[0, 1, 2, 3, 4, 5]) {
            0 => json!("LatencyP50"),
            1 => json!("LatencyP99"),
            2 => json!("ErrorRate"),
            3 => json!("TimeoutFraction"),
            4 => json!("InFlightDropFraction"),
            _ => json!({
                "name": "load",
                "direction": self.pick(&["HigherIsWorse", "LowerIsWorse"]),
                "on_missing": self.pick(&["Ignore", "Hold", "Backoff"]),
                "stale_after_ticks": self.ticks(),
            }),
        };
        let mut c = if self.chance(0.5) {
            let mut c = self.some(vec![
                ("persistence", json!(self.ticks())),
                ("self_caused_cap", json!(self.positive())),
                (
                    "class_override",
                    json!(self.pick(&["OperatingPoint", "Catastrophic"])),
                ),
                ("backoff", json!({ "gentle": self.fraction() })),
            ]);
            c["type"] = json!("Threshold");
            if self.chance(0.2) {
                c["threshold_from_baseline"] = json!({ "multiplier": 1.0 + self.positive() });
            } else {
                c["threshold"] = json!(self.positive());
            }
            c
        } else {
            let gains = if self.chance(0.4) {
                json!({ "kp": self.positive(), "ki_per_s": self.positive(), "kd_s": self.positive() })
            } else {
                self.some(vec![
                    ("autotune_duration", self.duration()),
                    ("smoothing", json!(self.fraction())),
                ])
            };
            json!({ "type": "Setpoint", "target": self.positive(), "gains": gains })
        };
        if self.chance(0.5) {
            c["smoother"] = self.smoother();
        }
        c["id"] = json!(format!("c{id}"));
        c["metric"] = metric;
        c
    }

    fn config(&self) -> Value {
        let max = self.positive();
        let min = self.pick(&[0.0, max / 1e6, max / 10.0, max]);
        let increase = if self.chance(0.3) {
            json!({ "type": "Additive", "increment": self.positive() })
        } else {
            json!({
                "type": "Multiplicative",
                "factor": 1.0 + self.positive(),
                "congestion_avoidance": self.some(vec![
                    ("trigger_threshold", json!(self.fraction())),
                    ("additive_fraction", json!(self.positive())),
                    ("failure_rate_alpha", json!(self.fraction())),
                ]),
            })
        };
        let cooldown = self.some(vec![
            ("min_ticks", json!(self.ticks())),
            ("recovery_multiplier", json!(self.positive())),
            ("feedback_delay", self.duration()),
        ]);
        let floor = self.some(vec![
            ("fraction", json!(self.fraction())),
            ("window", self.duration()),
        ]);
        let limits = self.some(vec![
            ("max_increase_pct", json!(self.positive())),
            ("max_decrease_pct", json!(self.fraction())),
        ]);
        let mut body = self.some(vec![
            ("warmup", json!({ "rps": max, "duration": self.duration() })),
            ("initial_rps", json!(max)),
            ("increase", increase),
            ("cooldown", cooldown),
            ("floor", floor),
            ("rate_change_limits", limits),
        ]);
        body["bounds"] = json!({ "min_rps": min, "max_rps": max });
        let constraints = (0..self.pick(&[1, 2, 3])).map(|i| self.constraint(i));
        body["constraints"] = constraints.collect();
        body["type"] = "Adaptive".into();
        body
    }

    /// An update that may be sent to a running test, valid or not.
    fn update(&self) -> (String, Value) {
        let id = self.pick(&["c0", "c0", "c1", "c2"]);
        let (action, params) = match self.pick(&[0, 1, 2, 3, 4]) {
            0 => ("set_max_rps", json!({ "max_rps": self.value() })),
            1 => ("set_min_rps", json!({ "min_rps": self.value() })),
            2 => ("set_target", json!({ "target": self.value() })),
            3 => ("set_threshold", json!({ "threshold": self.value() })),
            _ => (
                "set_gains",
                json!({
                    "kp": self.positive(),
                    "ki_per_s": self.pick(&[self.positive(), self.value()]),
                    "kd_s": self.pick(&[0.0, self.positive(), self.value()]),
                }),
            ),
        };
        if action.ends_with("_rps") {
            (action.into(), params)
        } else {
            (format!("constraint.{id}.{action}"), params)
        }
    }

    fn value(&self) -> f64 {
        let any = self.positive();
        self.pick(&[
            any,
            -any,
            100.0,
            100.0,
            0.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
            f64::MIN_POSITIVE,
        ])
    }

    fn summary(&self, interval: Duration) -> MetricsSummary {
        let total = self.pick(&[0, 0, 1, 10, 1000, 1_000_000, u64::MAX]);
        let part = |dice: &Self| dice.pick(&[0, 0, 0, 1, total / 2, total, u64::MAX]);
        let latency = |dice: &Self| dice.pick(&[None, Some(0), Some(100_000_000), Some(u64::MAX)]);
        MetricsSummary {
            total_requests: total,
            total_errors: part(self),
            timeout_count: part(self),
            in_flight_drops: part(self),
            unanswered_count: part(self),
            client_errors: part(self),
            not_issued_count: part(self),
            error_rate: Some(self.value()),
            request_rate: self.value(),
            latency_p50_ns: latency(self),
            latency_p90_ns: latency(self),
            latency_p99_ns: latency(self),
            latency_of_all: LatencyPercentiles {
                p50_ns: latency(self),
                p90_ns: latency(self),
                p99_ns: latency(self),
            },
            throughput_send_bps: None,
            throughput_recv_bps: Some(self.value()),
            window_duration: self.pick(&[interval, interval, Duration::ZERO, Duration::MAX]),
            in_flight: self.pick(&[None, Some(0), Some(1), Some(u64::MAX)]),
            external_signals: if self.chance(0.7) {
                vec![("load".into(), self.value())]
            } else {
                vec![]
            },
            ..Default::default()
        }
    }
}

#[test]
fn any_valid_configuration_survives_any_metrics() {
    let dice = Dice(RefCell::new(Noise(2024)));
    let mut accepted = 0;
    let mut updated = std::collections::BTreeMap::new();
    for _ in 0..5000 {
        let json = dice.config();
        let config: RateConfig =
            serde_json::from_value(json.clone()).unwrap_or_else(|e| panic!("{e}: {json}"));
        if config.validate().is_err() {
            continue;
        }
        accepted += 1;
        let RateConfig::Adaptive { bounds, .. } = &config else {
            unreachable!()
        };
        let (mut min, mut max) = (bounds.lowest_rate(), bounds.max_rps);
        let clock = Arc::new(TestClock::new());
        let year = Duration::from_secs(365 * 24 * 3600);
        let secs = Duration::from_secs;
        let interval = dice.pick(&[Duration::from_millis(10), secs(1), secs(3), secs(10)]);
        let timing = ControlTiming {
            control_interval: interval,
            metrics_delay: dice.pick(&[Duration::ZERO, secs(6), year]),
            request_timeout: dice.pick(&[Duration::ZERO, secs(30), year]),
            test_duration: dice.pick(&[Duration::ZERO, secs(60), Duration::MAX]),
        };
        let mut controller =
            build_rate_controller(&config, &timing, clock.now(), clock.clone(), None)
                .unwrap_or_else(|e| panic!("{e}: {json}"));
        // Calm and wild phases, or nothing but the first few states is reached.
        let mut calm = None;
        for i in 0..150 {
            clock.advance(dice.pick(&[interval, interval, interval, Duration::ZERO, secs(400)]));
            if i % 30 == 0 {
                calm = dice.chance(0.6).then(|| {
                    let mut summary = dice.summary(interval);
                    summary.total_requests = summary.total_requests.max(10);
                    summary
                });
            }
            let summary = match &calm {
                Some(summary) => summary.clone(),
                None => dice.summary(interval),
            };
            if dice.chance(0.03) {
                let (action, params) = dice.update();
                if let Ok(answer) = controller.apply_update(&action, &params) {
                    max = answer["new_max_rps"].as_f64().unwrap_or(max);
                    min = answer["new_min_rps"].as_f64().unwrap_or(min);
                    let kind = action.rsplit('.').next().unwrap().to_string();
                    *updated.entry(kind).or_insert(0) += 1;
                }
            }
            let rate = controller.update(&summary).target_rps;
            assert!(
                rate.is_finite() && (min..=max).contains(&rate),
                "rate {rate} after {i} updates: {json}"
            );
            if dice.chance(0.01) {
                controller.resume_from(dice.pick(&[0.0, 1.0, bounds.max_rps, f64::MAX]));
            }
            controller.controller_info();
            controller.controller_state();
        }
    }
    assert!(accepted > 500, "only {accepted} configurations were valid");
    assert!(
        updated.len() == 5 && updated.values().all(|n| *n > 50),
        "{updated:?}"
    );
}
