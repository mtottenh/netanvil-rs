//! Rate-to-instants conversion shared by all schedulers.

use std::time::{Duration, Instant};

use netanvil_types::NextRequest;

/// An event further away than this never happens in any real test. Keeps
/// `Instant` arithmetic far away from overflow.
const MAX_INTERVAL: Duration = Duration::from_secs(365 * 24 * 3600);

/// Shortest interval between two events, in nanoseconds. Guarantees that the
/// schedule always advances, however large the requested rate.
const MIN_INTERVAL: f64 = 1.0;
const NANOS_PER_SEC: f64 = 1e9;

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
    /// The rate is zero, or too low for the event to ever happen. Remembers how
    /// far away the next event was, in units of the mean interval, so that
    /// resuming continues where the pause began.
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
    /// How much later than the pending `Instant` its event is exactly, in
    /// nanoseconds. Without this, 3 events per second would be 333333333 ns
    /// apart, and the 31st would still belong to the first 10 seconds.
    rounded_off: f64,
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
        let mut pacer = Self {
            gaps,
            rate,
            pending: Pending::Paused { gap: first_gap },
            rounded_off: 0.0,
            start_time,
            end_time: duration.and_then(|d| start_time.checked_add(d)),
        };
        pacer.set_next(start_time, first_gap);
        pacer
    }

    /// The next event is `gap` mean intervals after `from` and what was rounded
    /// off there.
    fn set_next(&mut self, from: Instant, gap: f64) {
        self.pending = match interval(gap, self.rate, self.rounded_off) {
            Some((interval, rounded_off)) => {
                self.rounded_off = rounded_off;
                Pending::At(from + interval)
            }
            None => {
                self.rounded_off = 0.0;
                Pending::Paused { gap }
            }
        };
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
        self.set_next(t, gap);
        Some(t)
    }

    /// Skip everything due before `now`, assuming evenly spaced events. For
    /// random gaps the number is therefore the expected one.
    pub fn skip_overdue(&mut self, now: Instant) -> u64 {
        let limit = self.end_time.map_or(now, |end| now.min(end));
        let Pending::At(first) = self.pending else {
            return 0;
        };
        if first >= limit {
            return 0;
        }
        let rate = self.rate.min(NANOS_PER_SEC / MIN_INTERVAL);
        // An event right at the limit is not overdue, whatever the rounding.
        let intervals = (limit - first).as_secs_f64() * rate;
        let skipped = (intervals - 1e-6).ceil().max(1.0);
        let (interval, rounded_off) =
            interval(skipped, rate, self.rounded_off).unwrap_or((MAX_INTERVAL, 0.0));
        self.rounded_off = rounded_off;
        self.pending = Pending::At((first + interval).max(limit));
        skipped as u64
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
            Pending::At(t) => {
                let wait = t.saturating_duration_since(now).as_secs_f64();
                (wait + self.rounded_off / NANOS_PER_SEC) * self.rate
            }
            Pending::Paused { gap } => gap,
        };
        self.rate = rps;
        self.rounded_off = 0.0;
        self.set_next(now, gap);
    }
}

/// How long `gap` lasts after an event that was rounded by `rounded_off`
/// nanoseconds, and how much this one is. `None` if that is longer than any test.
fn interval(gap: f64, rate: f64, rounded_off: f64) -> Option<(Duration, f64)> {
    if rate <= 0.0 {
        return None;
    }
    if gap <= 0.0 {
        return Some((Duration::ZERO, rounded_off));
    }
    let exact = gap / rate * NANOS_PER_SEC + rounded_off;
    if exact > MAX_INTERVAL.as_nanos() as f64 {
        return None;
    }
    let nanos = exact.round().max(MIN_INTERVAL);
    // Nothing is made up for if the rate is higher than that.
    let rounded_off = (exact - nanos).max(-0.5);
    Some((Duration::from_nanos(nanos as u64), rounded_off))
}
