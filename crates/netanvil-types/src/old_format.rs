//! Reads tests as releases up to 0.1.36 wrote them, and versions built from source
//! after it.
//!
//! The releases had two forms: that of `POST /tests`, which a leader daemon also
//! stored, and that of `POST /test/start` and of files for `--rate-config`. After them,
//! there was one form with the names of today, but with the options of HTTP and of
//! connections beside those of the protocol. All are translated to the current one here,
//! and nowhere else are the old names known.
//!
//! A stored test is accepted. In a request, the old format is an error, which
//! [shows the same test](explain_test) in the current one.

use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};

use crate::config::{ProtocolConfig, RateConfig, TestConfig};
use crate::error::{NetAnvilError, Result};
use crate::parse::{format_duration, parse_duration};
use crate::target::public_part;

/// Which of the old forms a test is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// One of the two of 0.1.36, with the fields that were added to them before they
    /// were replaced.
    Released,
    /// The one after them.
    BetweenReleases,
}

/// Where a field is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// For every protocol.
    Test(&'static str),
    /// Only HTTP had an effect.
    Http(&'static str),
    /// Without an effect on protocols that have no connections.
    Connections(&'static str),
    /// If this was `false`, nobody waited for requests in flight. Now a drain timeout
    /// of 0 says so.
    NoDrain,
}

use Place::{Connections, Http, Test};

/// The fields that had the same name in all forms.
const COMMON: &[(&str, Place)] = &[
    ("targets", Test("/targets")),
    ("duration", Test("/duration")),
    ("rate", Test("/rate")),
    ("scheduler", Test("/scheduler")),
    ("timeout", Test("/timeout")),
    ("max_in_flight", Test("/max_in_flight")),
    ("control_interval", Test("/control_interval")),
    ("plugin", Test("/plugin")),
    ("max_requests", Test("/max_requests")),
    ("drain_timeout", Test("/drain_timeout")),
    ("spin", Test("/spin")),
    ("event_log", Test("/event_log")),
    ("control_trace", Test("/control_trace")),
    ("criteria", Test("/criteria")),
    ("method", Http("/method")),
    ("headers", Http("/headers")),
    ("body", Http("/body")),
    ("http_version", Http("/http_version")),
    ("tls_client", Http("/tls_client")),
    ("response_signal_headers", Http("/response_signal_headers")),
    (
        "tracked_response_headers",
        Http("/tracked_response_headers"),
    ),
    ("health_sample_rate", Http("/health_sample_rate")),
    ("connections.connect_timeout", Http("/connect_timeout")),
    ("connections.dns_mode", Http("/dns_mode")),
    ("connections.connection_policy", CONNECTION_POLICY),
];

const RELEASED: &[(&str, Place)] = &[
    ("num_cores", Test("/cores")),
    ("error_status_threshold", Http("/error_threshold")),
    ("external_metrics_url", Test("/external_metrics/url")),
    ("external_metrics_field", Test("/external_metrics/field")),
    ("autostop_threshold", Test("/max_errors")),
    ("refusestop_threshold", Test("/max_refused")),
    ("target_bytes", Test("/max_bytes")),
    ("graceful_shutdown", Place::NoDrain),
    ("warmup_duration", Test("/warmup")),
    ("bandwidth_limit_bps", Http("/bandwidth")),
    ("md5_check_enabled", Http("/check_md5")),
    // As `POST /tests` had them.
    ("connect_timeout", Http("/connect_timeout")),
    ("dns_mode", Http("/dns_mode")),
    ("connection_policy", CONNECTION_POLICY),
    ("max_connections", MAX_CONNECTIONS),
    // As `POST /test/start` had them.
    ("connections.request_timeout", Test("/timeout")),
    ("connections.max_connections_per_core", MAX_CONNECTIONS),
    ("connections.max_in_flight_per_core", Test("/max_in_flight")),
];

const BETWEEN_RELEASES: &[(&str, Place)] = &[
    ("cores", Test("/cores")),
    ("error_threshold", Http("/error_threshold")),
    ("external_metrics", Test("/external_metrics")),
    ("max_errors", Test("/max_errors")),
    ("max_refused", Test("/max_refused")),
    ("max_bytes", Test("/max_bytes")),
    ("warmup", Test("/warmup")),
    ("bandwidth", Http("/bandwidth")),
    ("check_md5", Http("/check_md5")),
    ("connections.max_connections", MAX_CONNECTIONS),
    (
        "connections.tcp_fast_open",
        Connections("/connections/tcp_fast_open"),
    ),
];

const CONNECTION_POLICY: Place = Connections("/connections/connection_policy");
const MAX_CONNECTIONS: Place = Connections("/connections/max_connections");

/// Where the current form has durations.
const DURATIONS: &[&str] = &[
    "/duration",
    "/control_interval",
    "/warmup",
    "/drain_timeout",
    "/timeout",
    "/protocol/connect_timeout",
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
pub(crate) const PLACEHOLDER: &str = "[fill in]";

/// The limit on a request in `POST /tests` if there was none. The default of UDP and
/// DNS is shorter today.
const DEFAULT_TIMEOUT: &str = "30s";

/// What a constraint did by default when its external metric was missing.
const DEFAULT_ON_MISSING: &str = "Ignore";

/// Why manual gains of the old form are refused in requests.
pub const OLD_GAINS: &str = "the gains `ki` and `kd` are now `ki_per_s` and `kd_s`, and all \
    gains have other units than in release 0.1.36, so its values must be converted or left out \
    (see the migration guide)";

const OLD_TRACKING_GAIN: &str = "`tracking_gain` does not exist any more, leave it out";

/// Read a test in one of the old forms. An error can repeat values of the test.
///
/// Options that had no effect on the protocol are left out.
pub fn read_test(old: &Value) -> Result<TestConfig> {
    read_with_left_out(old).map(|(test, _)| test)
}

/// Only a test of a version after 0.1.36, whose stored tests have no other sign of it.
pub fn read_between_releases(old: &Value) -> Result<TestConfig> {
    match Form::of(old) {
        Form::BetweenReleases => read_test(old),
        Form::Released => Err(invalid("not a test of a version between two releases")),
    }
}

/// The fields of a test, those of its connections with both names.
fn fields_of(old: &Map<String, Value>) -> Vec<(String, &Value)> {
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
    fields
}

impl Form {
    /// A test with only the fields that all forms have means the same in each of them,
    /// but for its rate and timeout, about which the releases are right.
    fn of(old: &Value) -> Self {
        let fields = old.as_object().map(fields_of).unwrap_or_default();
        let has_one_of = |names: &[(&str, Place)]| {
            let mut fields = fields.iter();
            fields.any(|(given, _)| names.iter().any(|(name, _)| name == given))
        };
        if has_one_of(BETWEEN_RELEASES) {
            return Self::BetweenReleases;
        }
        // In 0.1.36, a test had either connections or this form of the rate.
        let has_type = old.pointer("/rate/type").is_some();
        let both = old.get("connections").is_some() && has_type;
        match both && !has_one_of(RELEASED) {
            true => Self::BetweenReleases,
            false => Self::Released,
        }
    }

    fn place(self, name: &str) -> Option<Place> {
        let own = match self {
            Self::Released => RELEASED,
            Self::BetweenReleases => BETWEEN_RELEASES,
        };
        let mut known = COMMON.iter().chain(own);
        known.find(|(old, _)| *old == name).map(|(_, place)| *place)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Released => "release 0.1.36 and older",
            Self::BetweenReleases => "versions built from source after release 0.1.36",
        }
    }
}

/// Also returns the names of the fields that were set, but had no effect.
fn read_with_left_out(old: &Value) -> Result<(TestConfig, Vec<String>)> {
    let form = Form::of(old);
    let old = old.as_object().ok_or_else(|| invalid("not an object"))?;
    let missing = ["targets", "duration", "rate"]
        .into_iter()
        .find(|name| old.get(*name).is_none_or(Value::is_null));
    if let Some(name) = missing {
        return Err(invalid(format!("missing field `{name}`")));
    }
    // There was none for HTTP.
    let protocol = match old.get("protocol") {
        None | Some(Value::Null) => ProtocolConfig::default(),
        Some(protocol) => {
            // Tests with these are in the current form.
            if protocol.get("type") == Some(&"Http".into()) || protocol.get("connections").is_some()
            {
                return Err(invalid("not the protocol of an old test"));
            }
            let mut protocol = protocol.clone();
            translate_duration(protocol.pointer_mut("/loss_timeout"))?;
            parse(protocol)?
        }
    };
    let mut new = to_json(&TestConfig {
        protocol: protocol.clone(),
        ..Default::default()
    });
    let default = to_json(&TestConfig::default());
    let mut seen = Vec::new();
    let mut left_out = Vec::new();
    for (name, value) in fields_of(old) {
        if name == "protocol" {
            continue;
        }
        let place = form.place(&name);
        let place = place.ok_or_else(|| invalid(format!("unknown field `{name}`")))?;
        if seen.contains(&place) {
            return Err(invalid(format!("`{name}` is there twice")));
        }
        seen.push(place);
        // Everywhere the same as if the field was missing.
        if value.is_null() {
            continue;
        }
        let (path, has_effect) = match place {
            Place::NoDrain => continue,
            Test(path) => (path.to_owned(), true),
            Http(path) => (format!("/protocol{path}"), protocol.http().is_some()),
            Connections(path) => (format!("/protocol{path}"), protocol.connections().is_some()),
        };
        let mut value = match (place, form) {
            (Test("/rate"), Form::Released) => translate_rate(value)?,
            (MAX_CONNECTIONS, Form::Released)
                if name.contains('.') && *value == NO_LIMIT_CHOSEN =>
            {
                Value::Null
            }
            _ => value.clone(),
        };
        if has_effect {
            *put(&mut new, &path) = value;
            continue;
        }
        if DURATIONS.contains(&&*path) {
            translate_duration(Some(&mut value))?;
        }
        if default.pointer(&path) != Some(&value) {
            left_out.push(name);
        }
    }
    if form == Form::Released && !seen.contains(&Test("/timeout")) {
        new["timeout"] = DEFAULT_TIMEOUT.into();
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
    Ok((parse(new)?, left_out))
}

/// Because of which field of a stored test `read`, for example [`read_test`], fails, if it is
/// a single one. This does not repeat its value.
pub fn unreadable_field(old: &Value, read: fn(&Value) -> Result<TestConfig>) -> Option<&str> {
    let readable = json!({
        "targets": ["http://a"], "duration": "1s", "rate": {"type": "Static", "rps": 1.0},
    });
    let is_unreadable = |(name, value): &(&String, &Value)| {
        let mut only = readable.clone();
        only[name.as_str()] = (*value).clone();
        read(&only).is_err()
    };
    let (name, _) = old.as_object()?.iter().find(is_unreadable)?;
    Some(name)
}

/// Same for a configuration of the rate.
pub fn read_rate(old: &Value) -> Result<RateConfig> {
    parse(translate_rate(old)?)
}

/// What else to say about a test that is too large for [`explain_test`].
pub const IF_LARGE: &str =
    "if this test has the format of an older version, the migration guide says \
    what has changed. Only small ones are translated";

/// If this is a test in an old form, an explanation with the same test in the
/// current one. It does not repeat what may be secret, or long.
///
/// Also if only the gains are old, which must not be taken for new ones.
pub fn explain_test(given: &Value) -> Option<String> {
    let form = Form::of(given);
    let mut old = given.clone();
    let rate = old.get_mut("rate");
    let mut gains = rate.map(leave_out_gains).unwrap_or_default();
    // Only the releases took it without the others.
    if form == Form::BetweenReleases && !gains.are_certainly_old() {
        gains = OldGains::default();
        old = given.clone();
    }
    if !has_null_of_a_release(&old) && is_current::<TestConfig>(&old) {
        // All of it may be from a release if no field says otherwise.
        if form == Form::BetweenReleases || !gains.are_certainly_old() {
            return gains.without_a_test();
        }
    }
    let Ok((test, left_out)) = read_with_left_out(&old) else {
        return gains.without_a_test();
    };
    let mut new = to_json(&test);
    let mut withheld = withhold(&mut new);
    shorten(
        &mut new,
        &mut String::new(),
        &mut LONGEST.clone(),
        &mut withheld,
    );
    let fill_in = match withheld.is_empty() {
        true => String::new(),
        false => format!(
            ". Replace {PLACEHOLDER:?} in {} by the original values",
            withheld.join(", ")
        ),
    };
    let left_out = match left_out.is_empty() {
        true => String::new(),
        false => format!(
            ". Without an effect on {} and left out: {}",
            test.protocol.kind(),
            left_out.join(", ")
        ),
    };
    Some(format!(
        "this is the format of {}{fill_in}{}{left_out}. The same test in the current format: \
         {new}",
        form.name(),
        gains.appended()
    ))
}

/// [`explain_test`] for a configuration of the rate.
pub fn explain_rate(old: &Value) -> Option<String> {
    let mut old = old.clone();
    let gains = leave_out_gains(&mut old);
    if !gains.are_certainly_old() && is_current::<RateConfig>(&old) {
        return None;
    }
    let Ok(rate) = read_rate(&old) else {
        return gains.without_a_test();
    };
    let new = to_json(&rate);
    Some(format!(
        "this is the format of release 0.1.36 and older{}. The same rate in the current \
         format: {new}",
        gains.appended()
    ))
}

/// Whether `json` is in the current form, apart from fields that are there twice, which
/// a [`Value`] cannot show, and `null` where a value is needed. The error about these is
/// better than an explanation of the old one.
fn is_current<T: DeserializeOwned>(json: &Value) -> bool {
    fn without_null(json: &Value) -> Value {
        match json {
            Value::Object(fields) => {
                let given = fields.iter().filter(|(_, value)| !value.is_null());
                let given = given.map(|(name, value)| (name.clone(), without_null(value)));
                Value::Object(given.collect())
            }
            Value::Array(items) => items.iter().map(without_null).collect(),
            other => other.clone(),
        }
    }
    parse::<T>(without_null(json)).is_ok()
}

/// Whether a field that is `null` has a name that a test does not have, or is one that
/// used to be `null` for HTTP. Releases up to 0.1.36 took `null` for all that can be left
/// out.
fn has_null_of_a_release(test: &Value) -> bool {
    let fields = test.as_object().into_iter().flatten();
    let mut nulls = fields.filter(|(_, value)| value.is_null());
    nulls.any(|(name, _)| {
        if name == "protocol" {
            return true;
        }
        let error = serde_json::from_value::<TestConfig>(json!({ name: null })).err();
        error.is_some_and(|e| e.to_string().contains("unknown field"))
    })
}

/// Gains and their settings that were left out of a rate.
#[derive(Default)]
struct OldGains {
    /// `ki` or `kd`, with or without `kp`.
    old: bool,
    /// `kp` without another one, which looks the same in the current form.
    only_kp: bool,
    tracking: bool,
}

/// Release 0.1.36 took `kp`, `ki` and `kd` in JSON without a word, and tuned its own
/// gains. So the same test is one without them.
fn leave_out_gains(rate: &mut Value) -> OldGains {
    let fields = match rate.get("type") {
        Some(_) => Some(rate),
        None => rate.get_mut("Adaptive"),
    };
    let mut found = OldGains::default();
    for constraint in fields.into_iter().flat_map(|f| list(f, "constraints")) {
        if let Some(Value::Object(gains)) = constraint.get_mut("gains") {
            let old = are_old(gains);
            let only_kp = !old && !are_new(gains) && gains.contains_key("kp");
            if old || only_kp {
                ignore_manual(gains);
            }
            found.old |= old;
            found.only_kp |= only_kp;
        }
        let constraint = constraint.as_object_mut();
        found.tracking |= constraint.is_some_and(|c| c.remove("tracking_gain").is_some());
    }
    found
}

impl OldGains {
    fn are_certainly_old(&self) -> bool {
        self.old || self.tracking
    }

    /// For JSON that is not in the old form otherwise.
    fn without_a_test(&self) -> Option<String> {
        self.are_certainly_old().then(|| self.notes().join("; "))
    }

    fn appended(&self) -> String {
        self.notes().iter().map(|n| format!("; {n}")).collect()
    }

    fn notes(&self) -> Vec<&'static str> {
        let notes = [
            (self.old || self.only_kp, OLD_GAINS),
            (self.tracking, OLD_TRACKING_GAIN),
        ];
        let notes = notes.into_iter().filter(|(is_there, _)| *is_there);
        notes.map(|(_, note)| note).collect()
    }
}

fn are_old(gains: &Map<String, Value>) -> bool {
    ["ki", "kd"].iter().any(|name| gains.contains_key(*name))
}

fn are_new(gains: &Map<String, Value>) -> bool {
    let names = ["ki_per_s", "kd_s"];
    names.iter().any(|name| gains.contains_key(*name))
}

/// What 0.1.36 did with them. It took the settings of its own tuning beside them.
fn ignore_manual(gains: &mut Map<String, Value>) {
    for name in ["kp", "ki", "kd"] {
        gains.remove(name);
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
        if let Some(Value::Object(gains)) = constraint.get_mut("gains") {
            if by_0_1_36 {
                ignore_manual(gains);
            }
            for (old, new) in [("ki", "ki_per_s"), ("kd", "kd_s")] {
                if let Some(value) = gains.remove(old) {
                    gains.insert(new.into(), value);
                }
            }
        }
        if let Some(Value::Object(metric)) = constraint.get_mut("metric") {
            let on_missing = metric.entry("on_missing");
            on_missing.or_insert_with(|| DEFAULT_ON_MISSING.into());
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

/// More values of a list are not repeated in an explanation. Nobody has written longer
/// ones by hand.
const MOST_SHOWN: usize = 100;

/// The same for the bytes of a text.
const LONGEST_SHOWN: usize = 2048;

/// The same for all values together. It is well below the length at which an error is cut,
/// which could be in the middle of the JSON.
const LONGEST: usize = 32 * 1024;

/// The same for a text for which there is always room.
const SHORT: usize = 64;

/// Replace the end of long lists, and long texts, and say where that was. `name` is that of
/// the value. Of all values together, no more than about `left` bytes are kept.
fn shorten(value: &mut Value, name: &mut String, left: &mut usize, shortened: &mut Vec<String>) {
    let is_long = match value {
        Value::Object(fields) => {
            for (field, value) in fields {
                let length = name.len();
                if !name.is_empty() {
                    name.push('.');
                }
                name.push_str(field);
                *left = left.saturating_sub(field.len() + 4);
                shorten(value, name, left, shortened);
                name.truncate(length);
            }
            false
        }
        Value::Array(items) => {
            let length = items.len();
            let mut shown = 0;
            for item in items.iter_mut().take(MOST_SHOWN) {
                if *left == 0 {
                    break;
                }
                shorten(item, name, left, shortened);
                shown += 1;
            }
            items.truncate(shown);
            if shown < length {
                items.push(PLACEHOLDER.into());
            }
            shown < length
        }
        Value::String(text) => {
            let length = json!(&*text).to_string().len();
            // There are only so many fields, so short ones are always shown.
            let has_room = length <= SHORT || length <= *left;
            let is_long = text.len() > LONGEST_SHOWN || !has_room;
            match is_long {
                true => *text = PLACEHOLDER.into(),
                false => *left = left.saturating_sub(length),
            }
            is_long
        }
        other => {
            *left = left.saturating_sub(other.to_string().len());
            false
        }
    };
    if is_long && !shortened.contains(name) {
        shortened.push(name.clone());
    }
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
        "/protocol/body",
        "/plugin/source",
        "/protocol/payload_hex",
        "/protocol/password",
        "/protocol/command",
        "/protocol/args",
        "/protocol/tls_client/client_cert",
        "/protocol/tls_client/client_key",
        "/protocol/tls_client/ca_cert",
    ] {
        replace(&path[1..].replace('/', "."), test.pointer_mut(path));
    }
    // The whole header may be where only its name belongs.
    let is_odd = |name: &&mut Value| name.as_str().is_some_and(|name| !is_token(name));
    let protocol = &mut test["protocol"];
    for header in list(protocol, "headers") {
        replace("protocol.headers", header.get_mut(1));
        replace("protocol.headers", header.get_mut(0).filter(is_odd));
    }
    for name in list(protocol, "tracked_response_headers") {
        replace(
            "protocol.tracked_response_headers",
            Some(name).filter(is_odd),
        );
    }
    for signal in list(protocol, "response_signal_headers") {
        let name = signal.get_mut("header").filter(is_odd);
        replace("protocol.response_signal_headers.header", name);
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
fn put<'a>(value: &'a mut Value, path: &str) -> &'a mut Value {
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

fn parse<T: DeserializeOwned>(json: Value) -> Result<T> {
    serde_json::from_value(json).map_err(|e| invalid(e.to_string()))
}

fn invalid(what: impl Into<String>) -> NetAnvilError {
    NetAnvilError::Config(what.into())
}
