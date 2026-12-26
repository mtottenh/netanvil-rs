#[path = "control_sim/recorder.rs"]
mod recorder;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use netanvil_core::clock::{Clock, TestClock};
use netanvil_core::{ControlTiming, StaticRateController, StepRateController};
use netanvil_types::{LatencyPercentiles, MetricsSummary, RateConfig, RateController};
use recorder::build_rate_controller;
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// StaticRateController behavioral tests
// ---------------------------------------------------------------------------

#[test]
fn static_controller_ignores_all_metrics() {
    let mut ctrl = StaticRateController::new(500.0);

    // Feed it wildly varying metrics — rate should never change
    let scenarios = vec![
        MetricsSummary {
            total_requests: 1000,
            error_rate: Some(0.0),
            latency_p99_ns: Some(1_000_000), // 1ms, very fast
            ..Default::default()
        },
        MetricsSummary {
            total_requests: 10,
            error_rate: Some(0.9),               // 90% errors
            latency_p99_ns: Some(5_000_000_000), // 5 seconds
            ..Default::default()
        },
        MetricsSummary::default(), // zero everything
    ];

    for summary in &scenarios {
        let decision = ctrl.update(summary);
        assert_eq!(decision.target_rps, 500.0);
        assert_eq!(ctrl.current_rate(), 500.0);
    }
}

// ---------------------------------------------------------------------------
// StepRateController behavioral tests
// ---------------------------------------------------------------------------

#[test]
fn step_controller_follows_time_based_schedule() {
    let clock = Arc::new(TestClock::new());
    let steps = vec![
        (Duration::from_millis(0), 100.0),
        (Duration::from_millis(100), 300.0),
        (Duration::from_millis(200), 50.0),
    ];

    let mut ctrl = StepRateController::new(steps, clock.now(), clock.clone()).unwrap();
    let summary = MetricsSummary::default();

    // At t=0, should be 100 RPS
    let decision = ctrl.update(&summary);
    assert_eq!(decision.target_rps, 100.0);

    // Advance past first step boundary (100ms)
    clock.advance(Duration::from_millis(120));
    let decision = ctrl.update(&summary);
    assert_eq!(decision.target_rps, 300.0);

    // Advance past second step boundary (200ms)
    clock.advance(Duration::from_millis(100));
    let decision = ctrl.update(&summary);
    assert_eq!(decision.target_rps, 50.0);
}

#[test]
fn step_controller_stays_at_last_step_after_all_transitions() {
    let steps = vec![
        (Duration::from_millis(0), 100.0),
        (Duration::from_millis(10), 200.0),
    ];

    let clock = Arc::new(TestClock::new());
    let start = clock.now();
    clock.advance(Duration::from_secs(10));
    let mut ctrl = StepRateController::new(steps, start, clock).unwrap();
    let summary = MetricsSummary::default();

    // All steps are in the past — should be at last step
    let decision = ctrl.update(&summary);
    assert_eq!(decision.target_rps, 200.0);
}

#[test]
fn step_controller_knows_when_its_rate_changes() {
    let clock = Arc::new(TestClock::new());
    let start = clock.now();
    let secs = Duration::from_secs;
    let steps = vec![(secs(1), 10.0), (secs(2), 20.0), (secs(5), 50.0)];
    let mut ctrl = StepRateController::new(steps, start, clock.clone()).unwrap();
    // The first applies from the start.
    assert_eq!(ctrl.until_next_change(), Some(secs(2)));
    clock.advance(secs(1));
    assert_eq!(ctrl.take_change(), None);
    clock.advance(secs(1));
    assert_eq!(ctrl.take_change(), Some(20.0));
    assert_eq!(ctrl.current_rate(), 20.0);
    assert_eq!(ctrl.until_next_change(), Some(secs(3)));

    // Edits and the end of a hold are due at once.
    let is_due = |ctrl: &StepRateController| ctrl.until_next_change() == Some(Duration::ZERO);
    ctrl.apply_update("jump_to_step", &json!({ "step_index": 1 }))
        .unwrap();
    assert!(is_due(&ctrl));
    assert_eq!(ctrl.take_change(), Some(20.0));
    assert_eq!(ctrl.until_next_change(), Some(secs(3)));
    ctrl.apply_update("set_step_rps", &json!({ "rps": 25.0 }))
        .unwrap();
    assert!(is_due(&ctrl));
    assert_eq!(ctrl.take_change(), Some(25.0));
    ctrl.resume_from(1.0);
    assert!(is_due(&ctrl));
    assert_eq!(ctrl.take_change(), Some(25.0));

    // An update takes the change as well.
    clock.advance(secs(4));
    assert!(is_due(&ctrl));
    assert_eq!(ctrl.update(&MetricsSummary::default()).target_rps, 50.0);
    assert_eq!((ctrl.until_next_change(), ctrl.take_change()), (None, None));
}

/// With a step per second, a day has 86,400 of them.
#[test]
fn step_controller_tells_the_near_part_of_a_long_schedule() {
    let clock = Arc::new(TestClock::new());
    let steps = |count: u64| (0..count).map(|n| (Duration::from_secs(n), n as f64));
    let new = |count| {
        StepRateController::new(steps(count).collect(), clock.now(), clock.clone()).unwrap()
    };
    let near = |ctrl: &StepRateController| {
        let params = ctrl.controller_info_in_brief().params;
        let steps = params["steps"].as_array().unwrap();
        let first = params["first_step_index"].as_u64().unwrap();
        for (n, step) in (first..).zip(steps) {
            assert_eq!(step["offset_secs"], json!(n as f64));
        }
        let current = params["current_step_index"].as_u64().unwrap();
        (first, current, steps.len(), params["step_count"].clone())
    };
    // When the current step and those next to it begin.
    let begin = |ctrl: &StepRateController| {
        let (first, current, ..) = near(ctrl);
        let params = ctrl.controller_info_in_brief().params;
        let of = |index: u64| params["begins_secs"][(index - first) as usize].as_f64();
        [of(current - 1), of(current), of(current + 1)]
    };
    let mut ctrl = new(86_400);
    assert_eq!(near(&ctrl), (0, 0, 100, json!(86_400)));
    clock.advance(Duration::from_secs(49));
    assert_eq!(near(&ctrl), (0, 49, 100, json!(86_400)));
    clock.advance(Duration::from_secs(951));
    assert_eq!(near(&ctrl), (950, 1_000, 100, json!(86_400)));
    assert_eq!(begin(&ctrl), [Some(999.0), Some(1_000.0), Some(1_001.0)]);
    clock.advance(Duration::from_millis(500));
    ctrl.apply_update("jump_to_step", &json!({ "step_index": 86_390 }))
        .unwrap();
    assert_eq!(near(&ctrl), (86_300, 86_390, 100, json!(86_400)));
    assert_eq!(begin(&ctrl), [None, Some(1_000.5), Some(1_001.5)]);
    clock.advance(Duration::from_secs(1));
    assert_eq!(begin(&ctrl), [Some(1_000.5), Some(1_001.5), Some(1_002.5)]);
    let highest = |ctrl: &StepRateController| {
        let params = ctrl.controller_info_in_brief().params;
        params["highest_rps"].as_f64().unwrap()
    };
    assert_eq!(highest(&ctrl), 86_399.0);
    ctrl.apply_update("set_step_rps", &json!({ "rps": 90_000.0, "step_index": 0 }))
        .unwrap();
    assert_eq!(highest(&ctrl), 90_000.0);
    // Everything else is the same, and all of a short one is near.
    let (brief, all) = (ctrl.controller_info_in_brief(), ctrl.controller_info());
    assert_eq!(all.params["steps"].as_array().unwrap().len(), 86_400);
    assert_eq!(
        (brief.current_rps, brief.editable_actions),
        (all.current_rps, all.editable_actions)
    );
    let short = new(3);
    assert_eq!(
        short.controller_info_in_brief().params["steps"],
        short.controller_info().params["steps"]
    );
}

#[test]
fn step_controller_actions_last() {
    let clock = Arc::new(TestClock::new());
    let steps = (0..3)
        .map(|i| (Duration::from_secs(10 * i), 100.0 * (i + 1) as f64))
        .collect();
    let mut ctrl = StepRateController::new(steps, clock.now(), clock.clone()).unwrap();
    let rate_after = |ctrl: &mut StepRateController, secs| {
        clock.advance(Duration::from_secs(secs));
        ctrl.update(&MetricsSummary::default()).target_rps
    };

    ctrl.apply_update("set_step_rps", &json!({ "rps": 150.0 }))
        .unwrap();
    assert_eq!(rate_after(&mut ctrl, 5), 150.0, "survives the next update");
    ctrl.apply_update("set_step_rps", &json!({ "rps": 350.0, "step_index": 2 }))
        .unwrap();
    assert_eq!(
        ctrl.current_rate(),
        150.0,
        "a later step is not applied yet"
    );

    ctrl.apply_update("jump_to_step", &json!({ "step_index": 1 }))
        .unwrap();
    assert_eq!(
        rate_after(&mut ctrl, 9),
        200.0,
        "the step gets its full time"
    );
    assert_eq!(rate_after(&mut ctrl, 2), 350.0);
    ctrl.apply_update("jump_to_step", &json!({ "step_index": 0 }))
        .unwrap();
    assert_eq!(rate_after(&mut ctrl, 1), 150.0, "jumping back works too");

    for (action, params) in [
        ("jump_to_step", json!({ "step_index": 3 })),
        ("jump_to_step", json!({ "step_index": -1 })),
        ("jump_to_step", json!({})),
        ("set_step_rps", json!({ "rps": -5.0 })),
        ("set_step_rps", json!({ "rps": 5.0, "step_index": 9 })),
        ("set_rate", json!({ "rps": 5.0 })),
    ] {
        assert!(
            ctrl.apply_update(action, &params).is_err(),
            "{action} {params}"
        );
    }
    assert_eq!(rate_after(&mut ctrl, 1), 150.0);
}

#[test]
fn static_controller_set_rate_is_validated() {
    let mut ctrl = StaticRateController::new(500.0);
    ctrl.apply_update("set_rate", &json!({ "rps": 700.0 }))
        .unwrap();
    assert_eq!(ctrl.update(&MetricsSummary::default()).target_rps, 700.0);
    for params in [json!({ "rps": -1.0 }), json!({ "rps": "x" }), json!({})] {
        assert!(ctrl.apply_update("set_rate", &params).is_err(), "{params}");
    }
    assert!(ctrl
        .apply_update("set_max_rps", &json!({ "max_rps": 5.0 }))
        .is_err());
    assert_eq!(ctrl.current_rate(), 700.0);
}

// ---------------------------------------------------------------------------
// Generator and Transformer behavioral tests
// ---------------------------------------------------------------------------

#[test]
fn simple_generator_round_robins_urls() {
    use netanvil_http::SimpleGenerator;
    use netanvil_types::{RequestContext, RequestGenerator};
    use std::time::Instant;

    let now = Instant::now();
    let mut gen = SimpleGenerator::get(vec![
        "http://a.com".into(),
        "http://b.com".into(),
        "http://c.com".into(),
    ]);

    let ctx = RequestContext {
        request_id: 0,
        intended_time: now,
        sent_time: now,
        actual_time: now,
        dispatch_time: now,
        core_id: 0,
        is_sampled: false,
        session_id: None,
    };

    let urls: Vec<String> = (0..9).map(|_| gen.generate(&ctx).unwrap().url).collect();
    assert_eq!(
        urls,
        vec![
            "http://a.com",
            "http://b.com",
            "http://c.com",
            "http://a.com",
            "http://b.com",
            "http://c.com",
            "http://a.com",
            "http://b.com",
            "http://c.com",
        ]
    );
}

#[test]
fn header_transformer_appends_headers() {
    use netanvil_http::{HeaderTransformer, NoopTransformer};
    use netanvil_types::{HttpRequestSpec, RequestContext, RequestTransformer};
    use std::time::Instant;

    let now = Instant::now();
    let ctx = RequestContext {
        request_id: 0,
        intended_time: now,
        sent_time: now,
        actual_time: now,
        dispatch_time: now,
        core_id: 0,
        is_sampled: false,
        session_id: None,
    };

    let spec = HttpRequestSpec {
        method: http::Method::GET,
        url: "http://example.com".into(),
        headers: vec![("Accept".into(), "text/html".into())],
        ..Default::default()
    };

    // Noop should not change anything
    let noop = NoopTransformer;
    let result = noop.transform(spec.clone(), &ctx);
    assert_eq!(result.headers.len(), 1);

    // Header transformer should append
    let transformer = HeaderTransformer::new(vec![
        ("X-Custom".into(), "value".into()),
        ("Authorization".into(), "Bearer token".into()),
    ]);
    let result = transformer.transform(spec, &ctx);
    assert_eq!(result.headers, [("Accept".into(), "text/html".into())]);
    let added = result.shared_headers.unwrap();
    assert_eq!(added.len(), 2);
    assert_eq!(added["x-custom"], "value");
    assert_eq!(added["authorization"], "Bearer token");
}

// ---------------------------------------------------------------------------
// Adaptive controller
//
// Reactions to given measurements. See closed_loop_control.rs for behaviour
// against simulated targets.
// ---------------------------------------------------------------------------

struct Adaptive {
    controller: Box<dyn RateController>,
    clock: Arc<TestClock>,
}

const INTERVAL: Duration = Duration::from_secs(1);

impl Adaptive {
    fn new(mut body: Value) -> Self {
        body["type"] = "Adaptive".into();
        let config: RateConfig = serde_json::from_value(body).unwrap();
        let clock = Arc::new(TestClock::new());
        // A test this short opens the progressive ceiling at once.
        let test_duration = Duration::from_millis(2);
        let controller = build_rate_controller(
            &config,
            &ControlTiming {
                control_interval: INTERVAL,
                metrics_delay: Duration::ZERO,
                request_timeout: Duration::from_secs(30),
                test_duration: test_duration,
            },
            clock.now(),
            clock.clone(),
            None,
        )
        .unwrap();
        Self { controller, clock }
    }

    /// Feed the same window for `secs` seconds and return the final rate. The
    /// target answers whatever it is asked.
    fn feed(&mut self, secs: u32, summary: &MetricsSummary) -> f64 {
        for _ in 0..secs {
            self.clock.advance(INTERVAL);
            let mut summary = summary.clone();
            let requests = self.controller.current_rate() * INTERVAL.as_secs_f64();
            summary.total_requests = requests as u64;
            summary.total_errors = (requests * summary.error_rate.unwrap_or(0.0)) as u64;
            self.controller.update(&summary);
        }
        self.controller.current_rate()
    }
}

fn measured(p99_ms: f64, error_rate: f64) -> MetricsSummary {
    MetricsSummary {
        error_rate: Some(error_rate),
        latency_of_all: LatencyPercentiles {
            p99_ns: Some((p99_ms * 1e6) as u64),
            ..Default::default()
        },
        window_duration: INTERVAL,
        ..Default::default()
    }
}

/// Warmup at 100 rps for 10 s, then up to 3 times the measured p99.
fn relative_limit() -> Adaptive {
    Adaptive::new(json!({
        "bounds": { "min_rps": 10.0, "max_rps": 50_000.0 },
        "warmup": { "rps": 100.0, "duration": "10s" },
        "constraints": [
            { "type": "Threshold", "id": "timeout", "metric": "TimeoutFraction", "threshold": 0.01 },
            { "type": "Threshold", "id": "latency", "metric": "LatencyP99", "persistence": 3,
              "threshold_from_baseline": { "multiplier": 3.0 } },
            { "type": "Threshold", "id": "error_rate", "metric": "ErrorRate", "threshold": 5.0 },
        ],
    }))
}

#[test]
fn warmup_holds_the_rate_and_growth_follows() {
    let mut ctrl = relative_limit();
    assert_eq!(ctrl.controller.current_rate(), 100.0);
    assert_eq!(ctrl.feed(9, &measured(5.0, 0.0)), 100.0);
    assert!(ctrl.feed(10, &measured(5.0, 0.0)) > 110.0);
}

#[test]
fn latency_limit_is_a_multiple_of_the_baseline() {
    let mut ctrl = relative_limit();
    ctrl.feed(12, &measured(5.0, 0.0));
    // The limit is 15 ms.
    let below = ctrl.feed(60, &measured(12.0, 0.0));
    assert!(below > 110.0, "12 ms is below the limit: {below}");
    let above = ctrl.feed(20, &measured(20.0, 0.0));
    assert!(above < below * 0.9, "from {below} to {above}");
}

#[test]
fn latency_spike_backs_off() {
    let mut ctrl = relative_limit();
    let before = ctrl.feed(60, &measured(5.0, 0.0));
    let after = ctrl.feed(9, &measured(100.0, 0.0));
    assert!(after < before * 0.75, "from {before} to {after}");
}

#[test]
fn setpoint_and_threshold_and_external_constraints_work_together() {
    let mut ctrl = Adaptive::new(json!({
        "bounds": { "min_rps": 10.0, "max_rps": 50_000.0 },
        "initial_rps": 1000.0,
        "constraints": [
            { "type": "Setpoint", "id": "pid", "metric": "LatencyP99", "target": 10.0,
              "gains": { "kp": 0.3, "ki_per_s": 0.05 } },
            { "type": "Threshold", "id": "errors", "metric": "ErrorRate", "threshold": 5.0 },
            { "type": "Threshold", "id": "queue", "metric": { "name": "queue_depth" },
              "threshold": 1000.0 },
        ],
    }));
    let measured = |p99_ms, error_rate| {
        let mut m = measured(p99_ms, error_rate);
        m.external_signals = vec![("queue_depth".into(), 10.0)];
        m
    };
    let start = ctrl.feed(10, &measured(5.0, 0.0));
    assert!(start > 1000.0, "all constraints are content: {start}");

    // Smoothed over about 9 s, then one cut per feedback delay.
    let after_errors = ctrl.feed(40, &measured(5.0, 0.10));
    assert!(
        after_errors < start * 0.95,
        "from {start} to {after_errors}"
    );
    assert_eq!(ctrl.controller.last_binding(), Some("errors"));

    let grown = ctrl.feed(120, &measured(5.0, 0.0));
    let mut deep_queue = measured(5.0, 0.0);
    deep_queue.external_signals = vec![("queue_depth".into(), 2000.0)];
    let after_queue = ctrl.feed(40, &deep_queue);
    assert!(after_queue < grown * 0.95, "from {grown} to {after_queue}");
    assert_eq!(ctrl.controller.last_binding(), Some("queue"));

    let grown = ctrl.feed(120, &measured(5.0, 0.0));
    let after_latency = ctrl.feed(40, &measured(20.0, 0.0));
    assert!(
        after_latency < grown * 0.95,
        "from {grown} to {after_latency}"
    );
    assert_eq!(ctrl.controller.last_binding(), Some("pid"));
}

#[test]
fn switching_to_another_constraint_is_smooth() {
    let mut ctrl = Adaptive::new(json!({
        "bounds": { "min_rps": 10.0, "max_rps": 50_000.0 },
        "initial_rps": 1000.0,
        "constraints": [
            { "type": "Threshold", "id": "errors", "metric": "ErrorRate", "threshold": 1.0 },
            { "type": "Setpoint", "id": "pid", "metric": "LatencyP99", "target": 50.0,
              "gains": { "kp": 0.3, "ki_per_s": 0.05, "kd_s": 0.5 } },
        ],
    }));
    ctrl.feed(15, &measured(30.0, 0.10));
    for ms in [30.0, 45.0, 60.0] {
        let before = ctrl.controller.current_rate();
        let after = ctrl.feed(1, &measured(ms, 0.0));
        assert!(
            (after / before - 1.0).abs() < 0.2,
            "from {before} to {after}"
        );
    }
}

#[test]
fn rate_change_is_limited() {
    // The limits apply per 3 s; gains this high would do far more.
    let mut ctrl = Adaptive::new(json!({
        "bounds": { "min_rps": 10.0, "max_rps": 1_000_000.0 },
        "initial_rps": 1000.0,
        "constraints": [
            { "type": "Setpoint", "id": "pid", "metric": "LatencyP99", "target": 1.0,
              "gains": { "kp": 100.0, "ki_per_s": 100.0 }, "smoother": { "type": "None" } },
        ],
        "rate_change_limits": { "max_increase_pct": 0.2, "max_decrease_pct": 0.3 },
    }));
    let after = ctrl.feed(3, &measured(100.0, 0.0));
    assert!((after - 700.0).abs() < 1.0, "fell to {after}");
}

#[test]
fn only_automatic_gains_need_tuning() {
    for (gains, tuning) in [
        (json!({}), 1.0),
        (json!({ "kp": 0.3, "ki_per_s": 0.05 }), 0.0),
    ] {
        let mut ctrl = Adaptive::new(json!({
            "bounds": { "min_rps": 10.0, "max_rps": 50_000.0 },
            "initial_rps": 1000.0,
            "constraints": [
                { "type": "Setpoint", "id": "pid", "metric": "LatencyP99", "target": 100.0,
                  "gains": gains },
            ],
        }));
        ctrl.feed(1, &measured(80.0, 0.0));
        let info = ctrl.controller.controller_info();
        assert_eq!(info.params["constraints"][0]["state"]["tuning"], tuning);
    }
}

#[test]
fn invalid_configuration_is_an_error() {
    let clock = Arc::new(TestClock::new());
    for config in [
        json!({ "type": "Step", "steps": [] }),
        json!({ "type": "Static", "rps": -1.0 }),
        json!({ "type": "Adaptive", "bounds": { "min_rps": 10.0, "max_rps": 1.0 }, "constraints": [] }),
    ] {
        let parsed: RateConfig = serde_json::from_value(config.clone()).unwrap();
        let built = build_rate_controller(
            &parsed,
            &ControlTiming {
                control_interval: INTERVAL,
                metrics_delay: Duration::ZERO,
                request_timeout: Duration::from_secs(30),
                test_duration: Duration::from_secs(60),
            },
            clock.now(),
            clock.clone(),
            None,
        );
        assert!(built.is_err(), "{config}");
    }
}

/// What the recorder is for only works if it does not change anything itself.
#[test]
fn a_recorded_controller_behaves_like_the_one_inside() {
    let run = |config: &Value, dir: Option<&Path>| {
        let clock = Arc::new(TestClock::new());
        let timing = ControlTiming {
            control_interval: INTERVAL,
            metrics_delay: Duration::ZERO,
            request_timeout: Duration::from_secs(30),
            test_duration: Duration::from_secs(60),
        };
        let config: RateConfig = serde_json::from_value(config.clone()).unwrap();
        let start = clock.now();
        let mut c = build_rate_controller(&config, &timing, start, clock.clone(), None).unwrap();
        if let Some(dir) = dir {
            c = recorder::record_to(dir, c, &config, &timing);
        }
        let mut seen = vec![];
        for tick in 0..12 {
            clock.advance(INTERVAL);
            match tick {
                4 => c.pause(300.0),
                5 => c.resume_from(400.0),
                8 => {
                    let answer = c.apply_update("set_max_rps", &json!({ "max_rps": 350.0 }));
                    seen.push(format!("{answer:?}"));
                }
                _ => {
                    let p99 = if tick < 9 { 20.0 } else { 900.0 };
                    seen.push(format!("{:?}", c.update(&measured(p99, 0.0))));
                }
            }
            let now = (c.current_rate(), c.until_next_change(), c.take_change());
            let info = (c.controller_info(), c.controller_info_in_brief());
            seen.push(format!("{now:?} {info:?} {:?}", c.controller_state()));
            seen.push(format!("{:?} {:?}", c.last_binding(), c.warnings()));
        }
        seen.push(format!("{:?}", c.finish()));
        seen
    };
    let limited = json!({
        "type": "Adaptive",
        "bounds": { "min_rps": 10.0, "max_rps": 5000.0 },
        "initial_rps": 1000.0,
        "constraints": [
            { "type": "Threshold", "id": "p99", "metric": "LatencyP99", "threshold": 100.0 },
        ],
    });
    let steps = json!({ "type": "Step", "steps": [["0s", 100.0], ["10s", 700.0]] });
    for (config, kinds) in [(limited, "cuuuupruuauuuw"), (steps, "cuuuuprtuuauuuw")] {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            run(&config, Some(dir.path())),
            run(&config, None),
            "{config}"
        );
        let files: Vec<_> = dir.path().read_dir().unwrap().collect();
        assert_eq!(files.len(), 1, "{files:?}");
        let lines = std::fs::read_to_string(files[0].as_ref().unwrap().path()).unwrap();
        let written: String = lines.lines().filter_map(|l| l.chars().next()).collect();
        assert_eq!(written, kinds, "{lines}");
    }
}

/// A test that builds a controller without the recorder is missing in every
/// recording, and nobody would notice.
#[test]
fn tests_build_their_controllers_through_the_recorder() {
    fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in dir.read_dir().unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|e| e == "rs") {
                found.push(path);
            }
        }
    }
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = vec![];
    for package in crates.read_dir().unwrap() {
        let tests = package.unwrap().path().join("tests");
        if tests.is_dir() {
            sources(&tests, &mut files);
        }
    }
    let mut builders = 0;
    for path in files {
        let text = std::fs::read_to_string(&path).unwrap();
        let mut code = text.lines().map(str::trim_start);
        let is_recorder = path.ends_with("control_sim/recorder.rs");
        if is_recorder || !code.any(|l| !l.starts_with("//") && l.contains("build_rate_controller"))
        {
            continue;
        }
        builders += 1;
        // The compiler does not accept a second import of this name.
        assert!(
            text.contains("use recorder::build_rate_controller;")
                || text.contains("use control_sim::recorder::build_rate_controller;"),
            "{} has to use the function of control_sim/recorder.rs",
            path.display()
        );
        let around = format!("netanvil_core::{}", "build_rate_controller");
        assert!(!text.contains(&around), "{} calls {around}", path.display());
    }
    assert!(builders > 0);
}
