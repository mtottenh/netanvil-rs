//! JSON format and validation of the rate-control configuration.

use netanvil_types::{ConstraintConfig, GainsConfig, MetricRef, RateConfig};
use serde_json::{json, Value};

fn adaptive(constraints: Value, extra: Value) -> Value {
    let mut body = json!({
        "type": "Adaptive",
        "bounds": { "min_rps": 10.0, "max_rps": 1000.0 },
        "constraints": constraints,
    });
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    body
}

fn threshold(extra: Value) -> Value {
    let mut c = json!({ "type": "Threshold", "id": "t", "metric": "LatencyP99" });
    for (key, value) in extra.as_object().unwrap() {
        c[key] = value.clone();
    }
    c
}

fn setpoint(extra: Value) -> Value {
    let mut c = json!({
        "type": "Setpoint", "id": "s", "metric": "LatencyP99", "target": 100.0,
    });
    for (key, value) in extra.as_object().unwrap() {
        c[key] = value.clone();
    }
    c
}

fn parse(config: &Value) -> RateConfig {
    serde_json::from_value(config.clone()).unwrap_or_else(|e| panic!("{e}: {config}"))
}

fn gains(config: Value) -> Result<GainsConfig, serde_json::Error> {
    serde_json::from_value(config)
}

const NO_MORE: fn() -> Value = || json!({});

#[test]
fn manual_gains_stay_manual() {
    let manual = GainsConfig::Manual {
        kp: 0.3,
        ki_per_s: 0.02,
        kd_s: 0.1,
    };
    assert_eq!(
        gains(json!({ "kp": 0.3, "ki_per_s": 0.02, "kd_s": 0.1 })).unwrap(),
        manual
    );
    assert_eq!(
        gains(serde_json::to_value(&manual).unwrap()).unwrap(),
        manual
    );
    assert!(matches!(
        gains(json!({ "kp": 0.3, "ki_per_s": 0.02 })).unwrap(),
        GainsConfig::Manual { kd_s, .. } if kd_s == 0.0
    ));
}

#[test]
fn automatic_gains_have_defaults_and_round_trip() {
    let auto = gains(json!({})).unwrap();
    assert_eq!(auto, GainsConfig::default());
    assert_eq!(gains(serde_json::to_value(&auto).unwrap()).unwrap(), auto);
    assert!(matches!(
        gains(json!({ "smoothing": 0.5 })).unwrap(),
        GainsConfig::Auto { smoothing, .. } if smoothing == 0.5
    ));
}

#[test]
fn unclear_gains_are_an_error() {
    for (config, message) in [
        (json!({ "kp": 0.3 }), "`ki_per_s`"),
        (json!({ "ki_per_s": 0.3 }), "`kp`"),
        (
            json!({ "kp": 0.3, "ki_per_s": 0.1, "smoothing": 0.3 }),
            "not both",
        ),
        (json!({ "Kp": 0.3 }), "unknown field `Kp`"),
    ] {
        let error = gains(config.clone()).unwrap_err().to_string();
        assert!(error.contains(message), "{config}: {error}");
    }
}

#[test]
fn unknown_fields_are_an_error() {
    let ok = threshold(json!({ "threshold": 5.0 }));
    for config in [
        adaptive(
            json!([threshold(json!({ "threshold": 5.0, "limit": 1 }))]),
            NO_MORE(),
        ),
        adaptive(
            json!([setpoint(json!({ "tracking_gain": 0.5 }))]),
            NO_MORE(),
        ),
        adaptive(json!([ok]), json!({ "cooldwon": null })),
        adaptive(json!([ok]), json!({ "cooldown": { "ticks": 4 } })),
        adaptive(json!([ok]), json!({ "floor": { "percent": 0.5 } })),
        adaptive(
            json!([ok]),
            json!({ "increase": { "type": "Multiplicative", "facotr": 1.5 } }),
        ),
        adaptive(
            json!([ok]),
            json!({ "increase": { "type": "Additive", "increment": 5.0, "step": 1 } }),
        ),
        adaptive(
            json!([threshold(json!({
                "threshold": 5.0, "smoother": { "type": "Ema", "alpha": 0.3, "size": 5 },
            }))]),
            NO_MORE(),
        ),
        adaptive(json!([threshold(json!({}))]), NO_MORE()),
        adaptive(
            json!([threshold(json!({
                "threshold": 5.0, "threshold_from_baseline": { "multiplier": 2.0 },
            }))]),
            NO_MORE(),
        ),
    ] {
        let result = serde_json::from_value::<RateConfig>(config.clone());
        assert!(result.is_err(), "accepted {config}");
    }
}

#[test]
fn a_null_floor_is_not_the_default_floor() {
    let floor = |extra| match parse(&adaptive(json!([]), extra)) {
        RateConfig::Adaptive { floor, .. } => floor,
        _ => unreachable!(),
    };
    assert!(floor(NO_MORE()).is_none(), "absent means default");
    let disabled = floor(json!({ "floor": null })).expect("null is explicit");
    assert_eq!(disabled.fraction, 0.0);
    let own = floor(json!({ "floor": { "fraction": 0.5 } })).unwrap();
    assert_eq!(own.fraction, 0.5);
}

#[test]
fn whole_configuration_round_trips() {
    let config = adaptive(
        json!([
            threshold(json!({ "threshold": 5.0, "persistence": 2 })),
            setpoint(json!({ "gains": { "kp": 0.3, "ki_per_s": 0.02, "kd_s": 0.0 } })),
            {
                "type": "Threshold", "id": "base", "metric": { "name": "free", "direction": "LowerIsWorse" },
                "threshold": 3.0,
            },
        ]),
        json!({
            "floor": null,
            "initial_rps": 20.0,
            "cooldown": { "feedback_delay": "7s" },
            "increase": { "type": "Additive", "increment": 5.0 },
        }),
    );
    let first = parse(&config);
    first.validate().unwrap();
    let json = serde_json::to_value(&first).unwrap();
    let second = parse(&json);
    assert_eq!(serde_json::to_value(&second).unwrap(), json);
    let RateConfig::Adaptive {
        constraints, floor, ..
    } = second
    else {
        unreachable!()
    };
    assert_eq!(floor.unwrap().fraction, 0.0, "still disabled");
    assert!(matches!(
        &constraints[1],
        ConstraintConfig::Setpoint(s) if matches!(s.gains, GainsConfig::Manual { .. })
    ));
}

#[test]
fn invalid_values_are_reported_by_name() {
    let baseline = json!({ "threshold_from_baseline": { "multiplier": 3.0 } });
    let warmup = json!({ "warmup": { "rps": 100.0, "duration": "5s" } });
    let mut errors_from_baseline = threshold(baseline.clone());
    errors_from_baseline["metric"] = json!("ErrorRate");
    let with_metric = |mut c: Value, metric: &str| {
        c["metric"] = json!(metric);
        json!([c])
    };
    let ok = threshold(json!({ "threshold": 5.0 }));
    let step = |steps: &[(u64, f64)]| {
        let steps: Vec<_> = steps
            .iter()
            .map(|(secs, rps)| json!([format!("{secs}s"), rps]))
            .collect();
        json!({ "type": "Step", "steps": steps })
    };
    let bounds = |min: f64, max: f64| {
        adaptive(
            json!([]),
            json!({ "bounds": { "min_rps": min, "max_rps": max } }),
        )
    };
    for (config, message) in [
        (json!({ "type": "Static", "rps": -1.0 }), "rps must be"),
        (step(&[]), "steps must not be empty"),
        (step(&[(5, 1.0), (0, 2.0)]), "steps[1]"),
        (step(&[(5, 1.0), (5, 2.0)]), "steps[1]"),
        (step(&[(0, 1.0), (5, -2.0)]), "steps[1] rps"),
        (bounds(100.0, 10.0), "min_rps (100) must not exceed"),
        (bounds(-1.0, 10.0), "bounds.min_rps"),
        (bounds(0.0, 0.0), "bounds.max_rps"),
        (
            adaptive(json!([]), json!({ "initial_rps": 5000.0 })),
            "initial_rps (5000)",
        ),
        (
            adaptive(json!([threshold(baseline.clone())]), NO_MORE()),
            "needs a warmup",
        ),
        (
            adaptive(json!([errors_from_baseline]), warmup),
            "needs a latency metric",
        ),
        (
            adaptive(with_metric(ok.clone(), "ThroughputRecv"), NO_MORE()),
            "use a Setpoint",
        ),
        (
            adaptive(
                with_metric(setpoint(NO_MORE()), "TimeoutFraction"),
                NO_MORE(),
            ),
            "use a Threshold",
        ),
        (adaptive(json!([ok, ok]), NO_MORE()), "more than once"),
        (
            adaptive(json!([threshold(json!({ "threshold": 0.0 }))]), NO_MORE()),
            "constraint 't': threshold",
        ),
        (
            adaptive(json!([setpoint(json!({ "target": -5.0 }))]), NO_MORE()),
            "constraint 's': target",
        ),
        (
            adaptive(
                json!([setpoint(json!({ "gains": { "kp": 1.0, "ki_per_s": 0.0 } }))]),
                NO_MORE(),
            ),
            "gains.ki_per_s",
        ),
        (
            adaptive(
                json!([]),
                json!({ "rate_change_limits": { "max_increase_pct": 0.2, "max_decrease_pct": 1.5 } }),
            ),
            "max_decrease_pct",
        ),
        (
            adaptive(
                json!([]),
                json!({ "increase": { "type": "Multiplicative", "factor": 0.9 } }),
            ),
            "increase.factor",
        ),
        (
            adaptive(
                json!([]),
                json!({ "increase": { "type": "Additive", "increment": 0.0 } }),
            ),
            "increase.increment",
        ),
    ] {
        let error = parse(&config).validate().expect_err(&config.to_string());
        assert!(error.to_string().contains(message), "{config}: {error}");
    }
}

#[test]
fn nan_is_rejected() {
    // JSON has no NaN, but arithmetic on command-line values does.
    let nan = f64::NAN;
    assert!(RateConfig::Static { rps: nan }.validate().is_err());
    let mut config = parse(&adaptive(
        json!([threshold(json!({ "threshold": 5.0 }))]),
        NO_MORE(),
    ));
    config.validate().unwrap();
    let RateConfig::Adaptive { bounds, .. } = &mut config else {
        unreachable!()
    };
    bounds.min_rps = nan;
    assert!(config.validate().is_err());
}

#[test]
fn every_setting_has_its_own_check() {
    let secs = |s: u64| json!(format!("{s}s"));
    let forever = secs(u64::MAX);
    let warmup = |rps: f64| json!({ "warmup": { "rps": rps, "duration": secs(5) } });
    let t = |extra: Value| {
        let mut c = threshold(json!({ "threshold": 5.0 }));
        for (key, value) in extra.as_object().unwrap() {
            c[key] = value.clone();
        }
        adaptive(json!([c]), NO_MORE())
    };
    let s = |extra| adaptive(json!([setpoint(extra)]), NO_MORE());
    let top = |extra| adaptive(json!([]), extra);
    let growth = |ca: Value| {
        top(json!({ "increase": {
            "type": "Multiplicative", "factor": 1.1, "congestion_avoidance": ca,
        } }))
    };
    for (config, message) in [
        // Time
        (
            top(json!({ "warmup": { "rps": 100.0, "duration": forever } })),
            "warmup.duration",
        ),
        (
            top(json!({ "cooldown": { "feedback_delay": forever } })),
            "cooldown.feedback_delay",
        ),
        (
            top(json!({ "cooldown": { "min_ticks": u32::MAX } })),
            "cooldown.min_ticks",
        ),
        (
            top(json!({ "floor": { "window": forever } })),
            "floor.window",
        ),
        (
            top(json!({ "floor": { "window": secs(0) } })),
            "floor.window",
        ),
        (
            s(json!({ "gains": { "autotune_duration": forever } })),
            "gains.autotune_duration",
        ),
        (
            json!({ "type": "Step", "steps": [[secs(0), 1.0], [forever, 2.0]] }),
            "steps[1] offset",
        ),
        (t(json!({ "persistence": u32::MAX })), "persistence"),
        (t(json!({ "persistence": 0 })), "persistence"),
        (
            t(json!({ "metric": { "name": "x", "stale_after_ticks": u32::MAX } })),
            "metric.stale_after_ticks",
        ),
        // Rates
        (top(warmup(0.0)), "warmup.rps must be a positive"),
        (top(warmup(5.0)), "warmup.rps (5) must be within"),
        (top(warmup(2000.0)), "warmup.rps (2000) must be within"),
        (
            top(json!({ "bounds": { "min_rps": 1.0, "max_rps": 1e300 } })),
            "bounds.max_rps must not exceed",
        ),
        // Policies
        (
            top(json!({ "cooldown": { "recovery_multiplier": -1.0 } })),
            "cooldown.recovery_multiplier",
        ),
        (
            top(json!({ "floor": { "fraction": 1.5 } })),
            "floor.fraction",
        ),
        (
            top(json!({ "floor": { "fraction": -0.5 } })),
            "floor.fraction",
        ),
        (
            top(json!({ "rate_change_limits": { "max_increase_pct": 0.0 } })),
            "rate_change_limits.max_increase_pct",
        ),
        (
            growth(json!({ "additive_fraction": 0.0 })),
            "additive_fraction",
        ),
        (
            growth(json!({ "trigger_threshold": 1.5 })),
            "trigger_threshold",
        ),
        (
            growth(json!({ "failure_rate_alpha": 1e-17 })),
            "failure_rate_alpha",
        ),
        // Constraints
        (
            t(json!({ "smoother": { "type": "Ema", "alpha": 1e-17 } })),
            "constraint 't': smoother.alpha",
        ),
        (
            t(json!({ "smoother": { "type": "Median", "size": 0 } })),
            "constraint 't': smoother.size",
        ),
        (
            t(json!({ "smoother": { "type": "Median", "size": u64::MAX } })),
            "constraint 't': smoother.size",
        ),
        (
            s(json!({ "smoother": { "type": "Ema", "alpha": 1.5 } })),
            "constraint 's': smoother.alpha",
        ),
        (
            s(json!({ "gains": { "smoothing": 1e-17 } })),
            "gains.smoothing",
        ),
        (
            s(json!({ "gains": { "kp": -1.0, "ki_per_s": 0.1 } })),
            "gains.kp",
        ),
        (
            s(json!({ "gains": { "kp": 1.0, "ki_per_s": 0.1, "kd_s": -1.0 } })),
            "gains.kd_s",
        ),
        (t(json!({ "self_caused_cap": 0.0 })), "self_caused_cap"),
        (t(json!({ "backoff": { "gentle": 1.0 } })), "backoff.gentle"),
        (
            t(json!({ "backoff": { "gentle": 0.5, "moderate": 0.6 } })),
            "must not increase with severity",
        ),
    ] {
        let error = parse(&config).validate().expect_err(&config.to_string());
        assert!(error.to_string().contains(message), "{config}: {error}");
    }
}

#[test]
fn a_wrong_metric_is_explained() {
    for (metric, message) in [
        (
            json!("Latency"),
            "unknown variant `Latency`, expected one of `LatencyP50`",
        ),
        (json!({ "nam": "load" }), "unknown field `nam`"),
        (
            json!({ "direction": "HigherIsWorse" }),
            "missing field `name`",
        ),
        (json!(5), "the name of an internal metric"),
    ] {
        let error = serde_json::from_value::<MetricRef>(metric.clone())
            .unwrap_err()
            .to_string();
        assert!(error.contains(message), "{metric}: {error}");
        // Also through the layers above it.
        let config = adaptive(
            json!([threshold(json!({ "metric": metric, "threshold": 1.0 }))]),
            NO_MORE(),
        );
        let error = serde_json::from_value::<RateConfig>(config)
            .unwrap_err()
            .to_string();
        assert!(error.contains(message), "{metric}: {error}");
    }
}
