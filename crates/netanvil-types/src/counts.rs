//! What workers, nodes and results add up.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::config::SignalAggregation;
use crate::request::{FastOpen, LatencyEvidence, Outcome};
use crate::text::printable;

/// Counters of what became of the requests of a test, or of a part of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    /// Requests with an outcome, whatever it was.
    pub requests: u64,
    /// Those that did not succeed.
    pub errors: u64,
    /// Part of `errors`: answered by the target, with an error.
    pub rejected: u64,
    /// Part of `errors`: there was no connection to the target.
    pub not_connected: u64,
    /// Part of `errors`: not answered in time.
    pub timeouts: u64,
    /// Part of `errors`: the load generator is the reason.
    pub client_errors: u64,
    /// Part of `errors`: they waited, or were sent, and got no answer. See
    /// [`LatencyEvidence::Unbounded`].
    pub unanswered: u64,
    /// Part of `client_errors`: the target was not involved.
    pub not_issued: u64,
    /// Requests that could not be generated. Not part of `requests`.
    pub generator_errors: u64,
    /// Requests not sent because too many were outstanding.
    pub in_flight_drops: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    /// Responses whose body did not have the MD5 that they claimed.
    pub md5_mismatches: u64,
    /// Requests missing in the event log because it could not be written fast
    /// enough, or at all.
    pub event_log_drops: u64,
    /// How long all `requests` together waited for a connection, whatever their
    /// outcome was.
    pub connection_wait_ns: u64,
    pub fast_open: FastOpenCounts,
}

/// Connections opened with TCP Fast Open on which a request was answered, by
/// what became of the data in their SYN. All 0 if it was not asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FastOpenCounts {
    /// The server took the data.
    pub accepted: u64,
    /// The SYN had no data: there was no cookie of the server.
    pub no_cookie: u64,
    /// The server ignored the data.
    pub ignored: u64,
    /// The SYN with the data got no answer.
    pub lost: u64,
}

impl FastOpenCounts {
    pub fn add(&mut self, outcome: FastOpen) {
        *match outcome {
            FastOpen::Accepted => &mut self.accepted,
            FastOpen::NoCookie => &mut self.no_cookie,
            FastOpen::Ignored => &mut self.ignored,
            FastOpen::Lost => &mut self.lost,
        } += 1;
    }

    pub fn connections(&self) -> u64 {
        self.accepted + self.no_cookie + self.ignored + self.lost
    }

    /// `None` if there are none, as in tests without Fast Open.
    pub fn any(self) -> Option<Self> {
        (self.connections() > 0).then_some(self)
    }

    /// For people, to follow the number of those that were accepted.
    pub fn describe(&self) -> String {
        let others: Vec<_> = [
            (self.no_cookie, "had no cookie"),
            (self.ignored, "ignored by the server"),
            (self.lost, "lost on the way"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, why)| format!("{count} {why}"))
        .collect();
        let accepted = format!("of {} connections", self.connections());
        match others.is_empty() {
            true => accepted,
            false => format!("{accepted} ({})", others.join(", ")),
        }
    }

    fn combine(self, other: Self, f: impl Fn(u64, u64) -> Option<u64>) -> Option<Self> {
        Some(Self {
            accepted: f(self.accepted, other.accepted)?,
            no_cookie: f(self.no_cookie, other.no_cookie)?,
            ignored: f(self.ignored, other.ignored)?,
            lost: f(self.lost, other.lost)?,
        })
    }
}

/// How many of `requests` say how often the target fails: all but the
/// `client_errors`, those that failed inside the client. The target may never have
/// got these, and a queue for connections can have any number of them. Counting
/// them would make the target look better the more it is overloaded.
pub(crate) fn without_client_errors(requests: u64, client_errors: u64) -> u64 {
    requests.saturating_sub(client_errors)
}

impl Counts {
    pub fn add_outcome(&mut self, outcome: Outcome) {
        self.requests += 1;
        self.errors += u64::from(outcome != Outcome::Success);
        match outcome {
            Outcome::Success | Outcome::Broken => {}
            Outcome::Rejected => self.rejected += 1,
            Outcome::NotConnected => self.not_connected += 1,
            Outcome::TimedOut => self.timeouts += 1,
            Outcome::GaveUp | Outcome::NotIssued => self.client_errors += 1,
        }
        match outcome.latency_evidence() {
            LatencyEvidence::Measured | LatencyEvidence::TurnedDown => {}
            LatencyEvidence::Unbounded => self.unanswered += 1,
            LatencyEvidence::None => self.not_issued += 1,
        }
    }

    /// Requests whose exchange with the target failed: errors of no other kind.
    pub fn broken(&self) -> u64 {
        // Without `..`, as another part of the errors has to be left out here.
        let Self {
            errors,
            rejected,
            not_connected,
            timeouts,
            client_errors,

            // Not one kind of errors, but parts of several.
            unanswered: _,
            not_issued: _,
            // Not errors.
            requests: _,
            generator_errors: _,
            in_flight_drops: _,
            bytes_sent: _,
            bytes_received: _,
            md5_mismatches: _,
            event_log_drops: _,
            connection_wait_ns: _,
            fast_open: _,
        } = *self;
        errors.saturating_sub(rejected + not_connected + timeouts + client_errors)
    }

    /// Fraction of the requests that failed, `None` without requests.
    pub fn error_rate(&self) -> Option<f64> {
        (self.requests > 0).then(|| self.errors as f64 / self.requests as f64)
    }

    /// Requests that did not fail inside the client. Failures that the target is to
    /// blame for are a fraction of these.
    pub fn requests_without_client_errors(&self) -> u64 {
        without_client_errors(self.requests, self.client_errors)
    }

    /// Whether more than 5% of the requests got no connection or socket, or lost
    /// it to another request.
    pub fn many_gave_up(&self) -> bool {
        let gave_up = self.client_errors.saturating_sub(self.not_issued);
        gave_up as f64 > 0.05 * self.requests as f64
    }

    /// How long a request waited for a connection on average, `None` without
    /// requests.
    pub fn connection_wait_mean_ns(&self) -> Option<u64> {
        self.connection_wait_ns.checked_div(self.requests)
    }

    fn combine(self, other: Self, f: impl Fn(u64, u64) -> Option<u64>) -> Option<Self> {
        Some(Self {
            requests: f(self.requests, other.requests)?,
            errors: f(self.errors, other.errors)?,
            rejected: f(self.rejected, other.rejected)?,
            not_connected: f(self.not_connected, other.not_connected)?,
            timeouts: f(self.timeouts, other.timeouts)?,
            client_errors: f(self.client_errors, other.client_errors)?,
            unanswered: f(self.unanswered, other.unanswered)?,
            not_issued: f(self.not_issued, other.not_issued)?,
            generator_errors: f(self.generator_errors, other.generator_errors)?,
            in_flight_drops: f(self.in_flight_drops, other.in_flight_drops)?,
            bytes_sent: f(self.bytes_sent, other.bytes_sent)?,
            bytes_received: f(self.bytes_received, other.bytes_received)?,
            md5_mismatches: f(self.md5_mismatches, other.md5_mismatches)?,
            event_log_drops: f(self.event_log_drops, other.event_log_drops)?,
            connection_wait_ns: f(self.connection_wait_ns, other.connection_wait_ns)?,
            fast_open: self.fast_open.combine(other.fast_open, &f)?,
        })
    }

    /// What was added since `earlier`. `None` if a counter is lower than then.
    pub fn since(self, earlier: Self) -> Option<Self> {
        self.combine(earlier, u64::checked_sub)
    }
}

impl std::ops::AddAssign for Counts {
    fn add_assign(&mut self, other: Self) {
        let sum = self.combine(other, |a, b| Some(a.saturating_add(b)));
        *self = sum.expect("saturates");
    }
}

/// Larger values of a signal, positive or negative, are ignored like those that are no
/// numbers: the sum of many would not be one.
pub const MAX_SIGNAL_VALUE: f64 = 1e280;

/// Values of a numeric response header. `T` is a time on a clock that all
/// sources share: an `Instant` within a process, seconds since the start of the
/// test between nodes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SignalValues<T> {
    pub sum: f64,
    pub count: u64,
    pub max: f64,
    /// The value received last, and when that was.
    pub last: f64,
    pub last_at: T,
}

impl<T: PartialOrd + Copy> SignalValues<T> {
    /// A single value.
    pub fn new(value: f64, at: T) -> Self {
        Self {
            sum: value,
            count: 1,
            max: value,
            last: value,
            last_at: at,
        }
    }

    /// Add other values. The order in which values are merged does not matter.
    pub fn merge(&mut self, other: &Self) {
        self.sum += other.sum;
        self.count += other.count;
        self.max = self.max.max(other.max);
        // Of two values at the same time, the larger one.
        if (other.last_at, other.last) > (self.last_at, self.last) {
            (self.last_at, self.last) = (other.last_at, other.last);
        }
    }

    pub fn aggregate(&self, how: SignalAggregation) -> f64 {
        match how {
            SignalAggregation::Mean => self.sum / self.count as f64,
            SignalAggregation::Max => self.max,
            SignalAggregation::Last => self.last,
        }
    }
}

/// How often each value of a response header occurred.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HeaderValues {
    pub values: BTreeMap<String, u64>,
    /// Responses with values that are not listed, because there were too many
    /// different ones.
    #[serde(default)]
    pub other: u64,
}

impl HeaderValues {
    /// The `n` most common values with their counts, fit for a terminal, and all
    /// others together if there are any.
    pub fn most_common(&self, n: usize) -> Vec<(String, u64)> {
        let mut all: Vec<_> = self.values.iter().collect();
        all.sort_by_key(|(_, count)| std::cmp::Reverse(**count));
        let rest = self.other + all.iter().skip(n).map(|(_, count)| **count).sum::<u64>();
        let mut shown = Vec::new();
        for (value, count) in all.into_iter().take(n) {
            // What a server sends must not control the terminal.
            shown.push((printable(value).into_owned(), *count));
        }
        if rest > 0 {
            shown.push(("(other values)".into(), rest));
        }
        shown
    }
}

/// Distributions of the tracked response headers, by header.
pub type HeaderCounts = BTreeMap<String, HeaderValues>;

/// How much memory the listed values of all headers of a node can take. The target chooses
/// them, and they are in each report and result.
pub const MAX_HEADER_VALUE_BYTES: usize = 256 * 1024;

/// About how much of [`MAX_HEADER_VALUE_BYTES`] this value of a header takes.
pub fn header_value_bytes(value: &str) -> usize {
    // With its count.
    value.len() + 32
}

/// Add the counts of `source` to `target`. Values for which there is no room in `target`
/// are counted, but not listed.
pub fn merge_header_counts(target: &mut HeaderCounts, source: &HeaderCounts) {
    let known = target.values().flat_map(|known| known.values.keys());
    let taken: usize = known.map(|value| header_value_bytes(value)).sum();
    let mut room = MAX_HEADER_VALUE_BYTES.saturating_sub(taken);
    for (header, more) in source {
        if !target.contains_key(header) {
            target.insert(header.clone(), HeaderValues::default());
        }
        let known = target.get_mut(header).expect("just inserted");
        known.other = known.other.saturating_add(more.other);
        for (value, count) in &more.values {
            let needed = header_value_bytes(value);
            match known.values.get_mut(value) {
                Some(sum) => *sum = sum.saturating_add(*count),
                None if needed <= room => {
                    room -= needed;
                    known.values.insert(value.clone(), *count);
                }
                None => known.other = known.other.saturating_add(*count),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_split_by_what_became_of_the_request() {
        let mut counts = Counts::default();
        assert_eq!(counts.error_rate(), None);
        for (outcome, n) in [
            (Outcome::Success, 5),
            (Outcome::Rejected, 1),
            (Outcome::NotConnected, 2),
            (Outcome::TimedOut, 3),
            (Outcome::GaveUp, 4),
            (Outcome::NotIssued, 6),
            (Outcome::Broken, 5),
        ] {
            (0..n).for_each(|_| counts.add_outcome(outcome));
        }
        assert_eq!((counts.requests, counts.errors), (26, 21));
        assert_eq!((counts.client_errors, counts.broken()), (10, 5));
        assert_eq!((counts.unanswered, counts.not_issued), (3 + 4 + 5, 6));
        assert_eq!(counts.error_rate(), Some(21.0 / 26.0));
    }

    #[test]
    fn counts_since_an_earlier_report() {
        let counts = |requests, errors| Counts {
            requests,
            errors,
            ..Default::default()
        };
        assert_eq!(counts(9, 3).since(counts(5, 3)), Some(counts(4, 0)));
        assert_eq!(counts(9, 2).since(counts(5, 3)), None);
        let mut sum = counts(1, 2);
        sum += counts(10, 20);
        assert_eq!(sum, counts(11, 22));
    }

    #[test]
    fn fast_open_is_counted_by_connection() {
        let mut counts = FastOpenCounts::default();
        assert_eq!(counts.any(), None);
        (0..3).for_each(|_| counts.add(FastOpen::Accepted));
        assert_eq!(counts.describe(), "of 3 connections");
        for outcome in [FastOpen::NoCookie, FastOpen::Lost, FastOpen::Lost] {
            counts.add(outcome);
        }
        let expected = "of 6 connections (1 had no cookie, 2 lost on the way)";
        assert_eq!(counts.any().unwrap().describe(), expected);

        let of = |fast_open| Counts {
            fast_open,
            ..Default::default()
        };
        let mut sum = of(counts);
        sum += of(counts);
        assert_eq!(sum.fast_open.connections(), 12);
        assert_eq!(sum.since(of(counts)), Some(of(counts)));
        assert_eq!(of(counts).since(sum), None);
    }

    /// Merges all parts in every rotation, forwards and backwards.
    fn orders<T: Clone + PartialEq + std::fmt::Debug>(parts: &[T], merge: impl Fn(&mut T, &T)) {
        let sum = |parts: Vec<&T>| {
            let mut sum = parts[0].clone();
            parts[1..].iter().for_each(|part| merge(&mut sum, part));
            sum
        };
        let expected = sum(parts.iter().collect());
        for i in 0..parts.len() {
            let mut order: Vec<&T> = parts[i..].iter().chain(&parts[..i]).collect();
            assert_eq!(sum(order.clone()), expected);
            order.reverse();
            assert_eq!(sum(order.clone()), expected);
        }
        // Another grouping.
        let mut tail = parts[1].clone();
        parts[2..].iter().for_each(|part| merge(&mut tail, part));
        let mut grouped = parts[0].clone();
        merge(&mut grouped, &tail);
        assert_eq!(grouped, expected);
    }

    #[test]
    fn the_order_of_merging_signals_does_not_matter() {
        let parts = [(3.0, 5), (-7.0, 9), (4.0, 1), (-9.0, 9)];
        let parts = parts.map(|(value, at)| SignalValues::new(value, at));
        orders(&parts, SignalValues::merge);
        let mut all = parts[0];
        parts[1..].iter().for_each(|part| all.merge(part));
        assert_eq!((all.max, all.last, all.count), (4.0, -7.0, 4));
        assert_eq!(all.aggregate(SignalAggregation::Mean), -2.25);
    }

    #[test]
    fn negative_signals_have_a_negative_maximum() {
        let mut values = SignalValues::new(-5.0, 1);
        values.merge(&SignalValues::new(-3.0, 2));
        assert_eq!(values.aggregate(SignalAggregation::Max), -3.0);
    }

    #[test]
    fn the_most_common_header_values() {
        let values = [("a", 1), ("b\x1b[2J", 5), ("c", 3)];
        let values = HeaderValues {
            values: values.map(|(v, n)| (v.to_string(), n)).into(),
            other: 7,
        };
        let shown = values.most_common(2);
        let shown: Vec<_> = shown.iter().map(|(v, n)| (v.as_str(), *n)).collect();
        assert_eq!(shown, [("b\\u{1b}[2J", 5), ("c", 3), ("(other values)", 8)]);
        assert_eq!(values.most_common(3).len(), 4);
    }

    #[test]
    fn the_order_of_merging_headers_does_not_matter() {
        let one = |header: &str, value: &str, count, other| {
            let values = [(value.to_string(), count)].into();
            HeaderCounts::from([(header.to_string(), HeaderValues { values, other })])
        };
        orders(
            &[
                one("a", "x", 1, 0),
                one("a", "y", 2, 5),
                one("b", "x", 3, 0),
                one("a", "x", 4, 1),
            ],
            merge_header_counts,
        );
    }
}
