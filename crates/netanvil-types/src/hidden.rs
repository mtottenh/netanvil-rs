//! A test for those who may know of it, but not what it sends.

use serde_json::Value;

use crate::config::TestConfig;

/// Stands for what only those may see who control a test.
pub const HIDDEN: &str = "[hidden]";

/// Options of a [`TestConfig`] that say nothing about the content of its requests.
/// [`without_content`](TestConfig::without_content) hides all that are not here, so a
/// new one stays hidden until somebody has thought about it.
const OPEN: &[&str] = &[
    "method",
    "duration",
    "rate",
    "cores",
    "timeout",
    "error_threshold",
    "scheduler",
    "http_version",
    "connections",
    "response_signal_headers",
    "max_requests",
    "max_errors",
    "drain_timeout",
    "max_in_flight",
    "health_sample_rate",
    "control_trace",
    "control_interval",
    "warmup",
    "max_refused",
    "max_bytes",
    "spin",
    "bandwidth",
    "tracked_response_headers",
    "check_md5",
    "event_log",
    "criteria",
];

/// Options of which some parts are open, and which these are.
const PARTLY_OPEN: &[(&str, &[&str])] = &[
    (
        "protocol",
        &[
            "type",
            "mode",
            "framing",
            "request_size",
            "response_size",
            "expect_response",
            "latency_us",
            "error_rate",
            "matching",
            "max_sockets",
            "loss_timeout",
            "domains",
            "query_type",
            "recursion",
            "db",
            "command",
        ],
    ),
    ("plugin", &["plugin_type", "limits"]),
    (
        "tls_client",
        &[
            "verify_server",
            "ca_cert",
            "sni_override",
            "cipher_list",
            "disable_session_resumption",
        ],
    ),
];

impl TestConfig {
    /// The test as JSON for those who may know of it, but not what it sends. Values
    /// of headers, bodies, payloads, arguments, keys and the code of a plugin are
    /// [`HIDDEN`], and so is what URLs ask for after a `?`.
    pub fn without_content(&self) -> Value {
        let mut test = serde_json::to_value(self).unwrap_or_default();
        for (name, value) in test.as_object_mut().into_iter().flatten() {
            match name.as_str() {
                name if OPEN.contains(&name) => {}
                "targets" => hide_query(value),
                "external_metrics" => {
                    if let Some(url) = value.get_mut("url") {
                        hide_query(url);
                    }
                }
                // Each one is a pair of its name and its value.
                "headers" => match value {
                    Value::Array(headers) => {
                        for header in headers {
                            match header.as_array_mut().map(Vec::as_mut_slice) {
                                Some([_name, value]) => hide(value),
                                _ => hide(header),
                            }
                        }
                    }
                    value => hide(value),
                },
                name => {
                    let open = PARTLY_OPEN.iter().find(|(n, _)| *n == name);
                    match (open, value) {
                        (Some((_, open)), Value::Object(parts)) => {
                            for (part, value) in parts {
                                if !open.contains(&part.as_str()) {
                                    hide(value);
                                }
                            }
                        }
                        (_, value) => hide(value),
                    }
                }
            }
        }
        test
    }
}

/// That there is nothing can be seen.
fn hide(value: &mut Value) {
    if !value.is_null() {
        *value = HIDDEN.into();
    }
}

fn hide_query(urls: &mut Value) {
    match urls {
        Value::Array(urls) => urls.iter_mut().for_each(hide_query),
        Value::String(url) => {
            if let Some((open, _)) = url.split_once('?') {
                *url = format!("{open}?{HIDDEN}");
            }
        }
        other => hide(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_test_sends_can_be_hidden() {
        const SECRET: &str = "secret";
        let base64 = |text: &str| {
            use base64::prelude::{Engine, BASE64_STANDARD};
            BASE64_STANDARD.encode(text)
        };
        let hex: String = SECRET.bytes().map(|b| format!("{b:02x}")).collect();
        let zero = serde_json::json!({"type": "Fixed", "params": 0});
        for (option, value, shown) in [
            (
                "targets",
                serde_json::json!(["http://a/b?key=secret", "http://b/", "a:1"]),
                serde_json::json!(["http://a/b?[hidden]", "http://b/", "a:1"]),
            ),
            (
                "external_metrics",
                serde_json::json!({"url": "http://a/b?key=secret", "field": "load"}),
                serde_json::json!({"url": "http://a/b?[hidden]", "field": "load"}),
            ),
            (
                "headers",
                serde_json::json!([["Authorization", "secret"], ["X", "secret"]]),
                serde_json::json!([["Authorization", HIDDEN], ["X", HIDDEN]]),
            ),
            ("body", SECRET.into(), HIDDEN.into()),
            (
                "body",
                serde_json::json!({"base64": base64(SECRET)}),
                HIDDEN.into(),
            ),
            (
                "plugin",
                serde_json::json!({"plugin_type": "Lua", "source": base64(SECRET)}),
                serde_json::json!({
                    "plugin_type": "Lua",
                    "source": HIDDEN,
                    "limits": serde_json::to_value(crate::PluginLimits::default()).unwrap(),
                }),
            ),
            (
                "protocol",
                serde_json::json!({"type": "Tcp", "mode": "echo", "payload_hex": hex,
                                   "framing": "raw", "request_size": zero,
                                   "response_size": zero}),
                serde_json::json!({"type": "Tcp", "mode": "echo", "payload_hex": HIDDEN,
                                   "framing": "raw", "request_size": zero,
                                   "response_size": zero, "expect_response": true}),
            ),
            (
                "protocol",
                serde_json::json!({"type": "Redis", "password": SECRET, "db": 1,
                                   "command": "SET", "args": ["key", SECRET]}),
                serde_json::json!({"type": "Redis", "password": HIDDEN, "db": 1,
                                   "command": "SET", "args": HIDDEN}),
            ),
            (
                "tls_client",
                serde_json::json!({"client_cert": "mine", "client_key": SECRET, "ca_cert": "ca"}),
                serde_json::json!({"client_cert": HIDDEN, "client_key": HIDDEN, "ca_cert": "ca",
                                   "verify_server": true, "sni_override": null,
                                   "cipher_list": null, "disable_session_resumption": false}),
            ),
        ] {
            let mut test = serde_json::to_value(TestConfig::default()).unwrap();
            let mut expected = test.clone();
            test[option] = value;
            expected[option] = shown;
            let test: TestConfig = serde_json::from_value(test).unwrap();
            assert_eq!(test.without_content(), expected, "{option}");
        }
    }

    /// An option that nobody has thought about is hidden, but it should not stay so.
    #[test]
    fn every_option_is_open_or_hidden_on_purpose() {
        let mut decided: Vec<_> = PARTLY_OPEN.iter().map(|(name, _)| *name).collect();
        decided.extend(OPEN);
        // These have a rule of their own, or all of it is hidden.
        decided.extend(["targets", "external_metrics", "headers", "body"]);
        // This names all that there are.
        let error = serde_json::from_str::<TestConfig>(r#"{"xyz": 0}"#).unwrap_err();
        let error = error.to_string();
        let options: Vec<_> = error.split('`').skip(3).step_by(2).collect();
        assert!(options.len() > decided.len() / 2, "{error}");
        let undecided: Vec<_> = options.iter().filter(|o| !decided.contains(o)).collect();
        assert!(undecided.is_empty(), "hidden for no reason: {undecided:?}");
    }

    /// A misspelled one would hide something for no reason.
    #[test]
    fn everything_that_is_open_exists() {
        let is_known = |option: &str, value: Value| {
            let mut test = serde_json::to_value(TestConfig::default()).unwrap();
            test[option] = value;
            let error = serde_json::from_value::<TestConfig>(test).err();
            !error.is_some_and(|e| e.to_string().contains("unknown field"))
        };
        for option in OPEN {
            assert!(is_known(option, Value::Null), "{option}");
        }
        let is_known_part = |option: &str, part: &str| match option {
            "protocol" => ["Tcp", "Udp", "Dns", "Redis"].iter().any(|protocol| {
                let mut value = serde_json::json!({ part: 1 });
                value["type"] = (*protocol).into();
                is_known(option, value)
            }),
            _ => is_known(option, serde_json::json!({ part: 1 })),
        };
        for (option, parts) in PARTLY_OPEN {
            for part in *parts {
                assert!(is_known_part(option, part), "{option}: {part}");
            }
            assert!(!is_known_part(option, "xyz"), "{option}");
        }
        assert!(!is_known("rates", Value::Null));
    }
}
