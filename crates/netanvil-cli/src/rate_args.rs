//! The options that decide how many requests are sent.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{ensure, Context, Result};

use netanvil_core::controller::autotune::{MIN_INTERVALS, MIN_LIMIT};
use netanvil_types::kinds::enumerate;
use netanvil_types::old_format::explain_rate;
use netanvil_types::parse::format_duration;
use netanvil_types::{
    check_rps, BaselineMultiplier, BoundsConfig, ConstraintClassConfig, ConstraintConfig,
    ExternalMetricRef, GainsConfig, IncreasePolicyConfig, InternalMetric, MetricRef, RateConfig,
    SetpointConstraintConfig, SignalDirection, ThresholdConstraintConfig, ThresholdSource,
    WarmupConfig,
};

use crate::parsing::{parse_duration, parse_steps};

netanvil_types::kinds! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum RateMode {
        Static,
        Step,
        Adaptive,
    }
}

impl RateMode {
    /// The one with this result. A kind of rate that cannot be chosen here would need
    /// another answer than one of these.
    fn of(rate: &RateConfig) -> Self {
        match rate {
            RateConfig::Static { .. } => Self::Static,
            RateConfig::Step { .. } => Self::Step,
            RateConfig::Adaptive { .. } => Self::Adaptive,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Step => "step",
            Self::Adaptive => "adaptive",
        }
    }
}

const PID_REPLACEMENT: &str =
    "use --rate-mode adaptive with --setpoint METRIC=VALUE. Gains are tuned automatically, or \
     given with --gains, but not with the old values, because their units have changed. See \
     netanvil-rate-control(7)";

fn rate_mode(s: &str) -> Result<RateMode, String> {
    let s = s.to_lowercase();
    if let Some(mode) = RateMode::ALL.iter().find(|mode| mode.name() == s) {
        return Ok(*mode);
    }
    match s.as_str() {
        "const" => Ok(RateMode::Static),
        "pid" => Err(format!("this mode was removed: {PID_REPLACEMENT}")),
        "ramp" => Err(
            "this mode was removed: --rate-mode adaptive does the same, and the \
             options --ramp-* are for it"
                .into(),
        ),
        _ => {
            let names: Vec<_> = RateMode::ALL.iter().map(|m| m.name().into()).collect();
            Err(format!("use {}", enumerate(&names, "or")))
        }
    }
}

/// `metric < limit`, or `>` for signals of which low values are bad.
#[derive(Debug, Clone)]
struct Limit {
    metric: MetricRef,
    value: f64,
}

/// `metric=value`, for signals with an optional `,rises` or `,falls`
#[derive(Debug, Clone)]
struct Setpoint {
    metric: MetricRef,
    value: f64,
}

#[derive(Debug, Clone, Copy)]
struct Gains {
    kp: f64,
    ki: f64,
    kd: f64,
}

fn number(s: &str) -> Result<f64, String> {
    let number = s.trim().parse::<f64>().ok().filter(|v| v.is_finite());
    number.ok_or_else(|| format!("'{}' is not a number", s.trim()))
}

fn metric(s: &str, direction: SignalDirection) -> Result<MetricRef, String> {
    let s = s.trim();
    if let Some(name) = s.strip_prefix("external:") {
        if name.is_empty() {
            return Err("external: needs the name of a signal".into());
        }
        return Ok(MetricRef::External(ExternalMetricRef::new(name, direction)));
    }
    Ok(MetricRef::Internal(match s.to_lowercase().as_str() {
        "latency-p50" | "p50" => InternalMetric::LatencyP50,
        "latency-p90" | "p90" => InternalMetric::LatencyP90,
        "latency-p99" | "p99" => InternalMetric::LatencyP99,
        "error-rate" | "errors" => InternalMetric::ErrorRate,
        "throughput-send" => InternalMetric::ThroughputSend,
        "throughput-recv" => InternalMetric::ThroughputRecv,
        _ => {
            return Err(format!(
                "unknown metric '{s}' (use latency-p50, latency-p90, latency-p99, error-rate, \
                 throughput-send, throughput-recv or external:NAME)"
            ))
        }
    }))
}

fn limit(s: &str) -> Result<Limit, String> {
    let (name, value, direction) = if let Some((name, value)) = s.split_once('<') {
        (name, value, SignalDirection::HigherIsWorse)
    } else if let Some((name, value)) = s.split_once('>') {
        (name, value, SignalDirection::LowerIsWorse)
    } else {
        return Err("expected METRIC < NUMBER, for example 'latency-p99 < 500'".into());
    };
    let metric = metric(name, direction)?;
    if direction == SignalDirection::LowerIsWorse && matches!(metric, MetricRef::Internal(_)) {
        return Err("only external signals can have a lower limit".into());
    }
    let value = number(value)?;
    Ok(Limit { metric, value })
}

fn setpoint(s: &str) -> Result<Setpoint, String> {
    let example = "expected METRIC=NUMBER, for example latency-p99=200";
    let (name, value) = s.split_once('=').ok_or(example)?;
    let (value, direction) = match value.split_once(',') {
        Some((value, direction)) => (value, Some(direction.trim())),
        None => (value, None),
    };
    let metric = metric(
        name,
        match direction {
            None | Some("rises") => SignalDirection::HigherIsWorse,
            Some("falls") => SignalDirection::LowerIsWorse,
            Some(_) => {
                return Err(
                    "after the number, only ',falls' or ',rises' is possible: what the \
                            signal does when the rate rises"
                        .into(),
                )
            }
        },
    )?;
    if direction.is_some() && matches!(metric, MetricRef::Internal(_)) {
        return Err("only external signals need to say whether they rise or fall".into());
    }
    Ok(Setpoint {
        metric,
        value: number(value)?,
    })
}

fn gains(s: &str) -> Result<Gains, String> {
    let numbers: Vec<f64> = s.split(',').map(number).collect::<Result<_, _>>()?;
    match numbers[..] {
        [kp, ki, kd] => Ok(Gains { kp, ki, kd }),
        _ => Err("expected three numbers: KP,KI,KD".into()),
    }
}

fn is_latency(metric: &MetricRef) -> bool {
    use InternalMetric::{LatencyP50, LatencyP90, LatencyP99};
    matches!(
        metric,
        MetricRef::Internal(LatencyP50 | LatencyP90 | LatencyP99)
    )
}

fn help_for_autotune_duration() -> String {
    let default = format_duration(GainsConfig::DEFAULT_AUTOTUNE_DURATION);
    let least = format_duration(MIN_LIMIT);
    format!(
        "How long automatic tuning may wait for the target to respond, at least {MIN_INTERVALS} \
         control intervals and {least} [default: {default}]"
    )
}

#[derive(clap::Args)]
#[command(next_help_heading = "Request rate")]
pub struct RateArgs {
    /// Requests per second, by all agents together. In adaptive mode, the rate
    /// during the warmup
    #[arg(long, default_value_t = RateConfig::DEFAULT_RPS)]
    rps: f64,

    /// How the rate is controlled: "static", "step" or "adaptive"
    #[arg(long, default_value = "static", value_parser = rate_mode)]
    pub rate_mode: RateMode,

    /// For step mode: the rate from each point in time on, for example
    /// "0s:100,5s:500,10s:200"
    #[arg(long)]
    steps: Option<String>,

    /// Lowest rate in adaptive mode
    #[arg(long, alias = "pid-min-rps", default_value = "10")]
    min_rps: f64,

    /// Highest rate in adaptive mode
    #[arg(long, alias = "pid-max-rps", default_value = "10000")]
    max_rps: f64,

    /// Keep the p99 latency below this many milliseconds
    #[arg(long)]
    latency_limit: Option<f64>,

    /// Keep the error rate below this many percent. Takes the place of
    /// --ramp-max-errors
    #[arg(long)]
    error_rate_limit: Option<f64>,

    /// Keep a metric below a value, for example "latency-p90 < 50",
    /// "error-rate < 2" or "external:load < 80". "external:free > 20" keeps a
    /// signal above it. Repeatable
    #[arg(long, alias = "pid-constraint", num_args = 1, value_parser = limit)]
    limit: Vec<Limit>,

    /// Keep the p99 latency at this many milliseconds
    #[arg(long, group = "any_setpoint")]
    latency_setpoint: Option<f64>,

    /// Keep a metric at a value, for example "latency-p90=50" or
    /// "external:load=80". For a signal that falls when the rate rises, such as
    /// idle time, append ",falls": "external:idle=20,falls"
    #[arg(long, value_parser = setpoint, group = "any_setpoint")]
    setpoint: Option<Setpoint>,

    /// Gains for keeping the metric at its value: KP,KI,KD. Without them, they
    /// are tuned automatically
    #[arg(long, value_parser = gains, requires = "any_setpoint")]
    gains: Option<Gains>,

    #[arg(
        long,
        help = help_for_autotune_duration(),
        alias = "pid-autotune-duration",
        value_parser = parse_duration,
        requires = "any_setpoint",
        conflicts_with = "gains"
    )]
    autotune_duration: Option<Duration>,

    /// Raise the rate by this many requests per second every 3 seconds as long
    /// as no limit is near, instead of by 10%
    #[arg(long, value_name = "RPS")]
    additive_increase: Option<f64>,

    /// Duration of the warmup of adaptive mode, in which the usual latency is
    /// measured
    #[arg(long, default_value = "10s", value_parser = parse_duration)]
    ramp_warmup: Duration,

    /// How many times the usual p99 latency is acceptable, if there is no other
    /// limit for the latency
    #[arg(long, default_value = "3.0")]
    ramp_multiplier: f64,

    /// Highest error rate in percent
    #[arg(long, default_value = "5.0")]
    ramp_max_errors: f64,

    /// Lowest usual latency in milliseconds to assume. Without it, the limits of
    /// very fast services would be below what the scheduling of the operating
    /// system adds
    #[arg(long, default_value_t = BaselineMultiplier::DEFAULT_FLOOR_MS)]
    baseline_floor: f64,

    /// JSON file with a complete configuration for adaptive mode. Takes the
    /// place of all other options of this mode
    #[arg(long)]
    rate_config: Option<PathBuf>,

    #[command(flatten)]
    #[allow(dead_code)] // Only there for the messages.
    removed: RemovedArgs,
}

/// What earlier releases accepted, so that the error can say what to use.
#[derive(clap::Args)]
#[group(skip)]
#[allow(dead_code)]
struct RemovedArgs {
    #[arg(long, hide = true, allow_hyphen_values = true, value_parser = removed)]
    pid_metric: Option<Infallible>,
    #[arg(long, hide = true, allow_hyphen_values = true, value_parser = removed)]
    pid_target: Option<Infallible>,
    #[arg(long, hide = true, allow_hyphen_values = true, value_parser = removed)]
    pid_kp: Option<Infallible>,
    #[arg(long, hide = true, allow_hyphen_values = true, value_parser = removed)]
    pid_ki: Option<Infallible>,
    #[arg(long, hide = true, allow_hyphen_values = true, value_parser = removed)]
    pid_kd: Option<Infallible>,
}

fn removed(_: &str) -> Result<Infallible, String> {
    Err(format!("this option was removed: {PID_REPLACEMENT}"))
}

impl RateArgs {
    /// Whether any --limit is for a latency, and whether any is for the error
    /// rate.
    pub fn limited(&self) -> (bool, bool) {
        let error_rate = MetricRef::Internal(InternalMetric::ErrorRate);
        (
            self.limit.iter().any(|l| is_latency(&l.metric)),
            self.limit.iter().any(|l| l.metric == error_rate),
        )
    }

    pub fn build(self) -> Result<RateConfig> {
        match self.rate_mode {
            RateMode::Static => Ok(RateConfig::Static { rps: self.rps }),
            RateMode::Step => {
                let steps = self
                    .steps
                    .context("--rate-mode step needs --steps, for example '0s:100,5s:500'")?;
                let steps = parse_steps(&steps).context("invalid --steps")?;
                Ok(RateConfig::Step { steps })
            }
            RateMode::Adaptive => match &self.rate_config {
                Some(path) => read(path),
                None => {
                    check_rps("--rps", self.rps)?;
                    ensure!(self.rps > 0.0, "--rps must be above 0 in adaptive mode");
                    Ok(self.build_adaptive())
                }
            },
        }
    }

    fn build_adaptive(self) -> RateConfig {
        let own = |metric| {
            (
                MetricRef::Internal(metric),
                ConstraintClassConfig::Catastrophic,
            )
        };
        let mut constraints: Vec<_> = [
            ("timeout", own(InternalMetric::TimeoutFraction)),
            ("inflight", own(InternalMetric::InFlightDropFraction)),
        ]
        .into_iter()
        .map(|(id, (metric, class))| ThresholdConstraintConfig {
            class_override: Some(class),
            ..threshold(id, metric, ThresholdSource::Absolute { threshold: 0.01 })
        })
        .collect();

        let has_setpoint = self.setpoint.is_some() || self.latency_setpoint.is_some();
        let (has_latency, has_error_rate) = self.limited();
        let limits_latency = self.latency_limit.is_some() || has_latency;
        let p99 = MetricRef::Internal(InternalMetric::LatencyP99);
        if let Some(threshold_ms) = self.latency_limit {
            let source = ThresholdSource::Absolute {
                threshold: threshold_ms,
            };
            constraints.push(threshold("latency", p99.clone(), source));
        } else if !limits_latency && !has_setpoint {
            let source = ThresholdSource::FromBaseline {
                threshold_from_baseline: BaselineMultiplier {
                    multiplier: self.ramp_multiplier,
                    baseline_floor_ms: self.baseline_floor,
                },
            };
            constraints.push(threshold("latency", p99.clone(), source));
        }

        let error_rate = MetricRef::Internal(InternalMetric::ErrorRate);
        if self.error_rate_limit.is_some() || !has_error_rate {
            let source = ThresholdSource::Absolute {
                threshold: self.error_rate_limit.unwrap_or(self.ramp_max_errors),
            };
            constraints.push(threshold("error_rate", error_rate, source));
        }
        for (i, limit) in self.limit.into_iter().enumerate() {
            let source = ThresholdSource::Absolute {
                threshold: limit.value,
            };
            constraints.push(threshold(&format!("limit_{}", i + 1), limit.metric, source));
        }

        let mut constraints: Vec<_> = constraints
            .into_iter()
            .map(ConstraintConfig::Threshold)
            .collect();
        let latency_setpoint = self
            .latency_setpoint
            .map(|value| Setpoint { metric: p99, value });
        if let Some(Setpoint { metric, value }) = self.setpoint.or(latency_setpoint) {
            constraints.push(ConstraintConfig::Setpoint(SetpointConstraintConfig {
                id: "setpoint".into(),
                metric,
                smoother: None,
                target: value,
                gains: match self.gains {
                    Some(Gains { kp, ki, kd }) => GainsConfig::Manual {
                        kp,
                        ki_per_s: ki,
                        kd_s: kd,
                    },
                    None => GainsConfig::Auto {
                        autotune_duration: self
                            .autotune_duration
                            .unwrap_or(GainsConfig::DEFAULT_AUTOTUNE_DURATION),
                        smoothing: GainsConfig::DEFAULT_SMOOTHING,
                    },
                },
            }));
        }

        // The bounds win over --rps, which also has a default.
        let warmup_rps = self.rps.clamp(1.0, 100.0);
        RateConfig::Adaptive {
            warmup: Some(WarmupConfig {
                rps: warmup_rps.max(self.min_rps).min(self.max_rps),
                duration: self.ramp_warmup,
            }),
            bounds: BoundsConfig {
                min_rps: self.min_rps,
                max_rps: self.max_rps,
            },
            initial_rps: None,
            constraints,
            increase: self
                .additive_increase
                .map(|increment| IncreasePolicyConfig::Additive { increment }),
            cooldown: None,
            floor: None,
            rate_change_limits: None,
        }
    }
}

fn read(path: &Path) -> Result<RateConfig> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read --rate-config {}", path.display()))?;
    let rate = serde_json::from_str(&text).map_err(|e| {
        let old = serde_json::from_str(&text).ok();
        match old.and_then(|old| explain_rate(&old)) {
            Some(explanation) => anyhow::Error::msg(explanation),
            None => e.into(),
        }
    });
    let rate = rate.with_context(|| format!("invalid --rate-config {}", path.display()))?;
    ensure!(
        RateMode::of(&rate) == RateMode::Adaptive,
        "--rate-config {}: this is no configuration for adaptive mode",
        path.display()
    );
    Ok(rate)
}

/// Latency varies by itself, so a limit for it is not enforced at the first
/// sign of trouble.
fn threshold(
    id: &str,
    metric: MetricRef,
    threshold_source: ThresholdSource,
) -> ThresholdConstraintConfig {
    let patient = is_latency(&metric);
    ThresholdConstraintConfig {
        id: id.into(),
        metric,
        smoother: None,
        class_override: None,
        threshold_source,
        persistence: if patient { 2 } else { 1 },
        self_caused_cap: patient.then_some(1.5),
        backoff: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Command {
        #[command(flatten)]
        rate: RateArgs,
    }

    fn build(args: &str) -> Result<RateConfig> {
        // '_' stands for a space inside of an argument.
        let args = std::iter::once("test").chain(args.split_whitespace());
        let args = args.map(|arg| arg.replace('_', " "));
        let config = Command::try_parse_from(args)?.rate.build()?;
        config.validate()?;
        Ok(config)
    }

    fn adaptive(args: &str) -> serde_json::Value {
        let config = build(&format!("--rate-mode adaptive {args}")).unwrap();
        serde_json::to_value(config).unwrap()
    }

    /// Without those that are always there.
    fn constraints(args: &str) -> Vec<serde_json::Value> {
        let config = adaptive(args);
        let constraints = config["constraints"].as_array().unwrap();
        let ids = |c: &&serde_json::Value| c["id"] != "timeout" && c["id"] != "inflight";
        assert_eq!(
            constraints.len() - constraints.iter().filter(ids).count(),
            2
        );
        constraints.iter().filter(ids).cloned().collect()
    }

    fn ids(args: &str) -> Vec<String> {
        let id = |c: serde_json::Value| c["id"].as_str().unwrap().to_owned();
        constraints(args).into_iter().map(id).collect()
    }

    #[test]
    fn static_and_step() {
        assert!(matches!(build("--rps 500").unwrap(), RateConfig::Static { rps } if rps == 500.0));
        let steps = build("--rate-mode step --steps 0s:100,5s:500").unwrap();
        assert!(matches!(steps, RateConfig::Step { steps } if steps.len() == 2));
        assert!(build("--rate-mode step").is_err());
        assert!(build("--rps nan").is_err());
    }

    #[test]
    fn a_signal_can_fall_when_the_rate_rises() {
        let metric = |setpoint: &str| {
            let all = constraints(&format!("--setpoint {setpoint}"));
            let is_setpoint = |c: &&serde_json::Value| c["type"] == "Setpoint";
            let found = all.iter().find(is_setpoint).unwrap();
            assert_eq!(found["target"], 20.0);
            found["metric"].clone()
        };
        for (setpoint, direction) in [
            ("external:a=20", "HigherIsWorse"),
            ("external:a=20,rises", "HigherIsWorse"),
            ("external:a=20,falls", "LowerIsWorse"),
            ("external:a_=_20_,_falls", "LowerIsWorse"),
        ] {
            let metric = metric(setpoint);
            assert_eq!(metric["direction"], direction, "{setpoint}");
            assert_eq!(metric["name"].as_str().unwrap().trim(), "a");
        }
        for wrong in ["external:a=20,sinks", "external:a=20,", "p99=20,falls"] {
            let args = format!("--rate-mode adaptive --setpoint {wrong}");
            assert!(build(&args).is_err(), "{wrong}");
        }
    }

    #[test]
    fn the_warmup_is_within_the_bounds() {
        for (args, rps) in [
            ("", 100.0),
            ("--rps 5", 10.0),
            ("--pid-max-rps 50", 50.0),
            ("--min-rps 0 --max-rps 1000", 100.0),
        ] {
            assert_eq!(adaptive(args)["warmup"]["rps"], rps, "{args}");
        }
        assert!(build("--rate-mode adaptive --max-rps nan").is_err());
    }

    #[test]
    fn a_limit_takes_the_place_of_the_default_one() {
        for (args, expected) in [
            ("", &["latency", "error_rate"][..]),
            ("--latency-limit 50", &["latency", "error_rate"]),
            ("--limit p50_<_50", &["error_rate", "limit_1"]),
            ("--limit errors<2", &["latency", "limit_1"]),
            (
                "--limit external:load<2",
                &["latency", "error_rate", "limit_1"],
            ),
            ("--latency-setpoint 50", &["error_rate", "setpoint"]),
            ("--setpoint external:load=5", &["error_rate", "setpoint"]),
            (
                "--latency-setpoint 50 --latency-limit 90 --pid-constraint p90<70",
                &["latency", "error_rate", "limit_1", "setpoint"],
            ),
        ] {
            assert_eq!(ids(args), expected, "{args}");
        }
        assert!(constraints("")[0]["threshold_from_baseline"].is_object());
        assert_eq!(constraints("--latency-limit 50")[0]["threshold"], 50.0);
        assert_eq!(constraints("--error-rate-limit 1")[1]["threshold"], 1.0);
        assert_eq!(constraints("--ramp-max-errors 7")[1]["threshold"], 7.0);
    }

    #[test]
    fn limits_for_signals_have_a_direction() {
        let limits = constraints("--limit external:load<80 --limit external:free>20");
        for (limit, name, direction, threshold) in [
            (&limits[2], "load", "HigherIsWorse", 80.0),
            (&limits[3], "free", "LowerIsWorse", 20.0),
        ] {
            assert_eq!(limit["metric"]["name"], name);
            assert_eq!(limit["metric"]["direction"], direction);
            assert_eq!(limit["threshold"], threshold);
        }
        for bad in ["p99", "p99>5", "p99<x", "p98<5", "external:<5", "p99<nan"] {
            assert!(build(&format!("--rate-mode adaptive --limit {bad}")).is_err());
        }
    }

    #[test]
    fn gains_are_tuned_or_given() {
        let gains = |args: &str| constraints(args)[1]["gains"].clone();
        let tuned = gains("--setpoint p90=5 --autotune-duration 60s");
        assert_eq!(tuned["autotune_duration"], "60s");
        let given = gains("--setpoint p90=5 --gains 0.3,0.02,0");
        assert_eq!(given["kp"], 0.3);
        assert_eq!(
            (&given["ki_per_s"], &given["kd_s"]),
            (&0.02.into(), &0.0.into())
        );
        for bad in [
            "--gains 1,2,3",
            "--autotune-duration 60s",
            "--setpoint p90=5 --gains 1,2",
            "--setpoint p90=5 --gains 1,2,3 --autotune-duration 5s",
            "--setpoint p90=5 --latency-setpoint 5",
            "--setpoint p90",
        ] {
            assert!(build(&format!("--rate-mode adaptive {bad}")).is_err());
        }
    }

    #[test]
    fn the_rate_can_grow_by_a_constant() {
        assert!(adaptive("")["increase"].is_null());
        let increase = &adaptive("--additive-increase 50")["increase"];
        assert_eq!(increase["type"], "Additive");
        assert_eq!(increase["increment"], 50.0);
        assert!(build("--rate-mode adaptive --additive-increase 0").is_err());
    }

    #[test]
    fn what_was_removed_says_what_to_use() {
        for (args, expected) in [
            ("--rate-mode pid", "--setpoint"),
            ("--rate-mode ramp", "--rate-mode adaptive"),
            ("--pid-metric p99", "--setpoint"),
            ("--pid-target -1", "--setpoint"),
            ("--pid-kp 1", "units have changed"),
            ("--pid-ki 1", "--gains"),
            ("--pid-kd 1", "--gains"),
        ] {
            let error = build(args).unwrap_err().to_string();
            assert!(error.contains("was removed"), "{args}: {error}");
            assert!(error.contains(expected), "{args}: {error}");
        }
    }
}
