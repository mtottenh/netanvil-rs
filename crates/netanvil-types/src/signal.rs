//! Signals from outside: how long one that is pushed to a running test lives,
//! and what one that is asked for looks like.

use std::time::{Duration, Instant};

/// How long a pushed value stands for the current state of its source.
///
/// Three default control intervals: a source that pushes more slowly than the
/// controller runs is still seen on every tick, while one that has died is
/// noticed soon. After this the signal is absent, and the constraint that uses
/// it applies its own `stale_after_ticks` and `on_missing`.
pub const SIGNAL_LIFETIME: Duration = Duration::from_secs(9);

/// Longest answer of an endpoint with an external metric that is read.
pub const MAX_SIGNAL_BYTES: usize = 1024 * 1024;

/// Get the number `field` out of the answer of an endpoint with an external
/// metric: a JSON object, with a status that says that all is well. Whatever is
/// in an error message is not a measurement.
///
/// The errors do not repeat what the server said, as that can be long.
pub fn read_answer(status: u16, body: &[u8], field: &str) -> Result<f64, String> {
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
