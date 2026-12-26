//! The JSON form of a test, which users write and a leader stores.

use std::time::Duration;

use netanvil_types::{
    BoundsConfig, IncreasePolicyConfig, ProtocolConfig, RateConfig, TestConfig, WarmupConfig,
};
use serde_json::{json, Value};

/// A test with only what has to be given, and `extra`.
fn read(extra: Value) -> Result<TestConfig, String> {
    let mut test = json!({
        "targets": ["http://localhost"], "duration": "60s",
        "rate": {"type": "Static", "rps": 100.0},
    });
    for (name, value) in extra.as_object().unwrap() {
        test[name] = value.clone();
    }
    serde_json::from_value(test).map_err(|e| e.to_string())
}

fn adaptive(extra: Value) -> Result<TestConfig, String> {
    let mut rate = json!({
        "type": "Adaptive", "bounds": {"min_rps": 1.0, "max_rps": 10.0}, "constraints": [],
    });
    for (name, value) in extra.as_object().unwrap() {
        rate[name] = value.clone();
    }
    read(json!({ "rate": rate }))
}

/// What an option in a submitted test does is never left open.
#[test]
fn unknown_fields_are_errors() {
    let parse = |field: &str, value: serde_json::Value| {
        let mut config = serde_json::json!({
            "targets": ["127.0.0.1:1"], "duration": "1s",
            "rate": {"type": "Static", "rps": 1.0},
        });
        config[field] = value;
        serde_json::from_value::<TestConfig>(config).map_err(|e| e.to_string())
    };
    let redis = |field: &str| {
        let mut redis = serde_json::json!({"type": "Redis", "command": "PING", "args": []});
        redis[field] = "example".into();
        redis
    };
    let http = |field: &str, value: serde_json::Value| {
        let mut http = serde_json::json!({"type": "Http"});
        http[field] = value;
        http
    };
    let base46 = http("body", serde_json::json!({"base46": "x"}));
    parse("max_requests", 1.into()).unwrap();
    parse("protocol", redis("password")).unwrap();
    parse("scheduler", serde_json::json!({"Poisson": {"seed": 1}})).unwrap();
    for (field, value) in [
        ("max_request", 1.into()),
        // Once it was there.
        ("method", "PUT".into()),
        ("protocol", http("methud", "PUT".into())),
        (
            "protocol",
            http("tls_client", serde_json::json!({"client_kye": "x"})),
        ),
        (
            "protocol",
            http("connections", serde_json::json!({"max_connection": 1})),
        ),
        ("protocol", base46.clone()),
        ("protocol", redis("pasword")),
        ("scheduler", serde_json::json!({"Poisson": {"sed": 1}})),
        (
            "protocol",
            http(
                "response_signal_headers",
                serde_json::json!([{"header": "x", "name": "y"}]),
            ),
        ),
    ] {
        let error = parse(field, value.clone()).unwrap_err();
        let expected = match value == base46 {
            true => "expected a string, or an object with only `base64`",
            false => "unknown field",
        };
        assert!(error.contains(expected), "{field}: {error}");
    }
}

#[test]
fn stored_tests_have_no_secrets() {
    let config = |extra: serde_json::Value| {
        let mut config = serde_json::to_value(TestConfig::default()).unwrap();
        for (name, value) in extra.as_object().unwrap() {
            config[name] = value.clone();
        }
        serde_json::from_value::<TestConfig>(config).unwrap()
    };
    let http = |tls_client: Value| json!({"protocol": {"type": "Http", "tls_client": tls_client}});
    let key = "-----BEGIN PRIVATE KEY-----\nc2VjcmV0\n";
    for extra in [
        http(serde_json::json!({"client_cert": "public", "client_key": key})),
        http(serde_json::json!({"client_cert": format!("public\n{key}")})),
        http(serde_json::json!({"ca_cert": key})),
        serde_json::json!({"protocol": {"type": "Redis", "password": "c2VjcmV0"}}),
        serde_json::json!({"external_metrics": {"url": "http://me:c2VjcmV0@a/", "field": "x"}}),
        serde_json::json!({"targets": ["redis://a:1", "redis://:c2VjcmV0@b:1"]}),
        serde_json::json!({"targets": ["http://c2VjcmV0@b/"]}),
        serde_json::json!({"external_metrics": {"url": "http:/me:c2VjcmV0@a/", "field": "x"}}),
        serde_json::json!({"external_metrics": {"url": "http:me:c2VjcmV0@a/", "field": "x"}}),
        serde_json::json!({"external_metrics": {"url": "//me:c2VjcmV0@a/", "field": "x"}}),
        serde_json::json!({"targets": ["http://me:x/c2VjcmV0@b/"]}),
        serde_json::json!({"targets": ["redis://:x/c2VjcmV0@b:1"]}),
    ] {
        let mut with_secret = config(extra.clone());
        assert!(!with_secret.lacks_secrets());
        assert!(with_secret.withhold_secrets());
        assert!(!with_secret.withhold_secrets(), "again");
        let stored = serde_json::to_string(&with_secret).unwrap();
        assert!(!stored.contains("c2VjcmV0"), "{stored}");
        let mut stored: TestConfig = serde_json::from_str(&stored).unwrap();
        assert!(stored.lacks_secrets(), "{extra}");
    }

    for extra in [
        http(serde_json::json!({"ca_cert": "public"})),
        serde_json::json!({"protocol": {"type": "Redis"}}),
        serde_json::json!({"external_metrics": {"url": "http://a/", "field": "x"}}),
        serde_json::json!({"targets": ["http://a/@me", "http://a?to=me@b"]}),
    ] {
        let mut public = config(extra);
        let before = serde_json::to_string(&public).unwrap();
        assert!(!public.withhold_secrets());
        assert_eq!(serde_json::to_string(&public).unwrap(), before);
        assert!(!public.lacks_secrets());
    }
}

#[test]
fn missing_fields_have_the_defaults_of_the_configuration() {
    let minimal = serde_json::to_value(read(json!({})).unwrap()).unwrap();
    let mut config = serde_json::to_value(TestConfig::default()).unwrap();
    for field in ["targets", "duration", "rate"] {
        config[field] = minimal[field].clone();

        let mut without = minimal.clone();
        without.as_object_mut().unwrap().remove(field);
        let error = serde_json::from_value::<TestConfig>(without).unwrap_err();
        assert!(error
            .to_string()
            .contains(&format!("missing field `{field}`")));
    }
    assert_eq!(minimal, config);

    // Also inside of the parts.
    for (part, given) in [
        ("protocol", json!({"type": "Http"})),
        ("protocol", json!({"type": "Http", "connections": {}})),
        ("protocol", json!({"type": "Tcp"})),
        ("protocol", json!({"type": "Udp"})),
        ("protocol", json!({"type": "Dns"})),
        ("protocol", json!({"type": "Redis"})),
    ] {
        read(json!({ part: given })).unwrap_or_else(|e| panic!("{part} {given}: {e}"));
    }
    let protocol = read(json!({"protocol": {"type": "Udp"}})).unwrap().protocol;
    assert_eq!(protocol, ProtocolConfig::Udp(Default::default()));
    let http = json!({"type": "Http", "connections": {"max_connections": 3}});
    let protocol = read(json!({ "protocol": http })).unwrap().protocol;
    let mut expected = ProtocolConfig::default();
    expected.connections_mut().unwrap().max_connections = Some(3);
    assert_eq!(protocol, expected);
}

#[test]
fn options_of_connections_are_the_same_ones_to_read_and_to_change() {
    for mut protocol in [
        ProtocolConfig::Http(Default::default()),
        ProtocolConfig::Tcp(Default::default()),
        ProtocolConfig::Udp(Default::default()),
        ProtocolConfig::Dns(Default::default()),
        ProtocolConfig::Redis(Default::default()),
    ] {
        let name = protocol.kind().name();
        let changed = protocol.connections_mut().map(|connections| {
            connections.max_connections = Some(3);
            connections.clone()
        });
        assert_eq!(protocol.connections(), changed.as_ref(), "{name}");
        let has_some = serde_json::to_value(&protocol).unwrap()["connections"].is_object();
        assert_eq!(changed.is_some(), has_some, "{name}");
    }
}

#[test]
fn an_error_in_the_options_of_a_protocol_says_which_one() {
    let error = |options: Value| {
        read(json!({ "protocol": options }))
            .unwrap_err()
            .to_string()
    };
    let wrong = error(json!({"type": "Http", "connections": {"max_connections": "x"}}));
    assert!(
        wrong.starts_with("connections.max_connections: "),
        "{wrong}"
    );
    let unknown = error(json!({"type": "Redis", "databse": 1}));
    assert!(unknown.starts_with("databse: unknown field"), "{unknown}");
    // This is about none in particular.
    let twice = r#"{"type": "Dns", "domains": ["a"], "domains": ["b"]}"#;
    let twice = serde_json::from_str::<ProtocolConfig>(twice).unwrap_err();
    assert_eq!(twice.to_string(), "duplicate field `domains`");
}

/// In both directions, and nowhere as a number or an object.
#[test]
fn durations_are_text_everywhere() {
    let test = json!({
        "duration": "90s", "control_interval": "1.5s", "warmup": "5s", "drain_timeout": "0s",
        "timeout": "0.25s", "protocol": {"type": "Http", "connect_timeout": "7s"},
        "plugin": {"plugin_type": "Lua", "source": "",
                   "limits": {"load_timeout": "2s", "call_timeout": "0.02s", "memory_mb": 64}},
        "rate": {
            "type": "Adaptive", "bounds": {"min_rps": 1.0, "max_rps": 10.0},
            "warmup": {"rps": 5.0, "duration": "1.250000001s"},
            "constraints": [
                {"type": "Setpoint", "id": "p99", "metric": "LatencyP99", "target": 5.0,
                 "gains": {"autotune_duration": "4s"}}],
            "cooldown": {"feedback_delay": "6s"},
            "floor": {"window": "11s"},
        },
    });
    let config = read(test.clone()).unwrap();
    assert_eq!(config.duration, Duration::from_secs(90));
    assert_eq!(config.timeout, Some(Duration::from_millis(250)));
    let written = serde_json::to_value(&config).unwrap();
    fn compare(given: &Value, written: &Value) {
        match given {
            Value::Object(fields) => fields.iter().for_each(|(k, v)| compare(v, &written[k])),
            Value::Array(items) => items
                .iter()
                .zip(written.as_array().unwrap())
                .for_each(|(a, b)| compare(a, b)),
            other => assert_eq!(other, written),
        }
    }
    compare(&test, &written);
    let udp = json!({"protocol": {"type": "Udp", "loss_timeout": "3s"}});
    compare(
        &udp,
        &serde_json::to_value(read(udp.clone()).unwrap()).unwrap(),
    );

    let steps = json!({"type": "Step", "steps": [["0s", 5.0], ["9.000000001s", 6.0]]});
    let config = read(json!({"rate": steps})).unwrap();
    assert_eq!(serde_json::to_value(&config.rate).unwrap(), steps);

    for wrong in [
        json!(5),
        json!({"secs": 5, "nanos": 0}),
        json!("-1s"),
        json!("soon"),
        json!("NaN"),
    ] {
        for field in ["duration", "timeout"] {
            assert!(read(json!({ field: wrong })).is_err(), "{field}: {wrong}");
        }
        let step = json!({"type": "Step", "steps": [[wrong, 5.0]]});
        assert!(read(json!({ "rate": step })).is_err(), "{wrong}");
    }
    let error = read(json!({"timeout": 5})).unwrap_err();
    assert!(
        error.contains("expected a duration such as \"30s\""),
        "{error}"
    );
}

#[test]
fn a_summary_has_the_rate_and_the_duration() {
    let config = TestConfig {
        targets: vec!["http://localhost".into()],
        duration: Duration::from_secs(60),
        rate: RateConfig::Adaptive {
            bounds: BoundsConfig {
                min_rps: 10.0,
                max_rps: 50000.0,
            },
            warmup: Some(WarmupConfig {
                rps: 10.0,
                duration: Duration::from_secs(10),
            }),
            initial_rps: None,
            constraints: vec![],
            increase: None,
            cooldown: None,
            floor: None,
            rate_change_limits: None,
        },
        ..Default::default()
    };
    let summary = config.summary();
    for part in ["Adaptive", "50000", "60s", "1 target"] {
        assert!(summary.contains(part), "{part}: {summary}");
    }
}

#[test]
fn rate_policies_can_be_read_and_stored() {
    let policies = |extra| {
        let json = serde_json::to_string(&adaptive(extra).unwrap()).unwrap();
        match serde_json::from_str::<TestConfig>(&json).unwrap().rate {
            RateConfig::Adaptive {
                increase,
                cooldown,
                floor,
                rate_change_limits,
                ..
            } => (increase, cooldown, floor, rate_change_limits),
            other => panic!("{other:?}"),
        }
    };
    let (increase, cooldown, floor, limits) = policies(json!({
        "increase": {"type": "Additive", "increment": 5.0},
        "cooldown": {"min_ticks": 4, "feedback_delay": "12s"},
        "floor": {"window": "2m"},
        "rate_change_limits": {"max_increase_pct": 0.1},
    }));
    assert!(matches!(
        increase,
        Some(IncreasePolicyConfig::Additive { increment }) if increment == 5.0
    ));
    let cooldown = cooldown.unwrap();
    assert_eq!(cooldown.min_ticks, 4);
    assert_eq!(cooldown.feedback_delay, Some(Duration::from_secs(12)));
    assert_eq!(cooldown.recovery_multiplier, 1.5);
    let floor = floor.unwrap();
    assert_eq!(floor.window, Duration::from_secs(120));
    assert_eq!(floor.fraction, 0.8);
    assert_eq!(limits.unwrap().max_increase_pct, 0.1);

    let (increase, cooldown, floor, limits) = policies(json!({}));
    assert!(increase.is_none() && cooldown.is_none() && limits.is_none());
    assert!(floor.is_none(), "omitted means default");
    let (_, _, floor, _) = policies(json!({"floor": null}));
    assert_eq!(floor.unwrap().fraction, 0.0, "null means disabled");
}

#[test]
fn mistakes_in_a_rate_are_errors() {
    for (extra, message) in [
        (json!({"cooldwon": {}}), "cooldwon"),
        (json!({"cooldown": {"ticks": 1}}), "ticks"),
        (json!({"floor": {"percent": 1}}), "percent"),
        (
            json!({"warmup": {"rps": 5.0, "duration": "5s", "rate": 1}}),
            "rate",
        ),
        (json!({"cooldown": {"feedback_delay": "soon"}}), "soon"),
        (json!({"floor": {"window": "soon"}}), "soon"),
    ] {
        let error = adaptive(extra.clone()).unwrap_err();
        assert!(error.contains(message), "{extra}: {error}");
    }
}
