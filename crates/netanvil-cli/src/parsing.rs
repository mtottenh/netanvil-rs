//! The syntax of single options.
//!
//! What JSON and the command line have in common (durations, distributions,
//! framings, ...) is defined in `netanvil_types::parse`.

use std::time::Duration;

use anyhow::{Context, Result};

pub use netanvil_types::parse::parse_duration;
use netanvil_types::parse::{parse_distribution, ParseError};
use netanvil_types::{
    HttpVersion, PluginType, ResponseSignalConfig, SchedulerConfig, SignalAggregation,
    ValueDistribution,
};

/// Check a duration, but keep it as it was written.
pub fn duration(s: &str) -> Result<String, ParseError> {
    parse_duration(s).map(|_| s.into())
}

pub fn distribution<T>(s: &str) -> Result<ValueDistribution<T>, ParseError>
where
    T: std::str::FromStr + PartialOrd + std::fmt::Display,
{
    parse_distribution(s)
}

pub fn parse_header(s: &str) -> Result<(String, String)> {
    let (name, value) = s
        .split_once(':')
        .context("header must be in 'Name: Value' format")?;
    Ok((name.trim().to_string(), value.trim().to_string()))
}

pub fn parse_scheduler(s: &str) -> Result<SchedulerConfig> {
    match s.to_lowercase().as_str() {
        "constant" | "const" => Ok(SchedulerConfig::ConstantRate),
        "poisson" => Ok(SchedulerConfig::Poisson { seed: None }),
        other => match other.strip_prefix("poisson:").map(str::parse) {
            Some(Ok(seed)) => Ok(SchedulerConfig::Poisson { seed: Some(seed) }),
            _ => anyhow::bail!("use constant, poisson or poisson:SEED with a whole number"),
        },
    }
}

/// Parse step definitions: "0s:100,5s:500,10s:200"
pub fn parse_steps(s: &str) -> Result<Vec<(Duration, f64)>> {
    let mut steps = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        let (time_str, rps_str) = part
            .split_once(':')
            .context("step must be in 'duration:rps' format (e.g. '5s:500')")?;
        let time = parse_duration(time_str.trim())?;
        let rps: f64 = rps_str.trim().parse().context("invalid RPS in step")?;
        steps.push((time, rps));
    }
    if steps.is_empty() {
        anyhow::bail!("at least one step is required");
    }
    Ok(steps)
}

#[derive(Debug, Clone, Copy)]
pub enum ConnectionPolicyName {
    KeepAlive,
    AlwaysNew,
    NoReuse,
    Mixed,
}

impl std::str::FromStr for ConnectionPolicyName {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "keepalive" | "keep-alive" => Ok(Self::KeepAlive),
            "always-new" | "new" => Ok(Self::AlwaysNew),
            "no-reuse" => Ok(Self::NoReuse),
            "mixed" => Ok(Self::Mixed),
            _ => Err("use keepalive, always-new, no-reuse or mixed"),
        }
    }
}

/// Parse a human-friendly bandwidth string into bits per second.
///
/// Accepts:
/// - "56k" or "56K" -> 56,000 bps
/// - "1m" or "1M" -> 1,000,000 bps
/// - "10m" -> 10,000,000 bps
/// - "1g" or "1G" -> 1,000,000,000 bps
/// - "56000" -> 56,000 bps (raw number)
/// - "1.5m" -> 1,500,000 bps (fractional)
pub fn parse_bandwidth(s: &str) -> Result<u64> {
    let s = s.trim();
    if s.is_empty() {
        anyhow::bail!("empty bandwidth string");
    }

    let (num_str, multiplier) = if let Some(n) = s.strip_suffix(['k', 'K']) {
        (n, 1_000u64)
    } else if let Some(n) = s.strip_suffix("kbps") {
        (n, 1_000u64)
    } else if let Some(n) = s.strip_suffix(['m', 'M']) {
        (n, 1_000_000u64)
    } else if let Some(n) = s.strip_suffix("mbps") {
        (n, 1_000_000u64)
    } else if let Some(n) = s.strip_suffix(['g', 'G']) {
        (n, 1_000_000_000u64)
    } else if let Some(n) = s.strip_suffix("gbps") {
        (n, 1_000_000_000u64)
    } else {
        (s, 1u64)
    };

    let num: f64 = num_str
        .trim()
        .parse()
        .context(format!("invalid bandwidth number: '{num_str}'"))?;
    let bps = (num * multiplier as f64) as u64;
    // Also if it is negative or not a number.
    if bps == 0 {
        anyhow::bail!("bandwidth must be > 0");
    }
    Ok(bps)
}

/// Format bandwidth in human-readable form.
pub fn format_bandwidth(bps: u64) -> String {
    if bps >= 1_000_000_000 {
        format!("{:.1} Gbps", bps as f64 / 1_000_000_000.0)
    } else if bps >= 1_000_000 {
        format!("{:.1} Mbps", bps as f64 / 1_000_000.0)
    } else if bps >= 1_000 {
        format!("{:.0} kbps", bps as f64 / 1_000.0)
    } else {
        format!("{bps} bps")
    }
}

/// Parse an HTTP version string from the CLI into an [`HttpVersion`] enum.
///
/// Accepted values: "1.1", "1", "http1" → Http1; "2", "h2" → Http2;
/// "2c", "h2c" → Http2c; "auto" → Auto.
pub fn parse_http_version(s: &str) -> Result<HttpVersion> {
    match s.to_lowercase().trim() {
        "1.1" | "1" | "http1" | "http/1.1" => Ok(HttpVersion::Http1),
        "2" | "h2" | "http2" | "http/2" => Ok(HttpVersion::Http2),
        "2c" | "h2c" | "http2c" => Ok(HttpVersion::Http2c),
        "auto" | "negotiate" => Ok(HttpVersion::Auto),
        other => anyhow::bail!(
            "unknown HTTP version: '{other}'. Use \"1.1\", \"2\", \"2c\", or \"auto\""
        ),
    }
}

/// Detect plugin type from file extension or explicit --plugin-type flag.
pub fn detect_plugin_type(path: &str, explicit: &str) -> Result<PluginType> {
    if explicit != "auto" {
        return match explicit.to_lowercase().as_str() {
            "hybrid" => Ok(PluginType::Hybrid),
            "lua" | "luajit" => Ok(PluginType::Lua),
            "wasm" => Ok(PluginType::Wasm),
            "rhai" => Ok(PluginType::Rhai),
            "js" | "v8" | "javascript" => Ok(PluginType::Js),
            other => {
                anyhow::bail!(
                    "unknown --plugin-type: {other} (use 'hybrid', 'lua', 'wasm', 'rhai', or 'js')"
                )
            }
        };
    }
    // Auto-detect from extension
    if path.ends_with(".wasm") {
        Ok(PluginType::Wasm)
    } else if path.ends_with(".lua") {
        Ok(PluginType::Lua)
    } else if path.ends_with(".rhai") {
        Ok(PluginType::Rhai)
    } else if path.ends_with(".js") {
        Ok(PluginType::Js)
    } else {
        anyhow::bail!("cannot auto-detect plugin type for '{path}'. Use --plugin-type to specify.")
    }
}

/// "Header-Name" or "Header-Name:aggregation", where aggregation is "mean"
/// (default), "max", or "last".
pub fn parse_response_signal(s: &str) -> Result<ResponseSignalConfig> {
    let (header, aggregation) = match s.rsplit_once(':') {
        None => (s, SignalAggregation::Mean),
        Some((header, name)) => {
            let aggregation = match name.to_lowercase().as_str() {
                "mean" => SignalAggregation::Mean,
                "max" => SignalAggregation::Max,
                "last" => SignalAggregation::Last,
                _ => anyhow::bail!("unknown aggregation '{name}' (use mean, max or last)"),
            };
            (header, aggregation)
        }
    };
    Ok(ResponseSignalConfig {
        header: header.into(),
        signal_name: None,
        aggregation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_types() {
        for (path, explicit, expected) in [
            ("a.lua", "auto", PluginType::Lua),
            ("a.lua", "hybrid", PluginType::Hybrid),
            ("a.wasm", "auto", PluginType::Wasm),
            ("a.rhai", "auto", PluginType::Rhai),
            ("a.txt", "rhai", PluginType::Rhai),
            ("a.js", "auto", PluginType::Js),
            ("a.txt", "JS", PluginType::Js),
        ] {
            let detected = detect_plugin_type(path, explicit).unwrap();
            assert_eq!(detected, expected, "{path} {explicit}");
        }
        assert!(detect_plugin_type("a.txt", "auto").is_err());
        assert!(detect_plugin_type("a.lua", "ruby").is_err());
    }

    #[test]
    fn parse_header_valid() {
        let (name, value) = parse_header("Content-Type: application/json").unwrap();
        assert_eq!(name, "Content-Type");
        assert_eq!(value, "application/json");
    }

    #[test]
    fn parse_header_invalid() {
        assert!(parse_header("no-colon-here").is_err());
    }

    #[test]
    fn parse_scheduler_variants() {
        assert!(matches!(
            parse_scheduler("constant").unwrap(),
            SchedulerConfig::ConstantRate
        ));
        assert!(matches!(
            parse_scheduler("poisson").unwrap(),
            SchedulerConfig::Poisson { .. }
        ));
        assert!(matches!(
            parse_scheduler("poisson:7").unwrap(),
            SchedulerConfig::Poisson { seed: Some(7) }
        ));
        for bad in ["invalid", "poisson:", "poisson:x", "constant:7"] {
            assert!(parse_scheduler(bad).is_err());
        }
    }

    #[test]
    fn parse_steps_valid() {
        let steps = parse_steps("0s:100,5s:500,10s:200").unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0], (Duration::from_secs(0), 100.0));
        assert_eq!(steps[1], (Duration::from_secs(5), 500.0));
        assert_eq!(steps[2], (Duration::from_secs(10), 200.0));
    }

    #[test]
    fn parse_steps_with_ms() {
        let steps = parse_steps("0s:50, 500ms:200").unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[1].0, Duration::from_millis(500));
    }

    #[test]
    fn parse_steps_invalid() {
        assert!(parse_steps("not-a-step").is_err());
        assert!(parse_steps("").is_err());
    }

    #[test]
    fn bandwidths() {
        for (text, bps) in [
            ("56k", 56_000),
            ("1.5m", 1_500_000),
            ("1G", 1_000_000_000),
            ("9600", 9_600),
        ] {
            assert_eq!(parse_bandwidth(text).unwrap(), bps, "{text}");
        }
        for bad in ["", "0", "-5k", "nan", "k", "5x"] {
            assert!(parse_bandwidth(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn response_signals() {
        let signal = parse_response_signal("X-Load:max").unwrap();
        assert_eq!(signal.header, "X-Load");
        assert!(matches!(signal.aggregation, SignalAggregation::Max));
        let signal = parse_response_signal("X-Load").unwrap();
        assert!(matches!(signal.aggregation, SignalAggregation::Mean));
        assert!(parse_response_signal("X-Load:median").is_err());
    }
}
