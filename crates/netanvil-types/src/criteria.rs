//! Pass or fail: what the final result of a test is judged by.

use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::counts::Counts;
use crate::kinds;
use crate::parse::ParseError;
use crate::rank::Waited;

/// A condition on the result of a test, such as `latency-p99 < 200`.
///
/// Does not influence the test. In JSON it is the same text as on the command
/// line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Criterion {
    pub metric: ResultMetric,
    pub comparison: Comparison,
    pub limit: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
}

impl Comparison {
    /// Those of two characters first, as they begin with the others.
    const ALL: [(&'static str, Self); 4] = [
        ("<=", Self::LessOrEqual),
        (">=", Self::GreaterOrEqual),
        ("<", Self::Less),
        (">", Self::Greater),
    ];

    fn holds(self, value: f64, limit: f64) -> bool {
        match self {
            Self::Less => value < limit,
            Self::LessOrEqual => value <= limit,
            Self::Greater => value > limit,
            Self::GreaterOrEqual => value >= limit,
        }
    }
}

/// Something that a result contains.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ResultMetric {
    /// Percentile of the response time in milliseconds.
    Latency(f64),
    /// Percentile of the time without the wait inside the client.
    ServiceTime(f64),
    Counted(Counted),
}

kinds! {
    /// The metrics that have a fixed name.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Counted {
        /// Percent of the requests that were due and not dropped: see
        /// `FailedRequests`.
        ErrorRate,
        /// Completed requests per second.
        Rps,
        Requests,
        SuccessfulRequests,
        /// Every kind of failure, including requests that were abandoned or could
        /// not be generated.
        FailedRequests,
        Timeouts,
        /// Not sent because too many requests were in flight.
        DroppedRequests,
        /// Without an outcome at the end of the test.
        AbandonedRequests,
        GeneratorErrors,
        /// Mbps.
        ThroughputSend,
        ThroughputRecv,
    }
}

impl Counted {
    pub fn name(self) -> &'static str {
        match self {
            Self::ErrorRate => "error-rate",
            Self::Rps => "rps",
            Self::Requests => "requests",
            Self::SuccessfulRequests => "successful-requests",
            Self::FailedRequests => "failed-requests",
            Self::Timeouts => "timeouts",
            Self::DroppedRequests => "dropped-requests",
            Self::AbandonedRequests => "abandoned-requests",
            Self::GeneratorErrors => "generator-errors",
            Self::ThroughputSend => "throughput-send",
            Self::ThroughputRecv => "throughput-recv",
        }
    }
}

impl std::fmt::Display for ResultMetric {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Latency(p) => write!(f, "latency-p{p}"),
            Self::ServiceTime(p) => write!(f, "service-time-p{p}"),
            Self::Counted(counted) => f.write_str(counted.name()),
        }
    }
}

impl FromStr for ResultMetric {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, ParseError> {
        if let Some(counted) = Counted::ALL.iter().find(|c| c.name() == s) {
            return Ok(Self::Counted(*counted));
        }
        let percentile = |prefix: &str| {
            let p = s.strip_prefix(prefix)?.parse::<f64>().ok()?;
            (p > 0.0 && p <= 100.0).then_some(p)
        };
        if let Some(p) = percentile("latency-p") {
            return Ok(Self::Latency(p));
        }
        if let Some(p) = percentile("service-time-p") {
            return Ok(Self::ServiceTime(p));
        }
        let names: Vec<_> = Counted::ALL.iter().map(|c| c.name()).collect();
        Err(ParseError(format!(
            "unknown metric '{s}' (use {}, latency-pN or service-time-pN with a percentile N \
             such as 99 or 99.9)",
            names.join(", ")
        )))
    }
}

impl std::fmt::Display for Criterion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sign = Comparison::ALL.iter().find(|(_, c)| *c == self.comparison);
        let sign = sign.expect("all have a sign").0;
        write!(f, "{} {sign} {}", self.metric, self.limit)
    }
}

impl FromStr for Criterion {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, ParseError> {
        let split = Comparison::ALL
            .iter()
            .find_map(|(sign, c)| Some((s.split_once(sign)?, *c)));
        let Some(((metric, limit), comparison)) = split else {
            return Err(ParseError(format!(
                "invalid criterion '{s}': expected METRIC < NUMBER, or with <=, > or >=, for \
                 example 'latency-p99 < 200'"
            )));
        };
        let limit = limit.trim();
        let number = limit.parse::<f64>().ok().filter(|v| v.is_finite());
        Ok(Self {
            metric: metric.trim().parse()?,
            comparison,
            limit: number.ok_or_else(|| {
                ParseError(format!(
                    "invalid criterion '{s}': '{limit}' is not a number. Latency is in \
                     milliseconds and error-rate in percent, both without a unit"
                ))
            })?,
        })
    }
}

impl TryFrom<String> for Criterion {
    type Error = ParseError;
    fn try_from(s: String) -> Result<Self, ParseError> {
        s.parse()
    }
}

impl From<Criterion> for String {
    fn from(criterion: Criterion) -> Self {
        criterion.to_string()
    }
}

/// The result of a test, as far as it can be judged.
pub struct Measured<'a> {
    pub duration: Duration,
    pub counts: Counts,
    /// Requests without an outcome when the test ended. Not part of `counts`.
    pub abandoned_requests: u64,
    /// Requests not sent because a worker was behind. Not part of `counts`.
    pub backpressure_drops: u64,
    /// Quantile (0 to 1) of the response time in nanoseconds, if there is any.
    pub response_time: &'a dyn Fn(f64) -> Option<u64>,
    pub service_time: &'a dyn Fn(f64) -> Option<u64>,
    /// Whether this is the result of the whole test that was asked for. Good
    /// values of another one prove nothing.
    pub is_complete: bool,
    /// What went wrong with the control of the rate. Becomes part of the notes.
    pub rate_warnings: &'a [String],
}

/// Why there is no value to compare.
enum Missing {
    /// Nothing to calculate it from.
    NotMeasured,
    /// So many requests got no answer that the percentile lies among them.
    Unanswered {
        waited: Waited,
        /// Part of the unanswered.
        not_sent: u64,
    },
    /// The latency of the few that succeeded is not that of the target.
    MostFailed { count: u64, due: u64 },
}

/// What a metric is, and what is behind it.
struct Value {
    value: f64,
    /// Requests without an answer that count as slower.
    unanswered: Option<u64>,
}

impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotMeasured => f.write_str("nothing was measured"),
            Self::Unanswered { waited, not_sent } => {
                let Waited {
                    answered,
                    unanswered,
                } = waited;
                write!(
                    f,
                    "{answered} requests were successful and {unanswered} got no answer"
                )?;
                if *not_sent > 0 {
                    write!(
                        f,
                        " ({not_sent} of them were not sent at the in-flight limit)"
                    )?;
                }
                f.write_str(", which counts as slower than any limit")
            }
            Self::MostFailed { count, due } => write!(
                f,
                "{count} of {due} requests failed, and no limit is met if that is more than half"
            ),
        }
    }
}

impl Measured<'_> {
    /// Requests that were due and did not succeed. One that was never sent, for
    /// whatever reason, failed as much as any other.
    fn failures(&self) -> Failures {
        Failures {
            errors: self.counts.errors,
            abandoned: self.abandoned_requests,
            in_flight_drops: self.counts.in_flight_drops,
            backpressure_drops: self.backpressure_drops,
            generator_errors: self.counts.generator_errors,
        }
    }

    /// A percentile in milliseconds. Fails if it is a request without an answer,
    /// or if most requests failed.
    ///
    /// The rule is that of the rate controllers, see [`Waited`]: unanswered
    /// requests are slower than those that were measured. Those that were turned
    /// down only matter if more than half of all failed, and those that were not
    /// issued do not count. That the load generator was behind says nothing about
    /// the target.
    fn percentile(
        &self,
        percentile: f64,
        of_answered: &dyn Fn(f64) -> Option<u64>,
    ) -> Result<Value, Missing> {
        let counts = &self.counts;
        let waited = Waited::new(counts, self.abandoned_requests);
        let without_outcome = self.abandoned_requests + counts.in_flight_drops;
        let due = counts.requests.saturating_sub(counts.not_issued) + without_outcome;
        let failed = counts.errors.saturating_sub(counts.not_issued) + without_outcome;
        let most_failed = Missing::MostFailed { count: failed, due };
        let have_most_failed = failed > due / 2;
        let Some(quantile) = waited.quantile_of_answered(percentile / 100.0) else {
            // Say what is behind most of the failures.
            if have_most_failed && waited.unanswered < failed - waited.unanswered {
                return Err(most_failed);
            }
            return Err(Missing::Unanswered {
                waited,
                not_sent: counts.in_flight_drops,
            });
        };
        if have_most_failed {
            return Err(most_failed);
        }
        let ns = of_answered(quantile).ok_or(Missing::NotMeasured)?;
        Ok(Value {
            value: ns as f64 / 1e6,
            unanswered: (waited.unanswered > 0).then_some(waited.unanswered),
        })
    }

    fn get(&self, metric: ResultMetric) -> Result<Value, Missing> {
        match metric {
            ResultMetric::Latency(p) => self.percentile(p, self.response_time),
            ResultMetric::ServiceTime(p) => self.percentile(p, self.service_time),
            ResultMetric::Counted(counted) => Ok(Value {
                value: self.counted(counted)?,
                unanswered: None,
            }),
        }
    }

    fn counted(&self, counted: Counted) -> Result<f64, Missing> {
        let secs = self.duration.as_secs_f64();
        let per_second = |n: f64| match secs > 0.0 {
            true => Ok(n / secs),
            false => Err(Missing::NotMeasured),
        };
        let counts = &self.counts;
        let successful = counts.requests.saturating_sub(counts.errors);
        let failed = self.failures().total();
        Ok(match counted {
            Counted::ErrorRate => {
                let due = successful + failed;
                if due == 0 {
                    return Err(Missing::NotMeasured);
                }
                // In this order, 1 of 100 is exactly 1.
                failed as f64 * 100.0 / due as f64
            }
            Counted::Rps => return per_second(counts.requests as f64),
            Counted::Requests => counts.requests as f64,
            Counted::SuccessfulRequests => successful as f64,
            Counted::FailedRequests => failed as f64,
            Counted::Timeouts => counts.timeouts as f64,
            Counted::DroppedRequests => counts.in_flight_drops as f64,
            Counted::AbandonedRequests => self.abandoned_requests as f64,
            Counted::GeneratorErrors => counts.generator_errors as f64,
            Counted::ThroughputSend => return per_second(counts.bytes_sent as f64 * 8.0 / 1e6),
            Counted::ThroughputRecv => return per_second(counts.bytes_received as f64 * 8.0 / 1e6),
        })
    }
}

/// Requests that count as failed for a verdict, by what became of them. More
/// than the errors of the result, which are about requests with an outcome.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Failures {
    pub errors: u64,
    /// Had no outcome at the end of the test.
    pub abandoned: u64,
    /// Not sent, because as many others as the in-flight limit allows had no
    /// outcome yet.
    pub in_flight_drops: u64,
    /// Not sent, because the load generator was behind.
    pub backpressure_drops: u64,
    /// Not sent, because they could not be generated.
    pub generator_errors: u64,
}

impl Failures {
    fn total(&self) -> u64 {
        let not_sent = self.in_flight_drops + self.backpressure_drops + self.generator_errors;
        self.errors + self.abandoned + not_sent
    }

    /// What the user has to know to make sense of a verdict.
    fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if self.total() > self.errors {
            notes.push(format!(
                "error-rate and failed-requests are about all requests that were due; the error \
                 rate of the result (error_ratio) is only about those with an outcome, so it leaves \
                 out {} failed requests",
                self.total() - self.errors
            ));
        }
        let mut add = |count: u64, what: &str| {
            if count > 0 {
                notes.push(format!("{count} requests {what}"));
            }
        };
        add(
            self.abandoned,
            "had no answer when the test ended; they count as failed and as slower than any limit",
        );
        add(
            self.in_flight_drops,
            "were not sent because the in-flight limit was reached: as many others as it allows \
             had no answer yet; they count as failed and as slower than any limit; if the target \
             does answer and is just slow for this rate, raise --max-in-flight or lower the rate",
        );
        add(
            self.backpressure_drops,
            "were not sent because the load generator was too slow; they count as failed, but not \
             as slow, as this is not due to the target; the saturation of the client says what helps",
        );
        add(
            self.generator_errors,
            "were not sent because they could not be generated; they count as failed, but not as \
             slow",
        );
        notes
    }
}

/// Whether a test has passed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Verdict {
    /// Whether the test was completed and all criteria are met.
    pub passed: bool,
    pub criteria: Vec<Judgement>,
    /// What the failed requests consist of.
    #[serde(default)]
    pub failures: Failures,
    /// Explanations for people.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// What came of one criterion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Judgement {
    #[cfg_attr(feature = "openapi", schema(value_type = String))]
    pub criterion: Criterion,
    /// The measured value. Without one, the criterion is not met.
    pub actual: Option<f64>,
    pub met: bool,
    /// How many requests without an answer count as slower than those that were
    /// measured. With them, a percentile is higher than the one of the successful
    /// requests, which is what the result shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unanswered: Option<u64>,
    /// Why there is no value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl std::fmt::Display for Judgement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: ", self.criterion)?;
        match (self.actual, &self.reason) {
            // Whole numbers are counts.
            (Some(v), _) if v.fract() == 0.0 => write!(f, "{v}"),
            (Some(v), _) => write!(f, "{v:.3}"),
            (None, Some(reason)) => f.write_str(reason),
            (None, None) => f.write_str("no value"),
        }?;
        match self.unanswered {
            Some(n) => write!(f, ", with {n} unanswered requests counted as slower")?,
            None => return Ok(()),
        }
        // Nobody knows how long the service would have taken.
        match self.criterion.metric {
            ResultMetric::ServiceTime(_) => f.write_str(", even if they waited for a connection"),
            _ => Ok(()),
        }
    }
}

impl Verdict {
    /// Judge a result by these criteria, by whether any request succeeded, and by
    /// whether it is complete.
    pub fn new(criteria: &[Criterion], measured: &Measured<'_>) -> Self {
        let anything = Criterion {
            metric: ResultMetric::Counted(Counted::SuccessfulRequests),
            comparison: Comparison::Greater,
            limit: 0.0,
        };
        let criteria: Vec<_> = std::iter::once(&anything)
            .chain(criteria)
            .map(|criterion| {
                let (actual, unanswered, reason) = match measured.get(criterion.metric) {
                    Ok(value) => (Some(value.value), value.unanswered, None),
                    Err(missing) => (None, None, Some(missing.to_string())),
                };
                let met = |v| criterion.comparison.holds(v, criterion.limit);
                Judgement {
                    criterion: criterion.clone(),
                    actual,
                    met: actual.is_some_and(met),
                    unanswered,
                    reason,
                }
            })
            .collect();
        let failures = measured.failures();
        let mut notes = failures.notes();
        notes.extend_from_slice(measured.rate_warnings);
        Self {
            passed: measured.is_complete && criteria.iter().all(|c| c.met),
            criteria,
            failures,
            notes,
        }
    }

    /// Criteria that are not met.
    pub fn not_met(&self) -> impl Iterator<Item = &Judgement> {
        self.criteria.iter().filter(|c| !c.met)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judge(criteria: &[&str], counts: Counts, abandoned_requests: u64) -> Verdict {
        judge_all(criteria, counts, abandoned_requests, 0)
    }

    fn judge_all(
        criteria: &[&str],
        counts: Counts,
        abandoned_requests: u64,
        backpressure_drops: u64,
    ) -> Verdict {
        let criteria: Vec<Criterion> = criteria.iter().map(|c| c.parse().unwrap()).collect();
        // Like a histogram, of as many successful requests as there were. Each
        // took longer than the one before, and the last one `longest`.
        let quantile = |longest: f64| {
            let n = (counts.requests - counts.errors) as f64;
            move |q: f64| (n > 0.0).then(|| ((q * n).ceil() / n * longest).round() as u64)
        };
        Verdict::new(
            &criteria,
            &Measured {
                duration: Duration::from_secs(10),
                counts,
                abandoned_requests,
                backpressure_drops,
                response_time: &quantile(100e6),
                service_time: &quantile(10e6),
                is_complete: true,
                rate_warnings: &[],
            },
        )
    }

    fn requests(requests: u64, errors: u64) -> Counts {
        Counts {
            requests,
            errors,
            ..Default::default()
        }
    }

    #[test]
    fn every_metric_can_be_judged() {
        let counts = Counts {
            timeouts: 1,
            generator_errors: 6,
            in_flight_drops: 3,
            bytes_sent: 10_000_000,
            bytes_received: 20_000_000,
            ..requests(100, 10)
        };
        // In the order of `NAMES`. Of 113 requests that were due, 90 succeeded.
        // Another 7 got no answer. So half of 97 is the 49th.
        let rate = 2300.0 / 113.0;
        let values = [rate, 10.0, 100.0, 90.0, 23.0, 1.0, 3.0, 4.0, 6.0, 8.0, 16.0];
        let all = Counted::ALL.iter().map(|c| c.name()).zip(values);
        for (name, value) in
            all.chain([("latency-p90.5", 97.777778), ("service-time-p50", 5.444444)])
        {
            for (sign, met) in [("<=", true), (">=", true), ("<", false), (">", false)] {
                let text = format!("{name} {sign} {value}");
                let verdict = judge(&[&text], counts, 4);
                assert_eq!(verdict.passed, met, "{text}: {verdict:?}");
                assert_eq!(verdict.criteria[1].criterion.to_string(), text);
            }
        }
    }

    #[test]
    fn a_test_without_a_successful_request_does_not_pass() {
        assert!(judge(&[], requests(1, 0), 0).passed);
        assert!(!judge(&[], requests(5, 5), 0).passed);
        assert!(!judge(&[], requests(0, 0), 0).passed);
        // What was not measured does not meet anything.
        for counts in [requests(0, 0), requests(5, 5)] {
            let criteria = ["latency-p99 < 5", "latency-p99 > 5", "error-rate < 5"];
            let verdict = judge(&criteria, counts, 0);
            assert_eq!(verdict.not_met().count(), 4);
            assert_eq!(verdict.criteria[1].actual, None);
        }
    }

    /// A target that hangs must not look like a fast one, whatever the client
    /// did with the requests in the end.
    #[test]
    fn requests_without_an_answer_are_failures_and_slow() {
        let lost = |n| Counts {
            unanswered: n,
            ..requests(100, n)
        };
        let all = ["latency-p99 < 500", "error-rate <= 1"];
        for (counts, abandoned, passed) in [
            (requests(10, 0), 290, false),
            (requests(0, 0), 5, false),
            (lost(1), 0, true),
            (lost(2), 0, false),
            (requests(99, 0), 1, true),
            (requests(98, 0), 2, false),
        ] {
            let verdict = judge(&all, counts, abandoned);
            for judged in &verdict.criteria[1..] {
                assert_eq!(judged.met, passed, "{counts:?} {abandoned}: {judged}");
            }
        }
        for (criterion, unanswered, met) in [
            ("latency-p50 < 500", 50, true),
            ("latency-p50 < 500", 51, false),
            ("service-time-p90 < 500", 10, true),
            ("service-time-p90 < 500", 11, false),
            ("latency-p100 < 500", 1, false),
        ] {
            let verdict = judge(&[criterion], lost(unanswered), 0);
            assert_eq!(verdict.passed, met, "{criterion} {unanswered}");
        }
        let thousand = Counts {
            unanswered: 1,
            ..requests(1000, 1)
        };
        assert!(judge(&["latency-p99.9 < 500"], thousand, 0).passed);

        // An error page says nothing about the others, a request that was never
        // sent even less.
        assert!(judge(&["latency-p99 < 500"], requests(100, 50), 0).passed);
        // Unless most are like that. Then the others do not matter. Of the 51 that
        // the percentile is about here, one may be unanswered for a p98.
        for criterion in ["latency-p98 < 500", "service-time-p1 < 500"] {
            for (counts, abandoned) in [(requests(100, 51), 0), (requests(99, 49), 1)] {
                let failed = counts.errors + abandoned;
                let verdict = judge(&[criterion], counts, abandoned);
                assert_eq!(verdict.passed, failed <= 50, "{criterion} {failed}");
                if failed > 50 {
                    let reason = verdict.criteria[1].reason.as_ref().unwrap();
                    assert!(reason.contains("51 of 100 requests failed"), "{reason}");
                }
            }
        }
        let not_issued = Counts {
            not_issued: 50,
            unanswered: 1,
            ..requests(100, 51)
        };
        assert!(!judge(&["latency-p99 < 500"], not_issued, 0).passed);
        assert!(judge(&["latency-p98 < 500"], not_issued, 0).passed);
    }

    /// The requests without an answer are the slowest, so without them all others
    /// seem to be faster than they are.
    #[test]
    fn requests_without_an_answer_move_the_percentiles() {
        let lost = |unanswered, in_flight_drops, rejected| Counts {
            unanswered,
            in_flight_drops,
            rejected,
            ..requests(1000 - in_flight_drops, unanswered + rejected)
        };
        // The slowest successful request took 100 ms.
        for (counts, abandoned, expected) in [
            (lost(0, 0, 0), 0, Some(95.0)),
            (lost(1, 0, 0), 0, Some(950.0 / 999.0 * 100.0)),
            (lost(50, 0, 0), 0, Some(100.0)),
            (lost(20, 20, 0), 10, Some(960.0 / 960.0 * 100.0)),
            (lost(51, 0, 0), 0, None),
            // Those that were turned down are not among the requests that it is
            // about.
            (lost(0, 0, 400), 0, Some(95.0)),
            (lost(30, 0, 400), 0, Some(100.0)),
            (lost(31, 0, 400), 0, None),
        ] {
            let verdict = judge(&["latency-p95 <= 95"], counts, abandoned);
            let judged = &verdict.criteria[1];
            let unanswered = counts.unanswered + counts.in_flight_drops + abandoned;
            match (judged.actual, expected) {
                (Some(ms), Some(expected)) => assert!((ms - expected).abs() < 1e-3, "{judged}"),
                (actual, expected) => assert_eq!(actual, expected, "{judged}"),
            }
            assert_eq!(judged.met, unanswered == 0, "{judged}");
            let explains = judged.unanswered.unwrap_or(0) == unanswered;
            assert_eq!(explains, expected.is_some(), "{judged}");
        }
        let verdict = judge(&["latency-p95 < 95"], lost(50, 0, 0), 0);
        assert_eq!(
            verdict.criteria[1].to_string(),
            "latency-p95 < 95: 100, with 50 unanswered requests counted as slower"
        );
        let verdict = judge(&["service-time-p95 < 95"], lost(50, 0, 0), 0);
        let text = verdict.criteria[1].to_string();
        assert!(
            text.ends_with("counted as slower, even if they waited for a connection"),
            "{text}"
        );
    }

    /// Once the limit is reached, a target that hangs only shows in requests that
    /// are not sent any more.
    #[test]
    fn requests_not_sent_at_the_in_flight_limit_are_failures_and_slow() {
        let dropped = |requests, in_flight_drops| Counts {
            requests,
            in_flight_drops,
            ..Default::default()
        };
        for (criterion, n, met) in [
            ("latency-p95 < 200", 5, true),
            ("latency-p95 < 200", 6, false),
            ("service-time-p95 < 200", 6, false),
            ("error-rate <= 5", 5, true),
            ("error-rate <= 5", 6, false),
            ("failed-requests <= 5", 6, false),
        ] {
            let verdict = judge(&[criterion], dropped(100 - n, n), 0);
            assert_eq!(verdict.passed, met, "{criterion} {n}");
            assert_eq!(verdict.failures.in_flight_drops, n);
            assert!(verdict.notes.iter().any(|n| n.contains("--max-in-flight")));
            assert!(verdict.notes[0].contains(&format!("leaves out {n} failed")));
        }
        // Of these, there are too few of either kind alone.
        let verdict = judge(&["latency-p95 < 200"], dropped(95, 3), 3);
        let reason = verdict.criteria[1].reason.as_ref().unwrap();
        assert!(
            reason.contains("95 requests were successful and 6 got no answer"),
            "{reason}"
        );
        assert!(reason.contains("3 of them were not sent"), "{reason}");
        // Both kinds count if most requests failed.
        let counts = Counts {
            errors: 10,
            ..dropped(10, 1)
        };
        let verdict = judge(&["latency-p50 < 200"], counts, 0);
        let reason = verdict.criteria[1].reason.as_ref().unwrap();
        assert!(reason.contains("11 of 11 requests"), "{reason}");
    }

    /// The target would have got them, so this says nothing about its latency.
    /// But the test did not show either that it can handle them.
    #[test]
    fn requests_not_sent_for_reasons_of_our_own_are_failures_but_not_slow() {
        let generator = Counts {
            generator_errors: 50,
            ..requests(100, 0)
        };
        for (counts, behind) in [(generator, 0), (requests(100, 0), 50)] {
            assert!(judge_all(&["latency-p99 < 200"], counts, 0, behind).passed);
            let verdict = judge_all(&["error-rate <= 33"], counts, 0, behind);
            assert!(!verdict.passed);
            assert_eq!(verdict.failures.backpressure_drops, behind);
            assert_eq!(verdict.notes.len(), 2, "{:?}", verdict.notes);
            // Nor more cores, which do not always help.
            for advice in ["--max-in-flight", "--cores"] {
                assert!(!format!("{:?}", verdict.notes).contains(advice));
            }
        }
        assert!(judge(&[], requests(100, 5), 0).notes.is_empty());
    }

    /// Dividing first gives 0.30000000000000004 for 3 of 1000.
    #[test]
    fn a_limit_can_be_reached_exactly() {
        for failed in 1..1000 {
            let limit = format!("error-rate <= {}", failed as f64 / 10.0);
            assert!(
                judge(&[&limit], requests(1000, failed), 0).passed,
                "{limit}"
            );
        }
    }

    #[test]
    fn criteria_that_make_no_sense_are_errors() {
        for bad in [
            "",
            "latency-p99",
            "latency-p99 = 5",
            "latency-p99 < 5ms",
            "latency-p99 < nan",
            "latency-p0 < 5",
            "latency-p101 < 5",
            "latency-pnan < 5",
            "errors < 5",
            "rps < 5 < 6",
        ] {
            assert!(bad.parse::<Criterion>().is_err(), "{bad:?}");
        }
        let spaces: Criterion = "rps>=5".parse().unwrap();
        assert_eq!(serde_json::to_value(spaces).unwrap(), "rps >= 5");
    }
}
