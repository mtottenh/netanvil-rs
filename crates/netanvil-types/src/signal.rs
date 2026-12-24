//! Signals from outside: how long one that is pushed to a running test lives,
//! and what one that is asked for looks like.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::{NetAnvilError, Result};

/// How long a pushed value stands for the current state of its source.
///
/// Three default control intervals: a source that pushes more slowly than the
/// controller runs is still seen on every tick, while one that has died is
/// noticed soon. After this the signal is absent, and the constraint that uses
/// it applies its own `stale_after_ticks` and `on_missing`.
pub const SIGNAL_LIFETIME: Duration = Duration::from_secs(9);

/// An endpoint that is asked for a number, for example the load of the target.
///
/// A node asks for it itself, with a client that can do less than the one of a
/// leader, which asks for all of its agents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsSource {
    pub url: String,
    /// The field with the number in the JSON object that it answers with, and
    /// the name of the external signal.
    pub field: String,
}

impl MetricsSource {
    /// Where the two are separate options. One is of no use without the other.
    pub fn from_options(url: Option<String>, field: Option<String>) -> Result<Option<Self>> {
        match (url, field) {
            (Some(url), Some(field)) => Ok(Some(Self { url, field })),
            (None, None) => Ok(None),
            _ => Err(NetAnvilError::Config(
                "external_metrics_url and external_metrics_field must be given together".into(),
            )),
        }
    }

    /// Check what a leader can ask, which is all that anybody can.
    pub fn check(&self) -> Result<()> {
        Self::check_url(&self.url).map_err(invalid)
    }

    /// Like [`check`](Self::check), without saying in the error what this is about.
    /// It does not repeat the URL, as that can contain a password.
    pub fn check_url(url: &str) -> std::result::Result<(), String> {
        match parse(url)?.scheme() {
            "http" | "https" => Ok(()),
            _ => Err("must be an http or https URL".into()),
        }
    }

    /// The URL if a node can ask it: over plain HTTP, without a password.
    pub fn url_for_node(&self) -> Result<Url> {
        Self::parse_for_node(&self.url).map_err(invalid)
    }

    /// Like [`url_for_node`](Self::url_for_node), with errors like those of
    /// [`check_url`](Self::check_url).
    pub fn parse_for_node(url: &str) -> std::result::Result<Url, String> {
        let url = parse(url)?;
        if url.scheme() != "http" {
            return Err("only http:// is supported".into());
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("a user name or password is not supported".into());
        }
        Ok(url)
    }
}

fn parse(url: &str) -> std::result::Result<Url, String> {
    Url::parse(url).map_err(|e| e.to_string())
}

/// The field has another name in each form of a test, and the option has none of
/// them.
fn invalid(problem: String) -> NetAnvilError {
    NetAnvilError::Config(format!("URL of the external metrics: {problem}"))
}

/// Longest answer of an endpoint with an external metric that is read.
pub const MAX_SIGNAL_BYTES: usize = 1024 * 1024;

/// Get the number `field` out of the answer of an endpoint with an external
/// metric: a JSON object, with a status that says that all is well. Whatever is
/// in an error message is not a measurement.
///
/// The errors do not repeat what the server said, as that can be long.
pub fn read_answer(status: u16, body: &[u8], field: &str) -> std::result::Result<f64, String> {
    if !(200..300).contains(&status) {
        return Err(format!("the answer has the HTTP status {status}"));
    }
    if body.len() > MAX_SIGNAL_BYTES {
        return Err(format!(
            "the answer is longer than {MAX_SIGNAL_BYTES} bytes"
        ));
    }
    if body.trim_ascii().is_empty() {
        return Err("the answer is empty".into());
    }
    let answer: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| "the answer is not JSON")?;
    let value = answer.get(field).and_then(|v| v.as_f64());
    value.ok_or_else(|| "the answer has no such number".into())
}

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    value: f64,
    pushed_at: Instant,
    /// Whether [`SignalStore::current`] has returned this value yet.
    read: bool,
}

/// Latest value of each pushed signal, until it expires.
///
/// Shared by the single-node control API and the distributed leader, so that a
/// pushed signal means the same in both.
#[derive(Debug, Clone, Default)]
pub struct SignalStore {
    entries: Vec<Entry>,
}

impl SignalStore {
    /// Record a new value, replacing the previous one of the same name.
    pub fn push(&mut self, name: String, value: f64, now: Instant) {
        self.entries.retain(|e| e.name != name);
        self.entries.push(Entry {
            name,
            value,
            pushed_at: now,
            read: false,
        });
    }

    /// The signals that are current at `now`. Drops the expired ones.
    ///
    /// Every push is returned at least once, even if the reader polls less
    /// often than [`SIGNAL_LIFETIME`].
    pub fn current(&mut self, now: Instant) -> Vec<(String, f64)> {
        self.entries
            .retain(|e| !e.read || now.saturating_duration_since(e.pushed_at) < SIGNAL_LIFETIME);
        self.entries
            .iter_mut()
            .map(|e| {
                e.read = true;
                (e.name.clone(), e.value)
            })
            .collect()
    }

    /// Forget all signals, e.g. when a test ends.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_stays_current_between_pushes_then_expires() {
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let mut store = SignalStore::default();
        store.push("load".into(), 80.0, at(0));
        assert_eq!(store.current(at(1)), vec![("load".into(), 80.0)]);
        assert_eq!(store.current(at(8)), vec![("load".into(), 80.0)]);
        assert!(store.current(at(9)).is_empty());

        store.push("load".into(), 70.0, at(10));
        store.push("load".into(), 60.0, at(11));
        assert_eq!(store.current(at(12)), vec![("load".into(), 60.0)]);
    }

    #[test]
    fn a_source_is_a_url_and_a_field() {
        let text = |text: &str| Some(text.to_string());
        let source = |url: &str| MetricsSource {
            url: url.into(),
            field: "load".into(),
        };
        let given = MetricsSource::from_options(text("http://a/"), text("load"));
        assert_eq!(given.unwrap(), Some(source("http://a/")));
        assert_eq!(MetricsSource::from_options(None, None).unwrap(), None);
        for (url, field) in [(text("http://a/"), None), (None, text("load"))] {
            let error = MetricsSource::from_options(url, field).unwrap_err();
            assert!(error.to_string().contains("together"), "{error}");
        }
        for (url, by_node, by_leader) in [
            ("http://127.0.0.1/load", true, true),
            ("HTTP://a:1/load?b", true, true),
            ("http://me:c2VjcmV0@a/", false, true),
            ("http://me@a/", false, true),
            ("https://a/load", false, true),
            ("file:///etc/hostname", false, false),
            ("127.0.0.1/load", false, false),
            ("http://", false, false),
            ("", false, false),
        ] {
            let source = source(url);
            assert_eq!(source.url_for_node().is_ok(), by_node, "{url}");
            assert_eq!(source.check().is_ok(), by_leader, "{url}");
            for error in [source.url_for_node().err(), source.check().err()] {
                let error = error.map_or(String::new(), |e| e.to_string());
                assert!(!error.contains("c2VjcmV0"), "{error}");
                assert!(error.is_empty() || error.contains("external metrics"));
            }
        }
    }

    #[test]
    fn only_a_successful_answer_with_the_number_counts() {
        let read = |status, body: &str| read_answer(status, body.as_bytes(), "load");
        assert_eq!(read(200, r#"{"load": 82.5, "x": 1}"#), Ok(82.5));
        assert_eq!(read(203, " {\"load\": 3}\r\n"), Ok(3.0));
        for status in [0, 199, 302, 404, 500] {
            let error = read(status, r#"{"load": 1}"#).unwrap_err();
            assert!(error.contains(&status.to_string()), "{error}");
        }
        for body in ["", " ", "load", "{}", "[1]", r#"{"load": "1"}"#] {
            assert!(read(200, body).is_err(), "{body:?}");
        }
        let long = " ".repeat(MAX_SIGNAL_BYTES) + r#"{"load": 1}"#;
        assert!(read(200, &long).unwrap_err().contains("longer"));
    }

    #[test]
    fn slow_reader_sees_each_push_once() {
        let t0 = Instant::now();
        let mut store = SignalStore::default();
        store.push("load".into(), 80.0, t0);
        assert_eq!(store.current(t0 + Duration::from_secs(30)).len(), 1);
        assert!(store.current(t0 + Duration::from_secs(31)).is_empty());
    }
}
