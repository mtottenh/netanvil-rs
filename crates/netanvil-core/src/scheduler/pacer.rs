//! Rate-to-instants conversion shared by all schedulers.

use std::time::{Duration, Instant};

use netanvil_types::NextRequest;

/// Longest interval a tiny positive rate can produce. Keeps `Instant`
/// arithmetic far away from overflow while being "never" for any real test.
const MAX_INTERVAL: Duration = Duration::from_secs(365 * 24 * 3600);

/// Shortest interval between two events. Guarantees that the schedule always
/// advances, however large the requested rate.
const MIN_INTERVAL: Duration = Duration::from_nanos(1);

/// Whether `rps` is usable as a request rate. Zero is valid and means paused.
pub fn is_valid_rate(rps: f64) -> bool {
    rps.is_finite() && rps >= 0.0
}

/// Produces the gaps between consecutive events in units of the mean interval,
/// so a gap of 1.0 lasts exactly `1 / rate` seconds.
pub(super) trait GapSource: Send {
    fn next_gap(&mut self) -> f64;
}

enum Pending {
    At(Instant),
    /// Rate is zero. Remembers how far away the next event was, in units of
    /// the mean interval, so that resuming continues where the pause began.
    Paused {
        gap: f64,
    },
}

/// Turns a stream of unit gaps into intended send times at a changeable rate.
///
/// A rate change rescales only the *remaining* wait, so the number of events
/// follows the integral of the rate over time: no burst after an increase and
/// no waiting out the old, slower interval. For exponential gaps this is exact,
/// since a rescaled exponential residual is again exponential at the new rate.
pub(super) struct Pacer<G> {
    gaps: G,
    rate: f64,
    pending: Pending,
    start_time: Instant,
    end_time: Option<Instant>,
}

impl<G: GapSource> Pacer<G> {
    /// `first_gap` is the distance from `start_time` to the first event.
    pub fn new(
        rps: f64,
        start_time: Instant,
        duration: Option<Duration>,
        first_gap: f64,
        gaps: G,
    ) -> Self {
        let rate = if is_valid_rate(rps) {
            rps
        } else {
            tracing::warn!(rps, "invalid initial request rate, starting paused");
            0.0
        };
        let pending = if rate > 0.0 {
            Pending::At(start_time + interval(first_gap, rate))
        } else {
            Pending::Paused { gap: first_gap }
        };
        Self {
            gaps,
            rate,
            pending,
            start_time,
            end_time: duration.and_then(|d| start_time.checked_add(d)),
        }
    }

    pub fn peek(&self) -> NextRequest {
        match self.pending {
            Pending::At(t) if self.end_time.map_or(true, |end| t < end) => NextRequest::At(t),
            _ => NextRequest::IdleUntil(self.end_time),
        }
    }

    pub fn advance(&mut self) -> Option<Instant> {
        let NextRequest::At(t) = self.peek() else {
            return None;
        };
        let gap = self.gaps.next_gap();
        self.pending = Pending::At(t + interval(gap, self.rate));
        Some(t)
    }

    pub fn update_rate(&mut self, rps: f64, now: Instant) {
        if !is_valid_rate(rps) {
            tracing::warn!(rps, current = self.rate, "ignoring invalid request rate");
            return;
        }
        if rps == self.rate {
            return;
        }
        // Time before the start of the schedule is a fixed lead, not a gap.
        let now = now.max(self.start_time);
        let gap = match self.pending {
            // Overdue events keep their intended time: the delay is real and
            // must show up in the measurements.
            Pending::At(t) if t <= now && rps > 0.0 => {
                self.rate = rps;
                return;
            }
            Pending::At(t) => t.saturating_duration_since(now).as_secs_f64() * self.rate,
            Pending::Paused { gap } => gap,
        };
        self.rate = rps;
        self.pending = if rps > 0.0 {
            Pending::At(now + interval(gap, rps))
        } else {
            Pending::Paused { gap }
        };
    }
}

fn interval(gap: f64, rate: f64) -> Duration {
    if gap <= 0.0 {
        return Duration::ZERO;
    }
    // Fails only for values too large for a Duration, hence the fallback.
    Duration::try_from_secs_f64(gap / rate)
        .unwrap_or(MAX_INTERVAL)
        .clamp(MIN_INTERVAL, MAX_INTERVAL)
}
