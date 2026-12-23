//! Pass or fail: what the final result of a test is judged by.

use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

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
    /// Percent of the completed requests.
    ErrorRate,
    /// Completed requests per second.
    Rps,
    Requests,
    SuccessfulRequests,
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
    pub requests: u64,
    pub errors: u64,
    pub timeouts: u64,
    pub generator_errors: u64,
    pub in_flight_drops: u64,
    pub abandoned_requests: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    /// Quantile (0 to 1) of the response time in nanoseconds, if there is any.
    pub response_time: &'a dyn Fn(f64) -> Option<u64>,
    pub service_time: &'a dyn Fn(f64) -> Option<u64>,
}

impl Measured<'_> {
    /// `None` if there is nothing to calculate it from.
    fn get(&self, metric: ResultMetric) -> Option<f64> {
        let ms = |ns: Option<u64>| ns.map(|ns| ns as f64 / 1e6);
        let secs = self.duration.as_secs_f64();
        let per_second = |n: f64| (secs > 0.0).then(|| n / secs);
        let counted = match metric {
            ResultMetric::Latency(p) => return ms((self.response_time)(p / 100.0)),
            ResultMetric::ServiceTime(p) => return ms((self.service_time)(p / 100.0)),
            ResultMetric::Counted(counted) => counted,
        };
        Some(match counted {
            Counted::ErrorRate if self.requests == 0 => return None,
            Counted::ErrorRate => self.errors as f64 / self.requests as f64 * 100.0,
            Counted::Rps => return per_second(self.requests as f64),
            Counted::Requests => self.requests as f64,
            Counted::SuccessfulRequests => self.requests.saturating_sub(self.errors) as f64,
            Counted::FailedRequests => self.errors as f64,
            Counted::Timeouts => self.timeouts as f64,
            Counted::DroppedRequests => self.in_flight_drops as f64,
            Counted::AbandonedRequests => self.abandoned_requests as f64,
            Counted::GeneratorErrors => self.generator_errors as f64,
            Counted::ThroughputSend => return per_second(self.bytes_sent as f64 * 8.0 / 1e6),
            Counted::ThroughputRecv => return per_second(self.bytes_received as f64 * 8.0 / 1e6),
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
}

impl std::fmt::Display for Judgement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: ", self.criterion)?;
        match self.actual {
            // Whole numbers are counts.
            Some(v) if v.fract() == 0.0 => write!(f, "{v}"),
            Some(v) => write!(f, "{v:.3}"),
            None => f.write_str("nothing was measured"),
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
                let actual = measured.get(criterion.metric);
                let met = |v| criterion.comparison.holds(v, criterion.limit);
                Judgement {
                    criterion: criterion.clone(),
                    actual,
                    met: actual.is_some_and(met),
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

    fn judge(criteria: &[&str], requests: u64, errors: u64) -> Verdict {
        let criteria: Vec<Criterion> = criteria.iter().map(|c| c.parse().unwrap()).collect();
        let quantile = |q: f64| (requests > errors).then(|| (q * 100e6).round() as u64);
        Verdict::new(
            &criteria,
            &Measured {
                duration: Duration::from_secs(10),
                requests,
                errors,
                timeouts: 1,
                generator_errors: 2,
                in_flight_drops: 3,
                abandoned_requests: 4,
                bytes_sent: 10_000_000,
                bytes_received: 20_000_000,
                response_time: &quantile,
                service_time: &quantile,
            },
        )
    }

    #[test]
    fn every_metric_can_be_judged() {
        // In the order of `NAMES`.
        let values = [10.0, 10.0, 100.0, 90.0, 10.0, 1.0, 3.0, 4.0, 2.0, 8.0, 16.0];
        let all = NAMES.iter().map(|(name, _)| *name).zip(values);
        for (name, value) in all.chain([("latency-p99.9", 99.9), ("service-time-p50", 50.0)]) {
            for (sign, met) in [("<=", true), (">=", true), ("<", false), (">", false)] {
                let text = format!("{name} {sign} {value}");
                let verdict = judge(&[&text], 100, 10);
                assert_eq!(verdict.passed, met, "{text}: {verdict:?}");
                assert_eq!(verdict.criteria[1].criterion.to_string(), text);
            }
        }
    }

    #[test]
    fn a_test_without_a_successful_request_does_not_pass() {
        assert!(judge(&[], 1, 0).passed);
        assert!(!judge(&[], 5, 5).passed);
        assert!(!judge(&[], 0, 0).passed);
        // What was not measured does not meet anything.
        let verdict = judge(&["error-rate < 5", "latency-p99 < 5"], 0, 0);
        assert_eq!(verdict.failures().count(), 3);
        assert_eq!(verdict.criteria[1].actual, None);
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
