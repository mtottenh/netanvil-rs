//! Why requests failed.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::counts::Counts;
use crate::request::Outcome;
use crate::text::printable;

/// How a line of a log begins that repeats the message of a failed request. Whatever comes
/// after it can quote what was sent, so not everybody who watches a test may read it.
pub const REQUEST_FAILED: &str = "a request failed: ";

/// The kinds of errors that are counted, with the names that results and metrics give
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum FailureKind {
    /// The target answered with an error.
    Rejected,
    /// There was no connection to the target.
    NotConnected,
    /// There was no answer in time.
    TimedOut,
    /// The exchange with the target failed.
    Broken,
    /// The load generator could not issue the request, or not wait for the answer.
    ClientError,
    /// The request could not be generated. It is not one of the errors.
    GeneratorError,
}

impl FailureKind {
    /// Those that make up all errors.
    pub const OF_ERRORS: [Self; 5] = [
        Self::Rejected,
        Self::NotConnected,
        Self::TimedOut,
        Self::Broken,
        Self::ClientError,
    ];

    /// `None` for a request that did not fail.
    pub fn of(outcome: Outcome) -> Option<Self> {
        Some(match outcome {
            Outcome::Success => return None,
            Outcome::Rejected => Self::Rejected,
            Outcome::NotConnected => Self::NotConnected,
            Outcome::TimedOut => Self::TimedOut,
            Outcome::Broken => Self::Broken,
            Outcome::GaveUp | Outcome::NotIssued => Self::ClientError,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Rejected => "rejected",
            Self::NotConnected => "not_connected",
            Self::TimedOut => "timed_out",
            Self::Broken => "broken",
            Self::ClientError => "client_error",
            Self::GeneratorError => "generator_error",
        }
    }

    /// For people, after a number of requests.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Rejected => "answered with an error",
            Self::NotConnected => "no connection",
            Self::TimedOut => "timed out",
            Self::Broken => "exchange failed",
            Self::ClientError => "client-side failure",
            Self::GeneratorError => "not generated",
        }
    }

    pub fn count(self, counts: &Counts) -> u64 {
        match self {
            Self::Rejected => counts.rejected,
            Self::NotConnected => counts.not_connected,
            Self::TimedOut => counts.timeouts,
            Self::Broken => counts.broken(),
            Self::ClientError => counts.client_errors,
            Self::GeneratorError => counts.generator_errors,
        }
    }
}

/// Longer messages are cut off.
pub const MAX_MESSAGE_CHARS: usize = 200;

/// The first error of a kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FirstError {
    pub outcome: FailureKind,
    /// For people to read. At most 200 characters, and none that control a terminal.
    pub message: String,
}

/// The first message of each kind of error, for people to find out what is wrong.
///
/// `T` is a time on a clock that all sources share, as with
/// [`SignalValues`](crate::SignalValues).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FirstErrors<T>(BTreeMap<FailureKind, (T, String)>);

impl<T> Default for FirstErrors<T> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<T: PartialOrd + Copy> FirstErrors<T> {
    /// Whether nothing of this kind has occurred, so that somebody has to [`add`](Self::add)
    /// it.
    pub fn lacks(&self, kind: FailureKind) -> bool {
        !self.0.contains_key(&kind)
    }

    /// `message` can be anybody's.
    pub fn add(&mut self, kind: FailureKind, at: T, message: &str) {
        self.keep_first(kind, at, &bounded(message));
    }

    /// Add those of others. The order in which they are merged does not matter.
    pub fn merge(&mut self, other: &Self) {
        for (kind, (at, message)) in &other.0 {
            self.keep_first(*kind, *at, message);
        }
    }

    fn keep_first(&mut self, kind: FailureKind, at: T, message: &str) {
        let known = self.0.get(&kind);
        // Of two at the same time, always the same one.
        let is_first = known.is_none_or(|(then, known)| (&at, message) < (then, known));
        if is_first {
            self.0.insert(kind, (at, message.into()));
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (FailureKind, T, &str)> {
        let all = self.0.iter();
        all.map(|(kind, (at, message))| (*kind, *at, message.as_str()))
    }

    /// Bring messages of somebody else into the form that [`add`](Self::add) gives them.
    /// Returns whether one was longer, or had something else in it.
    pub fn shorten(&mut self) -> bool {
        let mut has_changed = false;
        for (_, message) in self.0.values_mut() {
            let short = bounded(message);
            if short != *message {
                *message = short;
                has_changed = true;
            }
        }
        has_changed
    }

    /// The same on another clock.
    pub fn at<U>(&self, time: impl Fn(T) -> U) -> FirstErrors<U> {
        let all = self.iter();
        FirstErrors(
            all.map(|(kind, at, message)| (kind, (time(at), message.into())))
                .collect(),
        )
    }

    /// As results show them.
    pub fn list(&self) -> Vec<FirstError> {
        let message = |(outcome, _, message)| FirstError {
            outcome,
            message: bounded(message),
        };
        self.iter().map(message).collect()
    }
}

fn bounded(message: &str) -> String {
    let mut chars = message.chars();
    let mut start: String = chars.by_ref().take(MAX_MESSAGE_CHARS).collect();
    let mut is_cut = chars.next().is_some();
    let shown = printable(&start).into_owned();
    if shown.len() != start.len() {
        // What replaces a character is longer.
        is_cut |= shown.chars().count() > MAX_MESSAGE_CHARS;
        start = shown.chars().take(MAX_MESSAGE_CHARS).collect();
    }
    if is_cut {
        start.truncate(start.char_indices().next_back().map_or(0, |(last, _)| last));
        start.push('…');
    }
    start
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_is_of_exactly_one_kind() {
        let mut counts = Counts::default();
        for (n, outcome) in [
            Outcome::Success,
            Outcome::Rejected,
            Outcome::NotConnected,
            Outcome::TimedOut,
            Outcome::Broken,
            Outcome::GaveUp,
            Outcome::NotIssued,
        ]
        .into_iter()
        .enumerate()
        {
            (0..1 << n).for_each(|_| counts.add_outcome(outcome));
            let kind = FailureKind::of(outcome);
            assert_eq!(kind.is_none(), outcome == Outcome::Success);
            assert!(kind.is_none_or(|kind| kind.count(&counts) >= 1 << n));
        }
        let kinds = FailureKind::OF_ERRORS.map(|kind| kind.count(&counts));
        assert_eq!(kinds, [2, 4, 8, 16, 32 + 64]);
        assert_eq!(kinds.iter().sum::<u64>(), counts.errors);
    }

    #[test]
    fn the_names_are_those_of_the_json() {
        for kind in FailureKind::OF_ERRORS
            .into_iter()
            .chain([FailureKind::GeneratorError])
        {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.name());
        }
    }

    #[test]
    fn the_first_message_stays_whatever_the_order() {
        let one = |kind, at, message: &str| {
            let mut errors = FirstErrors::default();
            errors.add(kind, at, message);
            errors
        };
        let parts = [
            one(FailureKind::Broken, 5, "late"),
            one(FailureKind::Broken, 3, "first"),
            one(FailureKind::Broken, 3, "second"),
            one(FailureKind::TimedOut, 9, "slow"),
        ];
        for order in [[0, 1, 2, 3], [3, 2, 1, 0], [2, 0, 3, 1]] {
            let mut sum = FirstErrors::default();
            order.iter().for_each(|&i| sum.merge(&parts[i]));
            let all: Vec<_> = sum.iter().collect();
            let expected = [
                (FailureKind::TimedOut, 9, "slow"),
                (FailureKind::Broken, 3, "first"),
            ];
            assert_eq!(all, expected);
            assert!(sum.lacks(FailureKind::Rejected) && !sum.lacks(FailureKind::Broken));
        }
    }

    #[test]
    fn messages_are_short_and_harmless() {
        let shown = |message: &str| {
            let mut errors = FirstErrors::default();
            errors.add(FailureKind::Broken, 1, message);
            errors.list().remove(0).message
        };
        assert_eq!(shown("a\x1b[2J\nb"), "a\\u{1b}[2J\\nb");
        assert_eq!(shown(&"ä".repeat(200)), "ä".repeat(200));
        assert_eq!(shown(&"ä".repeat(201)), "ä".repeat(199) + "…");
        let many = shown(&"\n".repeat(150));
        assert_eq!(many.chars().count(), 200);
        assert!(many.ends_with('…'));
        // Another node may not have done this.
        let sent = serde_json::json!({ "broken": [1, "\u{1b}".repeat(500)] });
        let errors: FirstErrors<u64> = serde_json::from_value(sent).unwrap();
        assert!(errors.list()[0].message.chars().count() <= 200);
        assert!(!errors.list()[0].message.contains('\x1b'));
    }
}
