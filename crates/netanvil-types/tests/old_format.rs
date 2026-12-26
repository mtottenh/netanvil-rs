//! Tests in the formats of older versions. The files in `old` were written by the
//! code of these versions. They must not be changed.

use std::time::Duration;

use netanvil_types::old_format::{
    explain_rate, explain_test, read_between_releases, read_rate, read_test,
};
use netanvil_types::*;
use serde_json::{json, Map, Value};

const MARKER: &str = "c2VjcmV0";

/// By name, as a leader daemon has stored them, and as an agent got them.
fn written_by_0_1_36() -> (Map<String, Value>, Map<String, Value>) {
    let mut file: Value = serde_json::from_str(include_str!("old/0.1.36.json")).unwrap();
    let mut take = |name: &str| match file[name].take() {
        Value::Object(tests) => tests,
        other => panic!("{name}: {other}"),
    };
    (take("stored"), take("start"))
}

/// By name, as a leader daemon has stored them.
fn written_by_8caa32d() -> Map<String, Value> {
    serde_json::from_str(include_str!("old/8caa32d.json")).unwrap()
}

/// By name, as a leader daemon has stored them. The last form in which the options of
/// HTTP and of connections were not in the protocol.
fn written_by_69ae842() -> Map<String, Value> {
    serde_json::from_str(include_str!("old/69ae842.json")).unwrap()
}

/// All of them with their names.
fn all() -> Vec<(String, Value)> {
    let (stored, start) = written_by_0_1_36();
    let stored = stored.into_iter().map(|(n, e)| (n, e["spec"].clone()));
    let all = stored.chain(start).chain(written_by_8caa32d());
    all.chain(written_by_69ae842()).collect()
}

fn read(name: &str, old: &Value) -> TestConfig {
    read_test(old).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn to_json(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

#[test]
fn both_forms_are_read_as_the_same_valid_test() {
    let (stored, start) = written_by_0_1_36();
    assert_eq!((stored.len(), start.len()), (10, 12));
    for (name, entry) in &stored {
        let test = read(name, &entry["spec"]);
        let same = read(name, &start[name]);
        assert_eq!(to_json(&test), to_json(&same), "{name}");
    }
    for (name, test) in all() {
        let result = read(&name, &test).validate();
        result.unwrap_or_else(|e| panic!("{name}: {e}"));
    }
}

#[test]
fn every_field_of_0_1_36_keeps_its_value() {
    let (stored, start) = written_by_0_1_36();
    let expected = TestConfig {
        targets: vec!["http://a.example/x?y=1".into(), "https://b.example/".into()],
        duration: Duration::from_secs(120),
        rate: RateConfig::Static { rps: 500.5 },
        cores: 3,
        timeout: Some(Duration::from_millis(1500)),
        external_metrics: Some(MetricsSource {
            url: "http://m.example/load".into(),
            field: "load".into(),
        }),
        max_requests: Some(1000),
        max_errors: Some(7),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            method: "PUT".into(),
            headers: vec![("X-A".into(), "1".into()), ("X-A".into(), "2".into())],
            connections: ConnectionConfig {
                connection_policy: ConnectionPolicy::Mixed {
                    persistent_ratio: 0.5,
                    connection_lifetime: Some(ValueDistribution::Uniform { min: 10, max: 20 }),
                },
                ..Default::default()
            },
            error_threshold: 500,
            http_version: HttpVersion::Http2,
            health_sample_rate: 0.25,
            ..Default::default()
        }),
        ..Default::default()
    };
    let http = read("http", &stored["http"]["spec"]);
    assert_eq!(to_json(&http), to_json(&expected));

    let expected = TestConfig {
        targets: vec!["https://a.example/".into()],
        duration: Duration::from_millis(90_500),
        rate: RateConfig::Adaptive {
            bounds: BoundsConfig {
                min_rps: 1.0,
                max_rps: 9.0,
            },
            warmup: None,
            initial_rps: None,
            constraints: vec![ConstraintConfig::Setpoint(SetpointConstraintConfig {
                id: "s".into(),
                metric: MetricRef::Internal(InternalMetric::LatencyP90),
                smoother: None,
                target: 1.0,
                gains: GainsConfig::Auto {
                    autotune_duration: Duration::new(4, 1),
                    smoothing: 0.2,
                },
            })],
            increase: Some(IncreasePolicyConfig::Multiplicative {
                factor: 1.2,
                congestion_avoidance: Some(CongestionAvoidanceConfig {
                    trigger_threshold: 0.8,
                    ..Default::default()
                }),
            }),
            cooldown: Some(CooldownPolicyConfig {
                min_ticks: 3,
                ..Default::default()
            }),
            floor: Some(FloorPolicyConfig {
                fraction: 0.5,
                window: Duration::from_secs(30),
            }),
            rate_change_limits: Some(RateChangeLimitsConfig {
                max_increase_pct: 0.1,
                ..Default::default()
            }),
        },
        timeout: Some(Duration::from_secs(3)),
        max_in_flight: InFlightCap::Limit(77.try_into().unwrap()),
        control_interval: Duration::from_secs(5),
        warmup: Some(Duration::from_secs(6)),
        max_refused: Some(8),
        drain_timeout: Some(Duration::ZERO),
        max_bytes: Some(9),
        event_log: Some(EventLogOutput {
            output_dir: "events".into(),
            sample_rate: 0.5,
        }),
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            connect_timeout: Duration::from_secs(2),
            dns_mode: Some(DnsMode::PreferV6),
            connections: ConnectionConfig {
                max_connections: Some(40),
                connection_policy: ConnectionPolicy::KeepAlive,
                tcp_fast_open: false,
            },
            bandwidth: Some(56_000),
            tls_client: Some(TlsClientConfig {
                client_cert: Some("cert".into()),
                client_key: Some("secret-2".into()),
                ca_cert: Some("ca".into()),
                verify_server: false,
                sni_override: Some("sni.example".into()),
                cipher_list: Some("TLS13_AES_128_GCM_SHA256".into()),
                disable_session_resumption: true,
            }),
            tracked_response_headers: vec!["X-Cache".into()],
            check_md5: true,
            response_signal_headers: vec![ResponseSignalConfig {
                header: "X-Load".into(),
                signal_name: Some("load".into()),
                aggregation: SignalAggregation::Max,
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    let read = read("all_fields", &start["all_fields"]);
    assert_eq!(to_json(&read), to_json(&expected));
}

#[test]
fn rates_and_protocols_of_0_1_36_keep_their_values() {
    let (stored, start) = written_by_0_1_36();
    let test = |name: &str| to_json(&read(name, &stored[name]["spec"]));

    let tcp = test("tcp");
    let steps = json!([["0s", 10.0], ["90s", 20.0]]);
    assert_eq!(tcp["rate"], json!({"type": "Step", "steps": steps}));
    assert_eq!(tcp["scheduler"], json!({"Poisson": {"seed": 42}}));
    assert_eq!(
        tcp["protocol"]["connections"]["connection_policy"],
        "AlwaysNew"
    );
    assert_eq!(tcp["protocol"]["mode"], "rr");
    let sizes = json!({"type": "Normal", "params": {"mean": 100.0, "stddev": 5.0}});
    assert_eq!(tcp["protocol"]["response_size"], sizes);
    assert_eq!(test("tcp_echo")["protocol"]["framing"], "length-prefix:4");
    assert_eq!(test("udp")["protocol"]["payload_hex"], "00ff");
    assert_eq!(test("redis")["protocol"]["args"], json!(["k", "v"]));
    assert_eq!(test("wasm")["plugin"]["source"], "AGFzbf8=");

    let dns = test("dns");
    assert_eq!(dns["protocol"]["domains"], "a.example,b.example");
    let rate = &dns["rate"];
    let old = &stored["dns"]["spec"]["rate"];
    let warmup = json!({"rps": 20.0, "duration": "2.5s"});
    assert_eq!(rate["warmup"], warmup);
    assert_eq!(rate["initial_rps"], 15.0);
    // Nobody could choose a floor in this form, and null would mean none.
    assert_eq!(rate.get("floor"), None);
    let constraints = rate["constraints"].as_array().unwrap();
    assert_eq!(
        constraints.len(),
        old["constraints"].as_array().unwrap().len()
    );
    for (new, old) in constraints
        .iter()
        .zip(old["constraints"].as_array().unwrap())
    {
        for (field, value) in old.as_object().unwrap() {
            match field.as_str() {
                "tracking_gain" => assert_eq!(new.get(field), None),
                "gains" => {}
                _ => assert_eq!(new[field], *value, "{field} of {old}"),
            }
        }
    }
    let gains = |id: &str| {
        let constraint = constraints.iter().find(|c| c["id"] == id).unwrap();
        constraint["gains"].clone()
    };
    let auto = |duration: &str, smoothing: f64| json!({"autotune_duration": duration, "smoothing": smoothing});
    assert_eq!(gains("auto"), auto("4.5s", 0.2));
    assert_eq!(gains("plain"), auto("3s", 0.3));
    // 0.1.36 has ignored gains of one's own, and stored what it did instead.
    assert_eq!(gains("manual"), auto("3s", 0.3));

    let additive = read("additive", &start["additive"]).rate;
    let increase = json!({"type": "Additive", "increment": 5.0});
    assert_eq!(to_json(&additive)["increase"], increase);
}

#[test]
fn what_development_versions_have_stored_can_be_read() {
    let old = written_by_8caa32d();
    let udp = to_json(&read("udp", &old["udp"]));
    assert_eq!(udp["protocol"]["loss_timeout"], json!("2s"));
    assert_eq!(udp["max_in_flight"], "unlimited");
    assert_eq!(udp["drain_timeout"], json!("1.5s"));
    assert_eq!(udp["criteria"].as_array().unwrap().len(), 1);
    let adaptive = to_json(&read("adaptive", &old["adaptive"]));
    assert_eq!(adaptive["rate"]["floor"]["fraction"], 0.0);
    let http = &adaptive["protocol"];
    assert_eq!(http["body"], json!({"base64": "/w=="}));
    assert_eq!(http["connections"]["max_connections"], 7);
    assert_eq!(http["tls_client"]["client_key"], "[not stored]");
}

/// Options of HTTP and of its connections, by their names of today.
const OF_HTTP: [&str; 13] = [
    "method",
    "headers",
    "body",
    "error_threshold",
    "http_version",
    "connect_timeout",
    "dns_mode",
    "tls_client",
    "bandwidth",
    "tracked_response_headers",
    "check_md5",
    "response_signal_headers",
    "health_sample_rate",
];

#[test]
fn options_of_a_protocol_were_beside_it() {
    let old = written_by_69ae842();
    assert_eq!(old.len(), 8);
    for (name, old) in &old {
        // The same with every value in its place of today.
        let mut expected = old.clone();
        let fields = expected.as_object_mut().unwrap();
        let mut connections = fields.remove("connections").unwrap();
        let mut take = |field: &str| match field {
            "connect_timeout" | "dns_mode" => connections[field].take(),
            _ => fields.remove(field).unwrap(),
        };
        let of_http = OF_HTTP.map(|field| (field.to_owned(), take(field)));
        for moved in ["connect_timeout", "dns_mode"] {
            connections.as_object_mut().unwrap().remove(moved);
        }
        let protocol = &mut expected["protocol"];
        if protocol.is_null() {
            *protocol = Map::from_iter(of_http).into();
            protocol["type"] = "Http".into();
        }
        if !["Udp", "Dns"].map(Value::from).contains(&protocol["type"]) {
            protocol["connections"] = connections;
        }
        assert_eq!(to_json(&read(name, old)), expected, "{name}");

        let explanation = explain_test(old).unwrap();
        let what = "this is the format of versions built from source after release 0.1.36";
        assert!(explanation.starts_with(what), "{explanation}");
        // Defaults are no loss.
        assert!(!explanation.contains("left out"), "{explanation}");
    }
}

#[test]
fn an_explanation_says_which_options_had_no_effect() {
    let left_out = |old: &Value| {
        let explanation = explain_test(old).unwrap();
        let (_, left_out) = explanation.split_once("Without an effect on ").unwrap();
        let (left_out, _) = left_out.split_once(". The same test").unwrap();
        left_out.to_owned()
    };
    let old = written_by_69ae842();
    let mut udp = old["udp"].clone();
    udp["method"] = "PUT".into();
    udp["connections"]["max_connections"] = 5.into();
    udp["connections"]["connect_timeout"] = "5000ms".into(); // the default
    let expected = "udp and left out: connections.max_connections, method";
    assert_eq!(left_out(&udp), expected);
    let same = to_json(&read("udp", &old["udp"]));
    assert_eq!(to_json(&read("udp", &udp)), same);

    // Those of connections have one on Redis.
    let mut redis = old["redis"].clone();
    redis["check_md5"] = true.into();
    redis["connections"]["dns_mode"] = "V4".into();
    let expected = "redis and left out: check_md5, connections.dns_mode";
    assert_eq!(left_out(&redis), expected);

    let (stored, _) = written_by_0_1_36();
    let mut udp = stored["udp"]["spec"].clone();
    udp["error_status_threshold"] = 0.into();
    assert_eq!(left_out(&udp), "udp and left out: error_status_threshold");
}

/// Its values are those of today, unlike those of the releases.
#[test]
fn only_places_have_changed_since_versions_after_0_1_36() {
    let mut old = written_by_69ae842()["http"].clone();
    old["timeout"] = Value::Null;
    assert_eq!(read("http", &old).timeout, None);
    old.as_object_mut().unwrap().remove("timeout");
    assert_eq!(read("http", &old).timeout, None);

    let of_gains = |gains: Value| {
        let mut old = old.clone();
        old["rate"] = with_gains(gains, json!({}))[0].clone();
        old
    };
    let own = json!({"kp": 0.1, "ki_per_s": 0.2, "kd_s": 0.3});
    let rate = read("gains", &of_gains(own.clone())).rate;
    assert_eq!(gains_of(&rate), own);
    // This was a mistake then as well.
    assert_eq!(explain_test(&of_gains(json!({"kp": 0.1}))), None);

    // The releases ignored that a signal was missing, unless a test said otherwise.
    let setpoint = json!({"type": "Setpoint", "id": "a", "metric": {"name": "load"},
        "target": 1.0, "gains": own});
    old["rate"] = json!({"type": "Adaptive", "bounds": {"min_rps": 1.0, "max_rps": 2.0},
        "constraints": [setpoint]});
    let rate = to_json(&read("a signal", &old).rate);
    assert_eq!(rate["constraints"][0]["metric"]["on_missing"], "Hold");

    // The number that they wrote if nobody had chosen a limit.
    old["connections"]["max_connections"] = 100.into();
    let protocol = read("a limit", &old).protocol;
    assert_eq!(protocol.connections().unwrap().max_connections, Some(100));
}

/// They write out what that version did by default, so it has to be the right one.
#[test]
fn a_single_field_tells_which_version_a_test_is_for() {
    const RELEASE: &str = "release 0.1.36 and older";
    const LATER: &str = "versions built from source after release 0.1.36";
    let test = |field: &str, value: Value| {
        let mut test = json!({"targets": ["http://a/"], "duration": "5s",
            "rate": {"type": "Static", "rps": 1.0}});
        match field.split_once('.') {
            Some((outer, inner)) => test[outer][inner] = value,
            None => test[field] = value,
        }
        test
    };
    for (field, value, version, timeout) in [
        ("num_cores", json!(1), RELEASE, json!("30s")),
        ("autostop_threshold", json!(1), RELEASE, json!("30s")),
        ("warmup_duration", json!("1s"), RELEASE, json!("30s")),
        ("dns_mode", json!("V4"), RELEASE, json!("30s")),
        (
            "connections.request_timeout",
            json!("7s"),
            RELEASE,
            json!("7s"),
        ),
        ("error_threshold", json!(1), LATER, Value::Null),
        ("bandwidth", json!(1), LATER, Value::Null),
        ("check_md5", json!(true), LATER, Value::Null),
        ("connections.max_connections", json!(1), LATER, Value::Null),
        // The releases had these only beside a rate in another form,
        ("connections.dns_mode", json!("V4"), LATER, Value::Null),
        (
            "connections.connect_timeout",
            json!("1s"),
            LATER,
            Value::Null,
        ),
    ] {
        let test = test(field, value);
        let explanation = explain_test(&test).unwrap_or_else(|| panic!("{field}"));
        let what = format!("this is the format of {version}");
        assert!(explanation.starts_with(&what), "{field}: {explanation}");
        assert_eq!(to_json(&read(field, &test))["timeout"], timeout, "{field}");
        let as_later = read_between_releases(&test);
        assert_eq!(as_later.is_ok(), version == LATER, "{field}");
    }
    // which are therefore from a release.
    let mut start = test("connections.dns_mode", json!("V4"));
    start["duration"] = json!({"secs": 5, "nanos": 0});
    start["rate"] = json!({"Static": {"rps": 1.0}});
    assert!(explain_test(&start).unwrap().contains(RELEASE));

    // What these protocols waited for has not changed since.
    for (protocol, target) in [("Udp", "udp://a:1"), ("Dns", "dns://a:1")] {
        let mut test = test("connections.connection_policy", json!("KeepAlive"));
        test["targets"] = json!([target]);
        test["protocol"] = json!({"type": protocol, "domains": ["a"]});
        if protocol == "Udp" {
            test["protocol"].as_object_mut().unwrap().remove("domains");
        }
        let timeout = read(protocol, &test).request_timeout();
        assert_eq!(timeout, Duration::from_secs(5), "{protocol}");
        // Without them, nothing says that it is not from a release, which waited longer.
        test.as_object_mut().unwrap().remove("connections");
        let timeout = read(protocol, &test).request_timeout();
        assert_eq!(timeout, Duration::from_secs(30), "{protocol}");
    }
}

#[test]
fn a_mixture_of_the_old_and_the_current_form_is_neither() {
    let old = written_by_69ae842();
    for (name, protocol) in [
        ("http", json!({"type": "Http"})),
        ("http", json!({"type": "Http", "method": "GET"})),
        (
            "tcp",
            json!({"type": "Tcp", "connections": {"max_connections": 1}}),
        ),
    ] {
        let mut mixed = old[name].clone();
        assert!(explain_test(&mixed).is_some());
        mixed["protocol"] = protocol;
        assert_eq!(explain_test(&mixed), None, "{mixed}");
        assert!(read_test(&mixed).is_err());
    }
    let mut mixed = old["http"].clone();
    mixed["num_cores"] = 1.into();
    assert_eq!(explain_test(&mixed), None);
}

/// An `Adaptive` rate with one setpoint, in both old forms.
fn with_gains(gains: Value, more: Value) -> [Value; 2] {
    let mut setpoint = json!({"type": "Setpoint", "id": "s", "metric": "LatencyP99",
        "target": 50.0, "gains": gains});
    let more = more.as_object().unwrap().clone();
    setpoint.as_object_mut().unwrap().extend(more);
    let fields = json!({"bounds": {"min_rps": 1.0, "max_rps": 9.0}, "constraints": [setpoint]});
    let mut tagged = fields.clone();
    tagged["type"] = "Adaptive".into();
    [tagged, json!({"Adaptive": fields})]
}

fn gains_of(rate: &RateConfig) -> Value {
    to_json(rate)["constraints"][0]["gains"].clone()
}

#[test]
fn gains_that_were_stored_have_the_same_effect() {
    let gains = json!({"kp": 0.1, "ki": 0.2, "kd": 0.3});
    // As of development versions, which had the units of today.
    for old in with_gains(gains.clone(), json!({})) {
        let same = json!({"kp": 0.1, "ki_per_s": 0.2, "kd_s": 0.3});
        assert_eq!(gains_of(&read_rate(&old).unwrap()), same);
    }
    // 0.1.36 has ignored them.
    for old in with_gains(gains, json!({"tracking_gain": 0.5})) {
        let auto = to_json(&GainsConfig::default());
        assert_eq!(gains_of(&read_rate(&old).unwrap()), auto);
    }
}

#[test]
fn old_gains_in_a_request_are_never_taken_for_new_ones() {
    let (stored, _) = written_by_0_1_36();
    let new_test = to_json(&read("http", &stored["http"]["spec"]));
    for (gains, more, noted) in [
        (
            json!({"kp": 0.1, "ki": 0.2, "kd": 0.3}),
            json!({}),
            "`ki_per_s`",
        ),
        (json!({"kp": 0.1, "ki": 0.2}), json!({}), "other units"),
        (json!({"kp": 0.1, "kd": 0.2}), json!({}), "other units"),
        (json!({}), json!({"tracking_gain": 0.5}), "`tracking_gain`"),
    ] {
        for old in with_gains(gains, more) {
            let mut test = stored["http"]["spec"].clone();
            test["rate"] = old.clone();
            for (explanation, rate) in [
                (explain_rate(&old).unwrap(), ""),
                (explain_test(&test).unwrap(), "/rate"),
            ] {
                let (reason, new) = explanation.split_once(": {").unwrap();
                assert!(reason.contains(noted), "{explanation}");
                let new: Value = serde_json::from_str(&format!("{{{new}")).unwrap();
                let rate = new.pointer(rate).unwrap();
                let rate: RateConfig = serde_json::from_value(rate.clone()).unwrap();
                assert_eq!(gains_of(&rate), to_json(&GainsConfig::default()));
            }
            // Everything else has its new name already.
            let mut test = new_test.clone();
            test["rate"] = old;
            assert!(serde_json::from_value::<TestConfig>(test.clone()).is_err());
            let explanation = explain_test(&test).unwrap();
            assert!(explanation.contains(noted), "{explanation}");
            assert!(!explanation.contains("0.1.36 and older"), "{explanation}");
        }
    }
}

/// 0.1.36 took these beside gains of one's own, which it ignored.
#[test]
fn settings_of_the_tuning_are_kept_beside_old_gains() {
    let gains = |duration| json!({"kp": 0.1, "ki": 0.2, "kd": 0.3, "autotune_duration": duration, "smoothing": 0.5});
    let expected = json!({"autotune_duration": "5s", "smoothing": 0.5});
    let [tagged, _] = with_gains(gains(json!("5s")), json!({"tracking_gain": 0.5}));
    let [_, other] = with_gains(gains(json!({"secs": 5, "nanos": 0})), json!({}));
    for old in [tagged.clone(), other] {
        let (_, shown) = shown_rate(&old);
        assert_eq!(shown["constraints"][0]["gains"], expected);
    }
    assert_eq!(gains_of(&read_rate(&tagged).unwrap()), expected);
}

/// The reason, and what is shown.
fn shown_rate(old: &Value) -> (String, Value) {
    let explanation = explain_rate(old).unwrap();
    let (reason, shown) = explanation.split_once("current format: ").unwrap();
    (reason.to_owned(), serde_json::from_str(shown).unwrap())
}

#[test]
fn a_proportional_gain_alone_is_explained_in_the_old_format() {
    let [tagged, old] = with_gains(json!({"kp": 0.1}), json!({}));
    let (reason, shown) = shown_rate(&old);
    assert!(reason.contains("other units"), "{reason}");
    let automatic = to_json(&GainsConfig::default());
    assert_eq!(shown["constraints"][0]["gains"], automatic);
    // This is a mistake in the current one, about which serde says what is missing.
    assert_eq!(explain_rate(&tagged), None);
}

#[test]
fn what_an_old_test_did_by_default_is_written_out() {
    let (stored, start) = written_by_0_1_36();
    let shown = |old: &Value| -> Value {
        let explanation = explain_test(old).unwrap();
        let (_, shown) = explanation.split_once("current format: ").unwrap();
        serde_json::from_str(shown).unwrap()
    };
    for name in ["udp", "dns", "http"] {
        let mut old = stored[name]["spec"].clone();
        old.as_object_mut().unwrap().remove("timeout");
        assert_eq!(shown(&old)["timeout"], "30s", "{name}");
    }
    // Somebody has chosen the default of today.
    let mut chosen = written_by_8caa32d()["udp"].clone();
    chosen["timeout"] = Value::Null;
    assert_eq!(shown(&chosen)["timeout"], Value::Null);

    let missing = |given: Option<&str>| {
        let mut metric = json!({"name": "load"});
        if let Some(given) = given {
            metric["on_missing"] = given.into();
        }
        for (test, form) in [(&stored["http"]["spec"], 0), (&start["http"], 1)] {
            let old = with_gains(json!({}), json!({"metric": metric}))[form].clone();
            let mut test = test.clone();
            test["rate"] = old.clone();
            let expected = given.unwrap_or("Ignore");
            let metric = &shown(&test)["rate"]["constraints"][0]["metric"];
            assert_eq!(metric["on_missing"], expected);
            if form == 1 {
                let (_, rate) = shown_rate(&old);
                assert_eq!(rate["constraints"][0]["metric"], *metric);
            }
        }
    };
    missing(None);
    missing(Some("Hold"));
}

/// serde says that something is there twice, or that it must not be `null`. Neither
/// makes it an old test, and which of two values counts is not for us to say.
#[test]
fn a_mistake_in_the_current_format_does_not_make_it_old() {
    let test = r#"{"targets": ["http://a/"], "duration": "5s", "duration": "6s",
        "rate": {"type": "Static", "rps": 1}}"#;
    let error = serde_json::from_str::<TestConfig>(test).unwrap_err();
    assert!(error.to_string().contains("duplicate field"), "{error}");
    assert_eq!(explain_test(&serde_json::from_str(test).unwrap()), None);

    let mut with_null = to_json(&TestConfig::default());
    for (option, null) in [
        ("cores", Value::Null),
        ("protocol", json!({"type": "Http", "connect_timeout": null})),
    ] {
        with_null[option] = null;
        assert!(serde_json::from_value::<TestConfig>(with_null.clone()).is_err());
        assert_eq!(explain_test(&with_null), None, "{option}");
    }
    let minimal = json!({"targets": ["http://a/"], "duration": "5s", "cores": null,
        "rate": {"type": "Static", "rps": 1}});
    assert_eq!(explain_test(&minimal), None);

    // Older releases wrote these, and `null` for HTTP.
    for old in [
        json!({"connection_policy": null}),
        json!({"protocol": null}),
        json!({"connections": {"request_timeout": null}}),
    ] {
        let mut test = minimal.clone();
        test.as_object_mut().unwrap().remove("cores");
        let name = old.as_object().unwrap().keys().next().unwrap().clone();
        test[&name] = old[&name].clone();
        assert!(explain_test(&test).is_some(), "{old}");
    }

    let rate = r#"{"type": "Static", "rps": 1, "rps": 2}"#;
    assert!(serde_json::from_str::<RateConfig>(rate).is_err());
    assert_eq!(explain_rate(&serde_json::from_str(rate).unwrap()), None);
}

#[test]
fn every_duration_of_a_rate_is_translated() {
    let old = json!({"Adaptive": {"bounds": {"min_rps": 1.0, "max_rps": 9.0}, "constraints": [],
        "warmup": {"rps": 2.0, "duration": {"secs": 1, "nanos": 0}},
        "cooldown": {"feedback_delay": {"secs": 2, "nanos": 500_000_000}},
        "floor": {"window": {"secs": 3, "nanos": 0}}}});
    let rate = to_json(&read_rate(&old).unwrap());
    assert_eq!(rate["warmup"]["duration"], "1s");
    assert_eq!(rate["cooldown"]["feedback_delay"], "2.5s");
    assert_eq!(rate["floor"]["window"], "3s");
}

/// Somebody may send back what was shown without looking at it.
#[test]
fn a_test_with_a_placeholder_is_refused() {
    let test = |option: &str, value: &Value| {
        let mut test = to_json(&TestConfig::default());
        test["targets"] = json!([match value.get("type").and_then(Value::as_str) {
            Some("Redis") => "redis://a:1",
            _ => "https://a/",
        }]);
        test[option] = value.clone();
        serde_json::from_value::<TestConfig>(test).unwrap()
    };
    let http = |name: &str, value: Value| {
        let mut http = json!({"type": "Http"});
        http[name] = value;
        ("protocol", name.to_owned(), http)
    };
    for mark in ["[fill in]", "[hidden]"] {
        let redis = |name: &str, value: Value| {
            let mut redis = json!({"type": "Redis"});
            redis[name] = value;
            ("protocol", name.to_owned(), redis)
        };
        let targets = |value| ("targets", String::new(), value);
        for (option, name, value) in [
            targets(json!(["http://b/", format!("http://a/{mark}")])),
            targets(json!([format!("http://a/b?{mark}")])),
            http("headers", json!([["X-A", mark]])),
            http("body", json!(mark)),
            (
                "external_metrics",
                String::new(),
                json!({"url": format!("http://a/{mark}"), "field": "x"}),
            ),
            redis("password", json!(mark)),
            redis("command", json!(mark)),
            redis("args", json!(["a", mark])),
            http("tls_client", json!({"client_cert": mark})),
            http("tls_client", json!({"client_key": mark})),
            http("tls_client", json!({"ca_cert": mark})),
        ] {
            let error = test(option, &value).validate().unwrap_err().to_string();
            assert!(error.contains(option), "{option}: {error}");
            assert!(error.contains(&name), "{name}: {error}");
            assert!(error.contains("original"), "{option}: {error}");
        }
    }
    for (option, _, value) in [
        http("headers", json!([["X-A", "is [hidden] here"]])),
        http("body", json!({"base64": "/w=="})),
        (
            "targets",
            String::new(),
            json!(["http://a/b?c=[hidden]&d=1"]),
        ),
    ] {
        test(option, &value).validate().unwrap();
    }
}

/// They were only ever written by code between two releases.
#[test]
fn limits_of_plugins_in_milliseconds_can_be_read() {
    let mut old = written_by_8caa32d()["udp"].clone();
    let limits = json!({"load_timeout_ms": 1500, "call_timeout_ms": 20, "memory_mb": 64});
    old["plugin"] = json!({"plugin_type": "Lua", "source": "", "limits": limits});
    let limits = read("limits", &old).plugin.unwrap().limits;
    assert_eq!(limits.load_timeout, Duration::from_millis(1500));
    assert_eq!(limits.call_timeout, Duration::from_millis(20));
    assert_eq!(limits.memory_mb, 64);
}

#[test]
fn not_waiting_for_requests_is_a_drain_timeout_of_zero() {
    let mut old = written_by_8caa32d()["udp"].clone();
    for (graceful, drain) in [
        (json!(true), "1.5s"),
        (json!(null), "1.5s"),
        (json!(false), "0s"),
    ] {
        old["graceful_shutdown"] = graceful.clone();
        let new = to_json(&read("drain", &old));
        assert_eq!(new["drain_timeout"], drain, "{graceful}");
    }
    old["graceful_shutdown"] = 1.into();
    assert!(read_test(&old).is_err());
}

#[test]
fn only_a_limit_that_was_chosen_is_kept() {
    let (stored, start) = written_by_0_1_36();
    for (old, name, value, expected) in [
        (
            &start["udp"],
            "connections",
            json!({"max_connections_per_core": 100}),
            None,
        ),
        (
            &start["tcp"],
            "connections",
            json!({"max_connections_per_core": 99}),
            Some(99),
        ),
        (
            &stored["tcp"]["spec"],
            "max_connections",
            json!(100),
            Some(100),
        ),
    ] {
        let mut old = old.clone();
        old[name] = value;
        let protocol = read(name, &old).protocol;
        let limit = protocol.connections().and_then(|c| c.max_connections);
        assert_eq!(limit, expected);
    }
}

#[test]
fn what_fits_in_no_format_is_not_called_old() {
    let (stored, start) = written_by_0_1_36();
    let (stored, start) = (&stored["http"]["spec"], &start["http"]);
    for old in [stored, start] {
        assert!(explain_test(old).is_some());
        for (path, value) in [
            ("max_request", json!(1)),
            ("targets", Value::Null),
            ("duration", Value::Null),
            ("rate", json!({"type": "Static"})),
            ("rate", json!({"Static": {"rps": 1.0, "rsp": 1.0}})),
            (
                "rate",
                json!({"Static": {"rps": 1.0}, "Step": {"steps": []}}),
            ),
            ("rate", json!(5)),
            ("duration", json!("5 parsecs")),
            ("duration", json!(true)),
            ("num_cores", json!("three")),
            ("protocol", json!({"type": "Tcp", "mod": "rr"})),
            ("connections", json!({"max_connection": 1})),
            ("connections", json!(5)),
        ] {
            let mut wrong = old.clone();
            wrong[path] = value.clone();
            assert_eq!(explain_test(&wrong), None, "{path}: {value}");
        }
    }
    let mut both = start.clone();
    both["timeout"] = "5s".into();
    assert_eq!(explain_test(&both), None);
    for other in [json!([]), json!(null), json!("text"), json!({})] {
        assert_eq!(explain_test(&other), None);
        assert_eq!(explain_rate(&other), None);
    }
}

/// Also if they are encoded in another way.
fn assert_not_in(explanation: &str) {
    let hex: String = MARKER.bytes().map(|b| format!("{b:02x}")).collect();
    let numbers: Vec<_> = MARKER.bytes().map(|b| b.to_string()).collect();
    // The base64 of the marker, without the part that depends on its neighbours.
    for encoded in [MARKER, &hex, &numbers.join(","), "YzJWamNtV"] {
        assert!(!explanation.contains(encoded), "{encoded}: {explanation}");
    }
}

#[test]
fn an_explanation_never_repeats_what_may_be_secret() {
    let bytes = || json!(MARKER.as_bytes());
    let hex: String = MARKER.bytes().map(|b| format!("{b:02x}")).collect();
    let url = |scheme: &str| format!("{scheme}://me:{MARKER}@a.example/");
    let secrets = [
        (
            "headers",
            json!([["X-A", "public"], ["Authorization", MARKER]]),
        ),
        ("body", json!(MARKER)),
        ("body", json!({"base64": "YzJWamNtVjA="})),
        ("plugin", json!({"plugin_type": "Lua", "source": bytes()})),
        (
            "plugin",
            json!({"plugin_type": "Wasm", "source": "YzJWamNtVjA="}),
        ),
        (
            "protocol",
            json!({"type": "Redis", "password": MARKER, "command": "PING", "args": []}),
        ),
        (
            "protocol",
            json!({"type": "Redis", "command": "AUTH", "args": ["me", MARKER]}),
        ),
        (
            "protocol",
            json!({"type": "Udp", "payload_hex": hex, "expect_response": true}),
        ),
        (
            "protocol",
            json!({"type": "Tcp", "mode": "echo", "payload_hex": hex, "framing": "raw",
            "request_size": {"type": "Fixed", "params": 0},
            "response_size": {"type": "Fixed", "params": 0}}),
        ),
        ("tls_client", json!({"client_key": MARKER})),
        ("tls_client", json!({"client_cert": MARKER})),
        ("tls_client", json!({"ca_cert": MARKER})),
        ("targets", json!(["http://b.example/", url("http")])),
        (
            "targets",
            json!([format!("http://a.example/?key={MARKER}")]),
        ),
        ("external_metrics_url", json!(url("http"))),
        (
            "external_metrics_url",
            json!(format!("http://a.example/?key={MARKER}")),
        ),
    ];
    let headers = [
        json!(["Authorization: Bearer c2VjcmV0", ""]),
        json!([format!("X-{MARKER}:"), "1"]),
    ];
    let headers = headers.map(|header| ("headers", json!([header])));
    let urls = [
        format!("http://me:x/{MARKER}@a/"),
        format!("redis://:x/{MARKER}@a:6379"),
        format!("http:/me:{MARKER}@a/"),
        format!("http:me:{MARKER}@a/"),
        format!("//me:{MARKER}@a/"),
        format!("http://a.example/hooks/{MARKER}"),
        format!("http://a.example#{MARKER}"),
        format!("http:/{MARKER}/"),
        format!("http:\\\\a\\{MARKER}"),
        format!("http://a:{MARKER}/"),
        format!("me:{MARKER}"),
        format!("{MARKER}://a/"),
        format!("http://a b {MARKER}/"),
    ];
    let urls = urls.iter().flat_map(|url| {
        let targets = ("targets", json!(["http://b.example/", url]));
        [targets, ("external_metrics_url", json!(url))]
    });
    let signal = |name| json!([{"header": name, "signal_name": "load"}]);
    let more = [
        ("tracked_response_headers", json!([format!("X: {MARKER}")])),
        ("response_signal_headers", signal(format!("X: {MARKER}"))),
        (
            "protocol",
            json!({"type": "Redis", "command": format!("AUTH {MARKER}"), "args": []}),
        ),
    ];
    let secrets: Vec<_> = secrets
        .into_iter()
        .chain(headers)
        .chain(urls)
        .chain(more)
        .collect();

    let (stored, start) = written_by_0_1_36();
    for old in [&stored["http"]["spec"], &start["http"]] {
        let mut all = old.clone();
        for (field, value) in &secrets {
            // The URL of a test in 0.1.36 has a query, which is withheld as well.
            let mut test = old.clone();
            test["targets"] = json!(["http://a.example/"]);
            test["external_metrics_url"] = "http://m.example".into();
            test[*field] = value.clone();
            all[*field] = value.clone();
            let explanation = explain_test(&test).unwrap_or_else(|| panic!("{field}: {value}"));
            assert_not_in(&explanation);
            let (advice, _) = explanation.split_once("current format:").unwrap();
            let name = field.trim_end_matches("_url");
            assert!(advice.contains(name), "{field}: {explanation}");
            let is_named = |name: &str| advice.contains(name);
            let named = ["targets", "external_metrics"].map(is_named);
            assert_eq!(named, ["targets", "external_metrics"].map(|n| n == name));
        }
        assert_not_in(&explain_test(&all).unwrap());
    }

    // The host helps to recognize a URL.
    let mut hook = stored["http"]["spec"].clone();
    hook["targets"] = json!([
        format!("https://a.example:1/{MARKER}"),
        "http://[::1]:80/",
        "http://me:80/x@a/"
    ]);
    let explanation = explain_test(&hook).unwrap();
    let expected = r#""targets":["https://a.example:1/[fill in]","http://[::1]:80/","[fill in]"]"#;
    assert!(explanation.contains(expected), "{explanation}");

    // Nothing is said about JSON that does not fit, where the value may be the
    // reason.
    let mut wrong = stored["http"]["spec"].clone();
    wrong[MARKER] = 1.into();
    assert_eq!(explain_test(&wrong), None);
}

/// Put the original values back in the place of placeholders.
fn fill_in(shown: &mut Value, original: &Value) {
    match shown {
        Value::String(text) if text.ends_with("[fill in]") => *shown = original.clone(),
        Value::Array(items) if *items == ["[fill in]"] => *shown = original.clone(),
        Value::Array(items) => {
            let pairs = items.iter_mut().zip(original.as_array().unwrap());
            pairs.for_each(|(shown, original)| fill_in(shown, original));
        }
        Value::Object(fields) => {
            let pairs = fields.iter_mut().map(|(name, v)| (v, &original[name]));
            pairs.for_each(|(shown, original)| fill_in(shown, original));
        }
        _ => {}
    }
}

/// Manual gains with their old names cannot be taken over from a request.
fn automatic_gains(rate: &mut Value, old: &Value) {
    if old.to_string().contains("ki_per_s") {
        return;
    }
    if let Some(constraints) = rate.get_mut("constraints").and_then(Value::as_array_mut) {
        for constraint in constraints {
            if constraint["gains"].get("kp").is_some() {
                constraint["gains"] = to_json(&GainsConfig::default());
            }
        }
    }
}

#[test]
fn an_explanation_shows_the_same_test() {
    for (name, old) in all() {
        let explanation = explain_test(&old).unwrap_or_else(|| panic!("{name}"));
        let (_, shown) = explanation.split_once("current format: ").unwrap();
        let mut shown: Value = serde_json::from_str(shown).unwrap();
        let mut original = to_json(&read(&name, &old));
        automatic_gains(&mut original["rate"], &old["rate"]);
        fill_in(&mut shown, &original);
        let shown: TestConfig = serde_json::from_value(shown).unwrap();
        assert_eq!(to_json(&shown), original, "{name}");
    }
    for (name, old) in all() {
        let old = &old["rate"];
        if serde_json::from_value::<RateConfig>(old.clone()).is_ok() {
            assert_eq!(explain_rate(old), None, "{name}");
            continue;
        }
        let explanation = explain_rate(old).unwrap_or_else(|| panic!("{name}"));
        let (_, shown) = explanation.split_once("current format: ").unwrap();
        let shown: RateConfig = serde_json::from_str(shown).unwrap();
        let mut original = to_json(&read_rate(old).unwrap());
        automatic_gains(&mut original, old);
        assert_eq!(to_json(&shown), original, "{name}");
    }
}

/// An error has a limit, and is cut there.
#[test]
fn an_explanation_is_never_cut_in_the_middle() {
    let texts = |count: usize, length: usize| vec!["\\".repeat(length); count];
    let signal = json!({"name": "a".repeat(2000)});
    let [mut rate, _] = with_gains(json!({}), json!({"metric": signal}));
    let constraint = rate["constraints"][0].clone();
    rate["constraints"] = vec![constraint; 100].into();
    for (field, value) in [
        ("tracked_response_headers", json!(texts(100, 2000))),
        (
            "targets",
            json!(vec![format!("http://{}/", "a".repeat(2000)); 100]),
        ),
        ("rate", rate),
    ] {
        let mut old = json!({
            "targets": ["http://a"],
            "duration": "10s",
            "num_cores": 1,
            "rate": {"type": "Static", "rps": 1.0},
        });
        old[field] = value;
        let Some(explanation) = explain_test(&old) else {
            panic!("{field}: {:?}", netanvil_types::old_format::read_test(&old));
        };
        assert!(
            explanation.len() < 48 * 1024,
            "{field}: {}",
            explanation.len()
        );
        let (_, new) = explanation.split_once("current format: ").unwrap();
        let new: Value = serde_json::from_str(new).unwrap();
        // What comes after it is still there.
        assert_eq!(new["duration"], "10s", "{field}");
        assert_eq!(new["warmup"], Value::Null, "{field}");
    }
}

/// The answer to a client has it, who may never read that.
#[test]
fn an_explanation_does_not_repeat_what_is_long() {
    let of = |targets: usize, header: usize, steps: usize| {
        let old = json!({
            "targets": vec!["http://a"; targets],
            "duration": "10s",
            "num_cores": 1,
            "tracked_response_headers": ["x".repeat(header)],
            "rate": {"type": "Step", "steps": vec![json!(["1s", 1.0]); steps]},
        });
        let explanation = explain_test(&old).unwrap();
        let (reason, new) = explanation.split_once(": {").unwrap();
        let new: Value = serde_json::from_str(&format!("{{{new}")).unwrap();
        (reason.to_string(), new)
    };
    let (reason, new) = of(100, 2048, 100);
    assert!(!reason.contains("Replace"), "{reason}");
    assert!(serde_json::from_value::<TestConfig>(new).is_ok());
    let (reason, new) = of(100_000, 100_000, 100_000);
    let names = "in protocol.tracked_response_headers, rate.steps, targets by the original values";
    assert!(reason.contains(names), "{reason}");
    let targets = new["targets"].as_array().unwrap();
    assert_eq!((targets.len(), &targets[99]), (101, &json!("http://a")));
    assert_eq!(targets[100], json!("[fill in]"));
    assert!(new.to_string().len() < 10_000);
    // It cannot be submitted like this by mistake.
    assert!(serde_json::from_value::<TestConfig>(new).is_err());
}
