//! Lifetime of signals that an external system pushes to a running test.

use std::time::{Duration, Instant};

/// How long a pushed value stands for the current state of its source.
///
/// Three default control intervals: a source that pushes more slowly than the
/// controller runs is still seen on every tick, while one that has died is
/// noticed soon. After this the signal is absent, and the constraint that uses
/// it applies its own `stale_after_ticks` and `on_missing`.
pub const SIGNAL_LIFETIME: Duration = Duration::from_secs(9);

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
    fn slow_reader_sees_each_push_once() {
        let t0 = Instant::now();
        let mut store = SignalStore::default();
        store.push("load".into(), 80.0, t0);
        assert_eq!(store.current(t0 + Duration::from_secs(30)).len(), 1);
        assert!(store.current(t0 + Duration::from_secs(31)).is_empty());
    }
}
