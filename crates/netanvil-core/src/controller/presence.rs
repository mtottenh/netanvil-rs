//! Whether a signal that comes from outside is still there.

use std::time::{Duration, Instant};

use netanvil_types::{ExternalMetricRef, MissingSignalBehavior, POLICY_TICK};

/// Keeps track of when an external signal has a value.
pub struct Presence {
    /// When the last value came, or when the wait for it began.
    since: Instant,
    /// `since` is about a value.
    seen: bool,
    /// Times between the latest values. A signal that comes rarely is not lost
    /// just because it is not there yet. The median ignores a single outage.
    spacings: [Duration; 3],
    /// The signal is gone since then.
    lost: Option<Instant>,
    /// Total time without it, not including the present outage.
    missed: Duration,
    ever_seen: bool,
    now: Instant,
}

impl Presence {
    pub fn new(now: Instant) -> Self {
        Self {
            since: now,
            seen: false,
            spacings: [Duration::ZERO; 3],
            lost: None,
            missed: Duration::ZERO,
            ever_seen: false,
            now,
        }
    }

    /// Nobody has looked for a while.
    pub fn restart(&mut self, now: Instant) {
        self.end_outage(now);
        self.since = now;
        self.seen = false;
    }

    /// How far apart the values usually are.
    pub fn spacing(&self) -> Duration {
        median_of(self.spacings)
    }

    fn end_outage(&mut self, now: Instant) {
        if let Some(lost) = self.lost.take() {
            self.missed += now.saturating_duration_since(lost);
        }
    }

    /// There is a value.
    pub fn found(&mut self, signal: &ExternalMetricRef, now: Instant) {
        self.now = now;
        if self.lost.is_some() {
            tracing::info!(signal = signal.name, "the signal is back");
        }
        self.end_outage(now);
        if self.seen {
            self.spacings.rotate_left(1);
            self.spacings[2] = now.saturating_duration_since(self.since);
        }
        (self.since, self.seen, self.ever_seen) = (now, true, true);
    }

    /// There is none. Returns whether the signal has to be given up.
    pub fn is_lost(&mut self, signal: &ExternalMetricRef, now: Instant) -> bool {
        self.now = now;
        let patience = POLICY_TICK.max(self.spacing()) * signal.stale_after_ticks;
        let missing = now.saturating_duration_since(self.since);
        if self.lost.is_none() && missing > patience {
            self.lost = Some(self.since);
            tracing::warn!(
                signal = signal.name,
                missing_secs = missing.as_secs_f64(),
                "a signal that the rate depends on is missing; {}",
                consequence(signal.on_missing)
            );
        }
        self.lost.is_some()
    }

    /// What the user has to know at the end.
    pub fn warning(&self, signal: &ExternalMetricRef) -> Option<String> {
        let present = self.lost.map_or(Duration::ZERO, |lost| {
            self.now.saturating_duration_since(lost)
        });
        let missed = self.missed + present;
        if missed.is_zero() {
            return None;
        }
        let when = match self.ever_seen {
            true => format!("was missing for {:.0} s", missed.as_secs_f64()),
            false => "was never received".into(),
        };
        Some(format!(
            "the signal '{}' {when}; {}",
            signal.name,
            consequence(signal.on_missing)
        ))
    }
}

fn consequence(behavior: MissingSignalBehavior) -> &'static str {
    match behavior {
        MissingSignalBehavior::Ignore => "without it, the rate does not depend on it",
        MissingSignalBehavior::Hold => "without it, the rate does not grow",
        MissingSignalBehavior::Backoff => "without it, the rate is reduced",
    }
}

fn median_of(mut spacings: [Duration; 3]) -> Duration {
    spacings.sort();
    spacings[1]
}
