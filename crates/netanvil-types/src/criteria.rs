//! Pass or fail: what the final result of a test is judged by.

use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::counts::Counts;
use crate::parse::ParseError;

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

const NAMES: [(&str, Counted); 11] = [
    ("error-rate", Counted::ErrorRate),
    ("rps", Counted::Rps),
    ("requests", Counted::Requests),
    ("successful-requests", Counted::SuccessfulRequests),
    ("failed-requests", Counted::FailedRequests),
    ("timeouts", Counted::Timeouts),
    ("dropped-requests", Counted::DroppedRequests),
    ("abandoned-requests", Counted::AbandonedRequests),
    ("generator-errors", Counted::GeneratorErrors),
    ("throughput-send", Counted::ThroughputSend),
    ("throughput-recv", Counted::ThroughputRecv),
];

impl std::fmt::Display for ResultMetric {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Latency(p) => write!(f, "latency-p{p}"),
            Self::ServiceTime(p) => write!(f, "service-time-p{p}"),
            Self::Counted(counted) => {
                let name = NAMES.iter().find(|(_, c)| c == counted);
                f.write_str(name.expect("all have a name").0)
            }
        }
    }
}

impl FromStr for ResultMetric {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, ParseError> {
        if let Some((_, counted)) = NAMES.iter().find(|(name, _)| *name == s) {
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
        Err(ParseError(format!(
            "unknown metric '{s}' (use {}, latency-pN or service-time-pN with a percentile N \
             such as 99 or 99.9)",
            NAMES.map(|(name, _)| name).join(", ")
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
    /// Quantile (0 to 1) of the response time in nanoseconds, if there is any.
    pub response_time: &'a dyn Fn(f64) -> Option<u64>,
    pub service_time: &'a dyn Fn(f64) -> Option<u64>,
}

/// Why there is no value to compare.
enum Missing {
    /// Nothing to calculate it from.
    NotMeasured,
    /// So many requests got no answer that the percentile lies among them.
    Unanswered,
}

impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotMeasured => "nothing was measured",
            Self::Unanswered => "too many requests without an answer, which are slower than any",
        })
    }
}

impl Measured<'_> {
    /// Requests that were due and did not succeed. One that could not be
    /// generated or was given up at the end failed as much as any other.
    fn failed(&self) -> u64 {
        self.counts.errors + self.counts.generator_errors + self.abandoned_requests
    }

    /// Whether so many requests got no answer that this percentile is one of
    /// them.
    ///
    /// The rule is that of the rate controllers, see
    /// [`Outcome::latency_evidence`](crate::Outcome::latency_evidence):
    /// unanswered requests are slower than those that were measured, those that
    /// were turned down only matter if there are no others, and those that were
    /// not issued do not count.
    fn is_unanswered(&self, percentile: f64) -> bool {
        let counts = &self.counts;
        let waited = counts.requests.saturating_sub(counts.not_issued) + self.abandoned_requests;
        let unanswered = match counts.requests > counts.errors {
            true => counts.unanswered + self.abandoned_requests,
            false => waited,
        };
        // Percentiles such as 99.9 are not exact.
        const ROUNDING: f64 = 1e-9;
        unanswered as f64 > waited as f64 * ((100.0 - percentile) / 100.0 + ROUNDING)
    }

    fn get(&self, metric: ResultMetric) -> Result<f64, Missing> {
        let percentile = |p: f64, quantile: &dyn Fn(f64) -> Option<u64>| {
            if self.is_unanswered(p) {
                return Err(Missing::Unanswered);
            }
            let ns = quantile(p / 100.0).ok_or(Missing::NotMeasured)?;
            Ok(ns as f64 / 1e6)
        };
        let secs = self.duration.as_secs_f64();
        let per_second = |n: f64| match secs > 0.0 {
            true => Ok(n / secs),
            false => Err(Missing::NotMeasured),
        };
        let counts = &self.counts;
        let successful = counts.requests.saturating_sub(counts.errors);
        let counted = match metric {
            ResultMetric::Latency(p) => return percentile(p, self.response_time),
            ResultMetric::ServiceTime(p) => return percentile(p, self.service_time),
            ResultMetric::Counted(counted) => counted,
        };
        Ok(match counted {
            Counted::ErrorRate => {
                let due = successful + self.failed();
                if due == 0 {
                    return Err(Missing::NotMeasured);
                }
                // In this order, 1 of 100 is exactly 1.
                self.failed() as f64 * 100.0 / due as f64
            }
            Counted::Rps => return per_second(counts.requests as f64),
            Counted::Requests => counts.requests as f64,
            Counted::SuccessfulRequests => successful as f64,
            Counted::FailedRequests => self.failed() as f64,
            Counted::Timeouts => counts.timeouts as f64,
            Counted::DroppedRequests => counts.in_flight_drops as f64,
            Counted::AbandonedRequests => self.abandoned_requests as f64,
            Counted::GeneratorErrors => counts.generator_errors as f64,
            Counted::ThroughputSend => return per_second(counts.bytes_sent as f64 * 8.0 / 1e6),
            Counted::ThroughputRecv => return per_second(counts.bytes_received as f64 * 8.0 / 1e6),
        })
    }
}

/// Whether a test has passed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Verdict {
    /// Whether the test was completed and all criteria are met.
    pub passed: bool,
    pub criteria: Vec<Judgement>,
}

/// What came of one criterion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Judgement {
    pub criterion: Criterion,
    /// The measured value. Without one, the criterion is not met.
    pub actual: Option<f64>,
    pub met: bool,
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
        }
    }
}

impl Verdict {
    /// Judge a result by these criteria, and by whether any request succeeded.
    pub fn new(criteria: &[Criterion], measured: &Measured<'_>) -> Self {
        let anything = Criterion {
            metric: ResultMetric::Counted(Counted::SuccessfulRequests),
            comparison: Comparison::Greater,
            limit: 0.0,
        };
        let criteria: Vec<_> = std::iter::once(&anything)
            .chain(criteria)
            .map(|criterion| {
                let (actual, reason) = match measured.get(criterion.metric) {
                    Ok(value) => (Some(value), None),
                    Err(missing) => (None, Some(missing.to_string())),
                };
                let met = |v| criterion.comparison.holds(v, criterion.limit);
                Judgement {
                    criterion: criterion.clone(),
                    actual,
                    met: actual.is_some_and(met),
                    reason,
                }
            })
            .collect();
        Self {
            passed: criteria.iter().all(|c| c.met),
            criteria,
        }
    }

    /// Those that are not met.
    pub fn failures(&self) -> impl Iterator<Item = &Judgement> {
        self.criteria.iter().filter(|c| !c.met)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judge(criteria: &[&str], counts: Counts, abandoned_requests: u64) -> Verdict {
        let criteria: Vec<Criterion> = criteria.iter().map(|c| c.parse().unwrap()).collect();
        let quantile = |unit: f64| {
            move |q: f64| (counts.requests > counts.errors).then(|| (q * unit).round() as u64)
        };
        Verdict::new(
            &criteria,
            &Measured {
                duration: Duration::from_secs(10),
                counts,
                abandoned_requests,
                response_time: &quantile(100e6),
                service_time: &quantile(10e6),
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
        // In the order of `NAMES`. Of 110 requests that were due, 90 succeeded.
        let rate = 2000.0 / 110.0;
        let values = [rate, 10.0, 100.0, 90.0, 20.0, 1.0, 3.0, 4.0, 6.0, 8.0, 16.0];
        let all = NAMES.iter().map(|(name, _)| *name).zip(values);
        for (name, value) in all.chain([("latency-p95.5", 95.5), ("service-time-p50", 5.0)]) {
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
            assert_eq!(verdict.failures().count(), 4);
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
        let not_issued = Counts {
            not_issued: 50,
            unanswered: 1,
            ..requests(100, 51)
        };
        assert!(!judge(&["latency-p99 < 500"], not_issued, 0).passed);
        assert!(judge(&["latency-p98 < 500"], not_issued, 0).passed);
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
