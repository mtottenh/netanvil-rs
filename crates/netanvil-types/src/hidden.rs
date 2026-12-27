//! A test for those who may know of it, but not what it sends.

use std::collections::BTreeMap;

use serde::ser::Error;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::{to_raw_value, RawValue};
use serde_json::Value;

use crate::config::TestConfig;

/// Stands for what only those may see who control a test.
pub const HIDDEN: &str = "[hidden]";

/// What others may see of an option, or of a part of one.
#[derive(Debug, Clone, Copy)]
enum Rule {
    /// It says nothing about the content of the requests. If it ever gets parts, they
    /// are hidden until there is a rule for them.
    Open,
    Hidden,
    /// Of URLs, all but what they ask for after a `?`.
    UntilQuery,
    /// Of pairs of a name and a value, the name.
    OnlyNames,
    /// What each part says. This is the same for each item of a list, and a value
    /// that has no parts, such as the name of a mode, is open.
    Parts(Parts),
}

type Parts = &'static [(&'static str, Rule)];

/// For all options of a [`TestConfig`] and all of their parts. What is not here is
/// hidden, so something new stays so until somebody has thought about it.
const TEST: Rule = Rule::Parts({
    use Rule::*;
    const DISTRIBUTION: Rule = Parts(&[
        ("type", Open),
        (
            "params",
            Parts(&[
                ("min", Open),
                ("max", Open),
                ("mean", Open),
                ("stddev", Open),
                ("mu", Open),
                ("sigma", Open),
                ("scale", Open),
                ("shape", Open),
                ("n", Open),
                ("exponent", Open),
                ("value", Open),
                ("weight", Open),
            ]),
        ),
    ]);
    &[
        ("targets", UntilQuery),
        ("duration", Open),
        ("rate", RATE),
        ("scheduler", Parts(&[("Poisson", Parts(&[("seed", Open)]))])),
        ("cores", Open),
        ("timeout", Open),
        ("max_in_flight", Open),
        ("control_interval", Open),
        (
            "external_metrics",
            Parts(&[("url", UntilQuery), ("field", Open)]),
        ),
        ("warmup", Open),
        ("max_requests", Open),
        ("max_errors", Open),
        ("max_refused", Open),
        ("drain_timeout", Open),
        ("spin", Open),
        (
            "plugin",
            Parts(&[
                ("plugin_type", Open),
                ("source", Hidden),
                (
                    "limits",
                    Parts(&[
                        ("load_timeout", Open),
                        ("call_timeout", Open),
                        ("memory_mb", Open),
                    ]),
                ),
            ]),
        ),
        (
            "protocol",
            Parts(&[
                ("type", Open),
                // HTTP, TCP and Redis
                (
                    "connections",
                    Parts(&[
                        ("max_connections", Open),
                        (
                            "connection_policy",
                            Parts(&[(
                                "Mixed",
                                Parts(&[
                                    ("persistent_ratio", Open),
                                    ("connection_lifetime", DISTRIBUTION),
                                ]),
                            )]),
                        ),
                        ("tcp_fast_open", Open),
                    ]),
                ),
                // HTTP
                ("method", Open),
                ("headers", OnlyNames),
                ("body", Hidden),
                ("error_threshold", Open),
                ("connect_timeout", Open),
                ("dns_mode", Open),
                ("bandwidth", Open),
                ("health_sample_rate", Open),
                ("http_version", Open),
                (
                    "tls_client",
                    Parts(&[
                        ("client_cert", Hidden),
                        ("client_key", Hidden),
                        ("ca_cert", Open),
                        ("verify_server", Open),
                        ("sni_override", Open),
                        ("cipher_list", Open),
                        ("disable_session_resumption", Open),
                    ]),
                ),
                ("tracked_response_headers", Open),
                ("check_md5", Open),
                (
                    "response_signal_headers",
                    Parts(&[
                        ("header", Open),
                        ("signal_name", Open),
                        ("aggregation", Open),
                    ]),
                ),
                // TCP and UDP
                ("payload_hex", Hidden),
                ("max_response_bytes", Open),
                // TCP
                ("mode", Open),
                ("framing", Open),
                ("request_size", DISTRIBUTION),
                ("response_size", DISTRIBUTION),
                ("expect_response", Open),
                ("latency_us", Open),
                ("error_rate", Open),
                // UDP
                ("matching", Open),
                ("max_sockets", Open),
                ("loss_timeout", Open),
                // DNS
                ("domains", Open),
                ("query_type", Open),
                ("recursion", Open),
                // Redis
                ("password", Hidden),
                ("db", Open),
                ("command", Open),
                ("args", Hidden),
            ]),
        ),
        ("max_bytes", Open),
        (
            "event_log",
            Parts(&[("output_dir", Open), ("sample_rate", Open)]),
        ),
        ("control_trace", Open),
        ("criteria", Open),
    ]
});

const RATE: Rule = Rule::Parts({
    use Rule::*;
    &[
        ("type", Open),
        ("rps", Open),
        ("steps", Open),
        ("bounds", Parts(&[("min_rps", Open), ("max_rps", Open)])),
        ("warmup", Parts(&[("rps", Open), ("duration", Open)])),
        ("initial_rps", Open),
        (
            "constraints",
            Parts(&[
                ("type", Open),
                ("id", Open),
                (
                    "metric",
                    Parts(&[
                        ("name", Open),
                        ("direction", Open),
                        ("stale_after_ticks", Open),
                        ("on_missing", Open),
                    ]),
                ),
                (
                    "smoother",
                    Parts(&[("type", Open), ("alpha", Open), ("size", Open)]),
                ),
                ("class_override", Open),
                ("threshold", Open),
                (
                    "threshold_from_baseline",
                    Parts(&[("multiplier", Open), ("baseline_floor_ms", Open)]),
                ),
                ("persistence", Open),
                ("self_caused_cap", Open),
                (
                    "backoff",
                    Parts(&[("gentle", Open), ("moderate", Open), ("hard", Open)]),
                ),
                ("target", Open),
                (
                    "gains",
                    Parts(&[
                        ("autotune_duration", Open),
                        ("smoothing", Open),
                        ("kp", Open),
                        ("ki_per_s", Open),
                        ("kd_s", Open),
                    ]),
                ),
            ]),
        ),
        (
            "increase",
            Parts(&[
                ("type", Open),
                ("factor", Open),
                (
                    "congestion_avoidance",
                    Parts(&[
                        ("trigger_threshold", Open),
                        ("additive_fraction", Open),
                        ("failure_rate_alpha", Open),
                    ]),
                ),
                ("increment", Open),
            ]),
        ),
        (
            "cooldown",
            Parts(&[
                ("min_ticks", Open),
                ("recovery_multiplier", Open),
                ("feedback_delay", Open),
            ]),
        ),
        ("floor", Parts(&[("fraction", Open), ("window", Open)])),
        (
            "rate_change_limits",
            Parts(&[("max_increase_pct", Open), ("max_decrease_pct", Open)]),
        ),
    ]
});

/// A test as JSON for those who may know of it, but not what it sends. Values of
/// headers, bodies, payloads, arguments, keys and the code of a plugin are [`HIDDEN`],
/// and so is what URLs ask for after a `?`.
pub struct WithoutContent(pub TestConfig);

impl Serialize for WithoutContent {
    /// This works on the text of the JSON. As a [`serde_json::Value`], a test with many
    /// small parts would take a hundred times as much memory.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let all = to_raw_value(&self.0).map_err(S::Error::custom)?;
        let mut shown = String::with_capacity(all.get().len());
        TEST.write(&all, &mut shown);
        drop(all);
        let shown = RawValue::from_string(shown).map_err(S::Error::custom)?;
        shown.serialize(serializer)
    }
}

impl Rule {
    /// Append the part of this JSON that can be seen.
    fn write(self, json: &RawValue, out: &mut String) {
        let text = json.get();
        match (self, text.as_bytes().first()) {
            (Self::Parts(rules), Some(b'{')) => {
                let parts: BTreeMap<String, &RawValue> = read(text);
                let write = |(name, value): (String, _), out: &mut String| {
                    let rule = rules.iter().find(|(known, _)| *known == name);
                    out.push_str(&Value::from(name).to_string());
                    out.push(':');
                    rule.map_or(Self::Hidden, |(_, rule)| *rule)
                        .write(value, out);
                };
                write_all(parts, ['{', '}'], write, out);
            }
            (Self::Open | Self::Parts(_) | Self::UntilQuery, Some(b'[')) => {
                write_all(
                    items(text),
                    ['[', ']'],
                    |item, out| self.write(item, out),
                    out,
                );
            }
            (Self::OnlyNames, Some(b'[')) => {
                let write = |pair: &RawValue, out: &mut String| {
                    let parts = match pair.get().starts_with('[') {
                        true => items(pair.get()),
                        false => Vec::new(),
                    };
                    let [name, value] = parts[..] else {
                        return hide(pair, out);
                    };
                    out.push('[');
                    out.push_str(name.get());
                    out.push(',');
                    hide(value, out);
                    out.push(']');
                };
                write_all(items(text), ['[', ']'], write, out);
            }
            (Self::UntilQuery, Some(b'"')) => {
                let url: String = read(text);
                match url.split_once('?') {
                    Some((open, _)) => {
                        let shown = format!("{open}?{HIDDEN}");
                        out.push_str(&Value::from(shown).to_string());
                    }
                    None => out.push_str(text),
                }
            }
            (Self::Open, Some(b'{')) => hide(json, out),
            (Self::Open | Self::Parts(_), _) => out.push_str(text),
            (Self::Hidden | Self::OnlyNames | Self::UntilQuery, _) => hide(json, out),
        }
    }
}

/// A part of JSON that was written just before.
fn read<'a, T: Deserialize<'a>>(json: &'a str) -> T {
    serde_json::from_str(json).expect("it is what its first byte says")
}

fn items(json: &str) -> Vec<&RawValue> {
    read(json)
}

fn write_all<T>(
    items: impl IntoIterator<Item = T>,
    [open, close]: [char; 2],
    write: impl Fn(T, &mut String),
    out: &mut String,
) {
    out.push(open);
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write(item, out);
    }
    out.push(close);
}

/// That there is nothing can be seen.
fn hide(json: &RawValue, out: &mut String) {
    match json.get() {
        "null" => out.push_str("null"),
        _ => {
            out.push('"');
            out.push_str(HIDDEN);
            out.push('"');
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::*;
    use crate::{
        ConnectionPolicy, ConstraintConfig, IncreasePolicyConfig, ProtocolConfig, RateConfig,
        SchedulerConfig, SmootherConfig, ValueDistribution,
    };

    #[test]
    fn what_a_test_sends_can_be_hidden() {
        const SECRET: &str = "secret";
        let base64 = |text: &str| {
            use base64::prelude::{Engine, BASE64_STANDARD};
            BASE64_STANDARD.encode(text)
        };
        let hex: String = SECRET.bytes().map(|b| format!("{b:02x}")).collect();
        let zero = json!({"type": "Fixed", "params": 0});
        let connections = json!({"max_connections": null, "connection_policy": "KeepAlive",
            "tcp_fast_open": false});
        for (option, value, shown) in [
            (
                "targets",
                json!(["http://a/b?key=secret", "http://b/", "a:1"]),
                json!(["http://a/b?[hidden]", "http://b/", "a:1"]),
            ),
            (
                "external_metrics",
                json!({"url": "http://a/b?key=secret", "field": "load"}),
                json!({"url": "http://a/b?[hidden]", "field": "load"}),
            ),
            (
                "protocol/headers",
                json!([["Authorization", "secret"], ["X", "secret"]]),
                json!([["Authorization", HIDDEN], ["X", HIDDEN]]),
            ),
            ("protocol/body", SECRET.into(), HIDDEN.into()),
            (
                "protocol/body",
                json!({"base64": base64(SECRET)}),
                HIDDEN.into(),
            ),
            (
                "plugin",
                json!({"plugin_type": "Lua", "source": base64(SECRET)}),
                json!({
                    "plugin_type": "Lua",
                    "source": HIDDEN,
                    "limits": serde_json::to_value(crate::PluginLimits::default()).unwrap(),
                }),
            ),
            (
                "protocol",
                json!({"type": "Tcp", "mode": "echo", "payload_hex": hex,
                                   "framing": "raw", "request_size": zero,
                                   "response_size": zero}),
                json!({"type": "Tcp", "mode": "echo", "payload_hex": HIDDEN,
                                   "framing": "raw", "request_size": zero,
                                   "response_size": zero, "expect_response": true,
                                   "connections": connections}),
            ),
            (
                "protocol",
                json!({"type": "Redis", "password": SECRET, "db": 1,
                                   "command": "SET", "args": ["key", SECRET]}),
                json!({"type": "Redis", "password": HIDDEN, "db": 1,
                                   "command": "SET", "args": HIDDEN,
                                   "connections": connections}),
            ),
            (
                "protocol/tls_client",
                json!({"client_cert": "mine", "client_key": SECRET, "ca_cert": "ca"}),
                json!({"client_cert": HIDDEN, "client_key": HIDDEN, "ca_cert": "ca",
                                   "verify_server": true, "sni_override": null,
                                   "cipher_list": null, "disable_session_resumption": false}),
            ),
        ] {
            let mut test = serde_json::to_value(TestConfig::default()).unwrap();
            let mut expected = test.clone();
            let at = format!("/{option}");
            *test.pointer_mut(&at).unwrap() = value;
            *expected.pointer_mut(&at).unwrap() = shown;
            let test: TestConfig = serde_json::from_value(test).unwrap();
            let hidden = serde_json::to_value(WithoutContent(test)).unwrap();
            assert_eq!(hidden, expected, "{option}");
        }
    }

    /// Together, they have every part that there can be.
    fn samples() -> Vec<Value> {
        let sizes = [
            json!({"type": "Fixed", "params": 1}),
            json!({"type": "Uniform", "params": {"min": 1, "max": 2}}),
            json!({"type": "Normal", "params": {"mean": 1.0, "stddev": 1.0}}),
            json!({"type": "Exponential", "params": {"mean": 1.0}}),
            json!({"type": "LogNormal", "params": {"mu": 1.0, "sigma": 1.0}}),
            json!({"type": "Pareto", "params": {"scale": 1.0, "shape": 1.0}}),
            json!({"type": "Zipf", "params": {"n": 1, "exponent": 1.0}}),
            json!({"type": "Weighted", "params": [{"value": 1, "weight": 1.0}]}),
        ];
        let mixed = |size| json!({"persistent_ratio": 0.5, "connection_lifetime": size});
        let tcp = sizes
            .clone()
            .map(|size| json!({"type": "Tcp", "request_size": size, "response_size": size}));
        let mixed = sizes.map(|size| json!({"connection_policy": {"Mixed": mixed(size)}}));
        let policies = ["KeepAlive", "AlwaysNew", "NoReuse"];
        let policies = policies.map(|policy| json!({"connection_policy": policy}));
        let http = mixed
            .into_iter()
            .chain(policies)
            .map(|connections| json!({"type": "Http", "connections": connections}));
        let protocols = [
            json!({"type": "Http", "tls_client": {},
                "response_signal_headers": [{"header": "a"}]}),
            json!({"type": "Udp"}),
            json!({"type": "Dns"}),
            json!({"type": "Redis"}),
        ];
        let threshold = json!({"type": "Threshold", "id": "a", "persistence": 1,
            "metric": {"name": "load"}, "smoother": {"type": "Ema", "alpha": 0.5},
            "threshold_from_baseline": {"multiplier": 2.0}, "backoff": {}});
        let setpoint = json!({"type": "Setpoint", "id": "b", "metric": "LatencyP99",
            "smoother": {"type": "Median", "size": 3}, "target": 1.0,
            "gains": {"kp": 0.1, "ki_per_s": 0.1}});
        let bounds = json!({"min_rps": 1.0, "max_rps": 2.0});
        let unsmoothed = json!({"type": "Threshold", "id": "c", "metric": "LatencyP50",
            "threshold": 1.0, "smoother": {"type": "None"}});
        let multiplicative = json!({"type": "Multiplicative", "congestion_avoidance": {}});
        let rates = [
            json!({"type": "Static", "rps": 1.0}),
            json!({"type": "Step", "steps": [["0s", 1.0]]}),
            json!({"type": "Adaptive", "bounds": bounds, "constraints": [threshold, setpoint, unsmoothed],
                "warmup": {"rps": 1.0, "duration": "1s"}, "increase": multiplicative,
                "cooldown": {}, "floor": {}, "rate_change_limits": {}}),
            json!({"type": "Adaptive", "bounds": bounds, "constraints": [],
                "increase": {"type": "Additive", "increment": 1.0}}),
        ];
        let others = [
            ("scheduler", json!({"Poisson": {"seed": 1}})),
            ("scheduler", json!("ConstantRate")),
            (
                "external_metrics",
                json!({"url": "http://a/", "field": "b"}),
            ),
            (
                "plugin",
                json!({"plugin_type": "Lua", "source": "", "limits": {}}),
            ),
            ("event_log", json!({"output_dir": "a"})),
        ];
        let named = |name: &'static str| move |value: Value| (name, value);
        let samples = http.chain(tcp).chain(protocols).map(named("protocol"));
        let samples = samples.chain(rates.map(named("rate"))).chain(others);
        let samples = samples.map(|(option, value)| {
            let mut test = serde_json::to_value(TestConfig::default()).unwrap();
            test[option] = value;
            serde_json::from_value::<TestConfig>(test.clone())
                .unwrap_or_else(|e| panic!("{option}: {e}"));
            test
        });
        samples.collect()
    }

    /// The names of all variants. A new one does not compile until it is here, and then
    /// it has to be in the samples.
    macro_rules! variants {
        ($enum:ty: $($variant:ident)*) => {{
            type Enum = $enum;
            let _ = |value: &Enum| match value { $(Enum::$variant { .. } => {})* };
            [$(stringify!($variant)),*].as_slice()
        }};
    }

    #[test]
    fn every_variant_is_in_the_samples() {
        fn names(value: &Value, at: &str, found: &mut BTreeSet<String>) {
            match value {
                Value::Object(parts) => {
                    for (name, value) in parts {
                        let path = format!("{at}/{name}");
                        names(value, &path, found);
                        found.insert(path);
                    }
                }
                Value::Array(items) => items.iter().for_each(|item| names(item, at, found)),
                Value::String(name) => {
                    found.insert(format!("{at}/{name}"));
                }
                _ => {}
            }
        }
        let mut found = BTreeSet::new();
        for sample in samples() {
            names(&sample, "", &mut found);
        }
        let distributions = variants!(ValueDistribution<u32>: Fixed Uniform Normal Weighted
            Exponential LogNormal Pareto Zipf);
        for (path, variants) in [
            (
                "/scheduler",
                variants!(SchedulerConfig: ConstantRate Poisson),
            ),
            (
                "/protocol/connections/connection_policy",
                variants!(ConnectionPolicy: KeepAlive AlwaysNew NoReuse Mixed),
            ),
            (
                "/protocol/connections/connection_policy/Mixed/connection_lifetime/type",
                distributions,
            ),
            (
                "/protocol/type",
                variants!(ProtocolConfig: Http Tcp Udp Dns Redis),
            ),
            ("/protocol/request_size/type", distributions),
            ("/protocol/response_size/type", distributions),
            ("/rate/type", variants!(RateConfig: Static Step Adaptive)),
            (
                "/rate/constraints/type",
                variants!(ConstraintConfig: Threshold Setpoint),
            ),
            (
                "/rate/constraints/smoother/type",
                variants!(SmootherConfig: None Ema Median),
            ),
            (
                "/rate/increase/type",
                variants!(IncreasePolicyConfig: Multiplicative Additive),
            ),
        ] {
            for variant in variants {
                let path = format!("{path}/{variant}");
                assert!(found.contains(&path), "{path} is in no sample");
            }
        }
    }

    /// The paths of all objects in `value`.
    fn objects(value: &Value, at: String, found: &mut Vec<String>) {
        match value {
            Value::Object(parts) => {
                found.push(at.clone());
                let parts = parts.iter();
                parts.for_each(|(name, value)| objects(value, format!("{at}/{name}"), found));
            }
            Value::Array(items) => {
                let items = items.iter().enumerate();
                items.for_each(|(i, value)| objects(value, format!("{at}/{i}"), found));
            }
            _ => {}
        }
    }

    /// The paths of everything that has a rule, without the numbers of items.
    fn ruled(rule: Rule, at: &str, found: &mut BTreeSet<String>) {
        if let Rule::Parts(parts) = rule {
            for (name, rule) in parts {
                let path = format!("{at}/{name}");
                ruled(*rule, &path, found);
                assert!(found.insert(path.clone()), "{path} is there twice");
            }
        }
    }

    /// Something that nobody has thought about is hidden, but it should not stay so. A
    /// misspelled one would hide something for no reason.
    #[test]
    fn every_option_is_open_or_hidden_on_purpose() {
        let mut known = BTreeSet::new();
        for sample in samples() {
            let mut paths = Vec::new();
            objects(&sample, String::new(), &mut paths);
            for path in paths {
                let mut test = sample.clone();
                let object = test.pointer_mut(&path).unwrap().as_object_mut().unwrap();
                let present: Vec<_> = object.keys().cloned().collect();
                // serde ignores what else there is beside such a type.
                let has_no_parts = object.get("type") == Some(&json!("None"));
                object.insert("xyz".into(), 0.into());
                // The error names all that there are.
                let error = serde_json::from_value::<TestConfig>(test).err();
                let error = error.map(|e| e.to_string()).unwrap_or_default();
                let mut names: Vec<_> = match error.split_once("unknown field `xyz`, expected") {
                    Some((_, names)) => names.split('`').skip(1).step_by(2).collect(),
                    // Choices with a value, and what has no fixed names.
                    None => {
                        let last = path.rsplit('/').find(|name| name.parse::<usize>().is_err());
                        let is_choice = ["scheduler", "connection_policy", "params"]
                            .contains(&last.unwrap())
                            || path.ends_with("_size")
                            || path.ends_with("connection_lifetime");
                        assert!(is_choice || has_no_parts, "{path}: {error}");
                        Vec::new()
                    }
                };
                names.extend(present.iter().map(String::as_str));
                let is_name = |name: &&str| name.parse::<usize>().is_err();
                let path: Vec<_> = path.split('/').filter(is_name).collect();
                let path = path.join("/");
                known.extend(names.iter().map(|name| format!("{path}/{name}")));
            }
        }
        let mut decided = BTreeSet::new();
        ruled(TEST, "", &mut decided);
        let undecided: Vec<_> = known.difference(&decided).collect();
        assert!(
            undecided.is_empty(),
            "{undecided:?}: these need a rule in this file, and what is secret also has to \
             be in `TestConfig::secrets`, or it is stored"
        );
        let absent: Vec<_> = decided.difference(&known).collect();
        assert!(absent.is_empty(), "do not exist: {absent:?}");
    }

    /// Also in what is open otherwise.
    #[test]
    fn a_part_without_a_rule_is_hidden() {
        for sample in samples() {
            let mut paths = Vec::new();
            objects(&sample, String::new(), &mut paths);
            for path in paths {
                for secret in [json!("secret"), json!(["secret"]), json!({"a": "secret"})] {
                    let mut test = sample.clone();
                    test.pointer_mut(&path).unwrap()["xyz"] = secret;
                    let test = shown(TEST, &test);
                    assert!(!test.to_string().contains("secret"), "{path}: {test}");
                }
            }
        }
        let open = json!([1, {"a": "secret"}]);
        assert_eq!(shown(Rule::Open, &open), json!([1, HIDDEN]));
    }

    fn shown(rule: Rule, value: &Value) -> Value {
        let mut shown = String::new();
        rule.write(&to_raw_value(value).unwrap(), &mut shown);
        serde_json::from_str(&shown).unwrap()
    }

    #[test]
    fn whatever_is_no_pair_of_a_name_and_a_value_is_hidden() {
        let odd = json!([["a", "secret"], ["a", null], "secret", ["secret"], {"a": 1}, null]);
        let expected = json!([["a", HIDDEN], ["a", null], HIDDEN, HIDDEN, HIDDEN, null]);
        assert_eq!(shown(Rule::OnlyNames, &odd), expected);
        for rule in [Rule::OnlyNames, Rule::UntilQuery, Rule::Hidden] {
            assert_eq!(shown(rule, &json!({"a": 1})), HIDDEN);
        }
    }

    /// Nothing is lost or changed on the way.
    #[test]
    fn open_values_stay_as_they_are() {
        let odd = json!([1e300, -0.1, u64::MAX, "\"?\\\n\u{1f600}", [], {}, true]);
        let open = shown(Rule::Open, &odd);
        for i in [0, 1, 2, 3, 4, 6] {
            assert_eq!(open[i], odd[i]);
        }
        let url = json!(["http://a/\"ü?key=\"secret", "http://a/\"ü"]);
        let expected = json!([format!("http://a/\"ü?{HIDDEN}"), "http://a/\"ü"]);
        assert_eq!(shown(Rule::UntilQuery, &url), expected);
    }
}
