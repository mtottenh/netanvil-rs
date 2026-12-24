//! Reads tests as releases up to 0.1.36 wrote them.
//!
//! There were two forms: that of `POST /tests`, which a leader daemon also stored,
//! and that of `POST /test/start` and of files for `--rate-config`. Both are
//! translated to the current one here, and nowhere else are the old names known.
//! Fields that only development versions had are read, too.
//!
//! A stored test is accepted. In a request, the old format is an error, which
//! [shows the same test](explain_test) in the current one.

use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::config::{RateConfig, TestConfig};
use crate::error::{NetAnvilError, Result};
use crate::parse::{format_duration, parse_duration};
use crate::target::public_part;

/// Every field of the two forms, and where it is now.
const FIELDS: &[(&str, &str)] = &[
    ("targets", "/targets"),
    ("method", "/method"),
    ("duration", "/duration"),
    ("rate", "/rate"),
    ("headers", "/headers"),
    ("body", "/body"),
    ("num_cores", "/cores"),
    ("error_status_threshold", "/error_threshold"),
    ("scheduler", "/scheduler"),
    ("http_version", "/http_version"),
    ("protocol", "/protocol"),
    ("plugin", "/plugin"),
    ("external_metrics_url", "/external_metrics/url"),
    ("external_metrics_field", "/external_metrics/field"),
    ("response_signal_headers", "/response_signal_headers"),
    ("max_requests", "/max_requests"),
    ("autostop_threshold", "/max_errors"),
    ("refusestop_threshold", "/max_refused"),
    ("target_bytes", "/max_bytes"),
    ("graceful_shutdown", NO_DRAIN),
    ("spin", "/spin"),
    ("drain_timeout", "/drain_timeout"),
    ("control_interval", "/control_interval"),
    ("warmup_duration", "/warmup"),
    ("health_sample_rate", "/health_sample_rate"),
    ("control_trace", "/control_trace"),
    ("bandwidth_limit_bps", "/bandwidth"),
    ("tls_client", "/tls_client"),
    ("tracked_response_headers", "/tracked_response_headers"),
    ("md5_check_enabled", "/check_md5"),
    ("event_log", "/event_log"),
    ("criteria", "/criteria"),
    // As `POST /tests` had them.
    ("timeout", "/timeout"),
    ("connect_timeout", "/connections/connect_timeout"),
    ("connection_policy", "/connections/connection_policy"),
    ("dns_mode", "/connections/dns_mode"),
    ("max_connections", MAX_CONNECTIONS),
    ("max_in_flight", "/max_in_flight"),
    // As `POST /test/start` had them.
    ("connections.request_timeout", "/timeout"),
    (
        "connections.connect_timeout",
        "/connections/connect_timeout",
    ),
    (
        "connections.connection_policy",
        "/connections/connection_policy",
    ),
    ("connections.dns_mode", "/connections/dns_mode"),
    ("connections.max_connections_per_core", MAX_CONNECTIONS),
    ("connections.max_in_flight_per_core", "/max_in_flight"),
];

const MAX_CONNECTIONS: &str = "/connections/max_connections";

/// If this was `false`, nobody waited for requests in flight. Now a drain timeout of 0
/// says so.
const NO_DRAIN: &str = "";

/// Where the current form has durations.
const DURATIONS: &[&str] = &[
    "/duration",
    "/control_interval",
    "/warmup",
    "/drain_timeout",
    "/timeout",
    "/connections/connect_timeout",
    "/protocol/loss_timeout",
];

/// Limits of a plugin, which were numbers.
const MILLISECONDS: &[(&str, &str)] = &[
    ("load_timeout_ms", "load_timeout"),
    ("call_timeout_ms", "call_timeout"),
];

/// What 0.1.36 always wrote as `connections.max_connections_per_core` if nobody had
/// chosen a limit. Only TCP observed it, and it is still the default there.
const NO_LIMIT_CHOSEN: u64 = 100;

/// What stands for a value that is not repeated.
const PLACEHOLDER: &str = "[fill in]";

/// Why manual gains of the old form are refused in requests.
pub const OLD_GAINS: &str = "the gains `ki` and `kd` are now `ki_per_s` and `kd_s`, and all \
    gains have other units than in release 0.1.36, so its values must be converted or left out \
    (see the migration guide)";

const OLD_TRACKING_GAIN: &str = "`tracking_gain` does not exist any more, leave it out";

/// Read a test in one of the old forms. An error can repeat values of the test.
pub fn read_test(old: &Value) -> Result<TestConfig> {
    let old = old.as_object().ok_or_else(|| invalid("not an object"))?;
    let missing = ["targets", "duration", "rate"]
        .into_iter()
        .find(|name| old.get(*name).is_none_or(Value::is_null));
    if let Some(name) = missing {
        return Err(invalid(format!("missing field `{name}`")));
    }
    let mut fields = Vec::new();
    for (name, value) in old {
        match value.as_object() {
            Some(connections) if name == "connections" => {
                let nested = connections.iter();
                fields.extend(nested.map(|(name, value)| (format!("connections.{name}"), value)));
            }
            _ => fields.push((name.clone(), value)),
        }
    }
    let mut new = to_json(&TestConfig::default());
    let mut seen = Vec::new();
    for (name, value) in fields {
        let path = FIELDS.iter().find(|(old, _)| *old == name);
        let (_, path) = path.ok_or_else(|| invalid(format!("unknown field `{name}`")))?;
        if seen.contains(path) {
            return Err(invalid(format!("`{name}` is there twice")));
        }
        seen.push(path);
        if *path == NO_DRAIN {
            continue;
        }
        // Everywhere the same as if the field was missing.
        if !value.is_null() {
            let value = match *path {
                "/rate" => translate_rate(value)?,
                MAX_CONNECTIONS if name.contains('.') && *value == NO_LIMIT_CHOSEN => Value::Null,
                _ => value.clone(),
            };
            *place(&mut new, path) = value;
        }
    }
    match old.get("graceful_shutdown") {
        Some(Value::Bool(false)) => new["drain_timeout"] = "0s".into(),
        None | Some(Value::Null | Value::Bool(true)) => {}
        Some(_) => return Err(invalid("graceful_shutdown: neither true nor false")),
    }
    for path in DURATIONS {
        translate_duration(new.pointer_mut(path))?;
    }
    if let Some(Value::Object(limits)) = new.pointer_mut("/plugin/limits") {
        for (old, new) in MILLISECONDS {
            if let Some(value) = limits.remove(*old) {
                let millis = value.as_u64().ok_or_else(|| invalid(*old))?;
                let duration = format_duration(Duration::from_millis(millis));
                limits.insert(new.to_string(), duration.into());
            }
        }
    }
    parse(new)
}

/// Same for a configuration of the rate.
pub fn read_rate(old: &Value) -> Result<RateConfig> {
    parse(translate_rate(old)?)
}

/// If this is a test in an old form, an explanation with the same test in the
/// current one. It does not repeat what may be secret, or long.
///
/// Also if only the gains are old, which must not be taken for new ones.
pub fn explain_test(old: &Value) -> Option<String> {
    let mut old = old.clone();
    let notes = old.get_mut("rate").map(leave_out_gains).unwrap_or_default();
    let Ok(test) = read_test(&old) else {
        return only_notes(notes);
    };
    let mut new = to_json(&test);
    let withheld = withhold(&mut new);
    let fill_in = match withheld.is_empty() {
        true => String::new(),
        false => format!(
            ". Replace {PLACEHOLDER:?} in {} by the original values",
            withheld.join(", ")
        ),
    };
    Some(format!(
        "this is the format of release 0.1.36 and older{fill_in}. The same test in the current \
         format{}: {new}",
        in_brackets(notes)
    ))
}

/// [`explain_test`] for a configuration of the rate.
pub fn explain_rate(old: &Value) -> Option<String> {
    let mut old = old.clone();
    let notes = leave_out_gains(&mut old);
    let Ok(rate) = read_rate(&old) else {
        return only_notes(notes);
    };
    let new = to_json(&rate);
    Some(format!(
        "this is the format of release 0.1.36 and older. The same rate in the current \
         format{}: {new}",
        in_brackets(notes)
    ))
}

/// Release 0.1.36 took `kp`, `ki` and `kd` in JSON without a word, and tuned its own
/// gains. So the same test is one without them. Returns what has to be said about it.
fn leave_out_gains(rate: &mut Value) -> Vec<&'static str> {
    let fields = match rate.get("type") {
        Some(_) => Some(rate),
        None => rate.get_mut("Adaptive"),
    };
    let (mut gains, mut tracking) = (false, false);
    for constraint in fields.into_iter().flat_map(|f| list(f, "constraints")) {
        if let Some(constraint) = constraint.as_object_mut() {
            if constraint.get("gains").is_some_and(are_old) {
                constraint.remove("gains");
                gains = true;
            }
            tracking |= constraint.remove("tracking_gain").is_some();
        }
    }
    let notes = [(gains, OLD_GAINS), (tracking, OLD_TRACKING_GAIN)];
    let notes = notes.into_iter().filter(|(is_there, _)| *is_there);
    notes.map(|(_, note)| note).collect()
}

fn are_old(gains: &Value) -> bool {
    ["ki", "kd"].iter().any(|name| gains.get(name).is_some())
}

/// For JSON that is not in the old form otherwise.
fn only_notes(notes: Vec<&str>) -> Option<String> {
    (!notes.is_empty()).then(|| notes.join("; "))
}

fn in_brackets(notes: Vec<&str>) -> String {
    match only_notes(notes) {
        Some(notes) => format!(", without what cannot be taken over ({notes})"),
        None => String::new(),
    }
}

fn translate_rate(old: &Value) -> Result<Value> {
    let old = old
        .as_object()
        .ok_or_else(|| invalid("rate: not an object"))?;
    let (kind, mut fields) = match old.get("type") {
        // As in `POST /tests`.
        Some(kind) => {
            let kind = kind.as_str().ok_or_else(|| invalid("rate: type"))?;
            let mut fields = old.clone();
            fields.remove("type");
            (kind, Value::Object(fields))
        }
        // As in `POST /test/start`: {"Static": {}}
        None => {
            let mut only = old.iter();
            let (Some((kind, fields)), None) = (only.next(), only.next()) else {
                return Err(invalid("rate: not one of the types"));
            };
            let mut fields = fields.clone();
            // It was always written, and meant the default. Now it means that there
            // is no floor.
            if let Some(fields) = fields.as_object_mut() {
                if fields.get("floor").is_some_and(Value::is_null) {
                    fields.remove("floor");
                }
            }
            (kind.as_str(), fields)
        }
    };
    for path in [
        "/warmup/duration",
        "/cooldown/feedback_delay",
        "/floor/window",
    ] {
        translate_duration(fields.pointer_mut(path))?;
    }
    for step in list(&mut fields, "steps") {
        translate_duration(step.get_mut(0))?;
    }
    for constraint in list(&mut fields, "constraints") {
        translate_duration(constraint.pointer_mut("/gains/autotune_duration"))?;
        let Some(constraint) = constraint.as_object_mut() else {
            continue;
        };
        // 0.1.36 wrote it with every setpoint, and ignored gains that were given.
        // Development versions wrote gains in the units of today.
        let by_0_1_36 = constraint.remove("tracking_gain").is_some();
        if constraint.get("gains").is_some_and(are_old) {
            if by_0_1_36 {
                constraint.remove("gains");
            } else if let Some(Value::Object(gains)) = constraint.get_mut("gains") {
                for (old, new) in [("ki", "ki_per_s"), ("kd", "kd_s")] {
                    if let Some(value) = gains.remove(old) {
                        gains.insert(new.into(), value);
                    }
                }
            }
        }
    }
    let object = fields
        .as_object_mut()
        .ok_or_else(|| invalid("rate: not an object"))?;
    object.insert("type".into(), kind.into());
    Ok(fields)
}

fn list<'a>(fields: &'a mut Value, name: &str) -> impl Iterator<Item = &'a mut Value> {
    let list = fields.get_mut(name).and_then(Value::as_array_mut);
    list.into_iter().flatten()
}

/// `POST /tests` had durations as text, and the other form as seconds and nanoseconds.
fn translate_duration(value: Option<&mut Value>) -> Result<()> {
    if let Some(value) = value {
        let duration = match &*value {
            Value::Null => return Ok(()),
            Value::String(text) => parse_duration(text).map_err(|e| invalid(e.to_string()))?,
            other => parse(other.clone())?,
        };
        *value = format_duration(duration).into();
    }
    Ok(())
}

/// Replace what an error must not repeat, as it can end up in a log: secrets, what
/// is sent to the target, and plugins. Returns the names of the fields.
fn withhold(test: &mut Value) -> Vec<String> {
    let mut withheld = Vec::new();
    let mut replace = |name: &str, value: Option<&mut Value>| {
        let is_empty = |v: &Value| match v {
            Value::Null => true,
            Value::String(text) => text.is_empty(),
            Value::Array(items) => items.is_empty(),
            _ => false,
        };
        if let Some(value) = value.filter(|v| !is_empty(v)) {
            *value = match value {
                Value::Array(_) => json!([PLACEHOLDER]),
                _ => PLACEHOLDER.into(),
            };
            if !withheld.iter().any(|known| known == name) {
                withheld.push(name.to_string());
            }
        }
    };
    for path in [
        "/body",
        "/plugin/source",
        "/protocol/payload_hex",
        "/protocol/password",
        "/protocol/command",
        "/protocol/args",
        "/tls_client/client_cert",
        "/tls_client/client_key",
        "/tls_client/ca_cert",
    ] {
        replace(&path[1..].replace('/', "."), test.pointer_mut(path));
    }
    // The whole header may be where only its name belongs.
    let is_odd = |name: &&mut Value| name.as_str().is_some_and(|name| !is_token(name));
    for header in list(test, "headers") {
        replace("headers", header.get_mut(1));
        replace("headers", header.get_mut(0).filter(is_odd));
    }
    for name in list(test, "tracked_response_headers") {
        replace("tracked_response_headers", Some(name).filter(is_odd));
    }
    for signal in list(test, "response_signal_headers") {
        let name = signal.get_mut("header").filter(is_odd);
        replace("response_signal_headers.header", name);
    }
    let mut replace_url = |name: &str, url: Option<&mut Value>| {
        let shown = match url.as_ref().and_then(|url| public_part(url.as_str()?)) {
            Some((_, true)) => return,
            Some((host, false)) => format!("{host}/{PLACEHOLDER}"),
            None => PLACEHOLDER.into(),
        };
        if let Some(url) = url {
            replace(name, Some(&mut *url));
            *url = shown.into();
        }
    };
    for target in list(test, "targets") {
        replace_url("targets", Some(target));
    }
    replace_url(
        "external_metrics.url",
        test.pointer_mut("/external_metrics/url"),
    );
    withheld
}

/// Whether this can be the name of a header.
fn is_token(name: &str) -> bool {
    let is_allowed = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
    !name.is_empty() && name.chars().all(is_allowed)
}

/// The value at a path, in objects that are made if they are missing.
fn place<'a>(value: &'a mut Value, path: &str) -> &'a mut Value {
    path.split('/').skip(1).fold(value, |value, name| {
        if !value.is_object() {
            *value = Value::Object(Map::new());
        }
        &mut value[name]
    })
}

fn to_json(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).expect("can always be written as JSON")
}

fn parse<T: serde::de::DeserializeOwned>(json: Value) -> Result<T> {
    serde_json::from_value(json).map_err(|e| invalid(e.to_string()))
}

fn invalid(what: impl Into<String>) -> NetAnvilError {
    NetAnvilError::Config(what.into())
}
