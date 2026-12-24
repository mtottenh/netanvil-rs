//! Parsers for the human-readable value syntaxes used on the command line and
//! in JSON specs.
//!
//! There is exactly one parser per syntax so that a string accepted by one
//! front end means the same thing to every other. None of them panic: any
//! input that cannot be represented is a [`ParseError`].

use std::fmt::{Display, Write as _};
use std::str::FromStr;
use std::time::Duration;

use crate::distribution::{ValueDistribution, WeightedValue};

/// A value that could not be parsed. The message names the offending input.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ParseError(pub String);

impl ParseError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl From<ParseError> for crate::error::NetAnvilError {
    fn from(e: ParseError) -> Self {
        Self::Config(e.0)
    }
}

/// Parse a duration: `"500ms"`, `"30s"`, `"5m"`, `"1h"`, or a bare number of
/// seconds. Fractions are allowed (`"1.5s"`); negative, non-finite and
/// unrepresentably large values are errors.
pub fn parse_duration(s: &str) -> Result<Duration, ParseError> {
    let s = s.trim();
    // "ms" must be tried before "s" and "m".
    let (number, seconds_per_unit) = if let Some(n) = s.strip_suffix("ms") {
        (n, 1e-3)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1.0)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60.0)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3600.0)
    } else {
        (s, 1.0)
    };
    let value: f64 = number.trim().parse().map_err(|_| {
        ParseError(format!(
            "invalid duration '{s}' (expected a number with an optional ms, s, m or h suffix)"
        ))
    })?;
    if value.is_nan() || value < 0.0 {
        return Err(ParseError(format!(
            "invalid duration '{s}': must not be negative or NaN"
        )));
    }
    Duration::try_from_secs_f64(value * seconds_per_unit)
        .map_err(|_| ParseError(format!("invalid duration '{s}': value is too large")))
}

/// A duration as [`parse_duration`] reads it: seconds, with as many digits after
/// the point as it takes.
pub fn format_duration(d: Duration) -> String {
    match d.subsec_nanos() {
        0 => format!("{}s", d.as_secs()),
        nanos => {
            let nanos = format!("{nanos:09}");
            format!("{}.{}s", d.as_secs(), nanos.trim_end_matches('0'))
        }
    }
}

/// Parse a distribution. Accepts a bare integer (same as `fixed:N`),
/// `fixed:N`, `uniform:min,max`, `normal:mean,stddev`,
/// `weighted:value@weight,...`, `exponential:mean`, `lognormal:mu,sigma`,
/// `pareto:scale,shape` or `zipf:n,exponent`.
pub fn parse_distribution<T>(s: &str) -> Result<ValueDistribution<T>, ParseError>
where
    T: FromStr + PartialOrd + Display,
{
    let s = s.trim();
    let dist = match s.split_once(':') {
        None => ValueDistribution::Fixed(s.parse().map_err(|_| {
            ParseError(format!(
                "invalid distribution '{s}': expected an integer in range, 'fixed:N', \
                 'uniform:min,max', 'normal:mean,stddev', 'weighted:value@weight,...', \
                 'exponential:mean', 'lognormal:mu,sigma', 'pareto:scale,shape' or \
                 'zipf:n,exponent'"
            ))
        })?),
        Some((kind, params)) => match kind.trim().to_lowercase().as_str() {
            "fixed" => ValueDistribution::Fixed(number(params, "value", s)?),
            "uniform" => {
                let (min, max) = pair(params, "min,max", s)?;
                ValueDistribution::Uniform {
                    min: number(min, "min", s)?,
                    max: number(max, "max", s)?,
                }
            }
            "normal" => {
                let (mean, stddev) = pair(params, "mean,stddev", s)?;
                ValueDistribution::Normal {
                    mean: number(mean, "mean", s)?,
                    stddev: number(stddev, "stddev", s)?,
                }
            }
            "weighted" => ValueDistribution::Weighted(weighted_entries(params, s)?),
            "exponential" | "exp" => ValueDistribution::Exponential {
                mean: number(params, "mean", s)?,
            },
            "lognormal" | "log-normal" => {
                let (mu, sigma) = pair(params, "mu,sigma", s)?;
                ValueDistribution::LogNormal {
                    mu: number(mu, "mu", s)?,
                    sigma: number(sigma, "sigma", s)?,
                }
            }
            "pareto" => {
                let (scale, shape) = pair(params, "scale,shape", s)?;
                ValueDistribution::Pareto {
                    scale: number(scale, "scale", s)?,
                    shape: number(shape, "shape", s)?,
                }
            }
            "zipf" => {
                let (n, exponent) = pair(params, "n,exponent", s)?;
                ValueDistribution::Zipf {
                    n: number(n, "n", s)?,
                    exponent: number(exponent, "exponent", s)?,
                }
            }
            other => {
                return Err(ParseError(format!(
                    "unknown distribution '{other}' (use 'fixed', 'uniform', 'normal', \
                     'weighted', 'exponential', 'lognormal', 'pareto' or 'zipf')"
                )))
            }
        },
    };
    dist.validate()
        .map_err(|e| ParseError(format!("invalid distribution '{s}': {e}")))?;
    Ok(dist)
}

fn number<N: FromStr>(raw: &str, name: &str, whole: &str) -> Result<N, ParseError> {
    raw.trim().parse().map_err(|_| {
        ParseError(format!(
            "invalid distribution '{whole}': {name} '{}' is not a number in range",
            raw.trim()
        ))
    })
}

fn pair<'a>(params: &'a str, names: &str, whole: &str) -> Result<(&'a str, &'a str), ParseError> {
    params
        .split_once(',')
        .ok_or_else(|| ParseError(format!("invalid distribution '{whole}': expected {names}")))
}

fn weighted_entries<T: FromStr>(
    params: &str,
    whole: &str,
) -> Result<Vec<WeightedValue<T>>, ParseError> {
    params
        .split(',')
        .map(|entry| {
            let (value, weight) = entry.split_once('@').ok_or_else(|| {
                ParseError(format!(
                    "invalid distribution '{whole}': weighted entries are 'value@weight,...'"
                ))
            })?;
            Ok(WeightedValue::new(
                number(value, "value", whole)?,
                number(weight, "weight", whole)?,
            ))
        })
        .collect()
}

/// Encode bytes as lowercase hex.
pub fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Decode a hex string, ignoring whitespace between digits.
pub fn decode_hex(s: &str) -> Result<Vec<u8>, ParseError> {
    let mut digits = Vec::with_capacity(s.len());
    for (pos, c) in s.char_indices().filter(|(_, c)| !c.is_whitespace()) {
        let digit = c
            .to_digit(16)
            .ok_or_else(|| ParseError(format!("invalid hex: '{c}' at offset {pos}")))?;
        digits.push(digit as u8);
    }
    if digits.len() % 2 != 0 {
        return Err(ParseError(format!(
            "invalid hex: odd number of digits ({})",
            digits.len()
        )));
    }
    Ok(digits.chunks(2).map(|d| d[0] << 4 | d[1]).collect())
}

/// Interpret backslash escapes (`\r`, `\n`, `\t`, `\0`, `\\`, `\xHH`).
pub fn unescape_bytes(s: &str) -> Result<Vec<u8>, ParseError> {
    let mut out = Vec::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('\\') {
        out.extend_from_slice(&rest.as_bytes()[..pos]);
        rest = &rest[pos + 1..];
        let escape = rest
            .chars()
            .next()
            .ok_or_else(|| ParseError(format!("trailing backslash in '{s}'")))?;
        rest = &rest[escape.len_utf8()..];
        match escape {
            'r' => out.push(b'\r'),
            'n' => out.push(b'\n'),
            't' => out.push(b'\t'),
            '0' => out.push(0),
            '\\' => out.push(b'\\'),
            'x' => {
                let hex = rest
                    .get(..2)
                    .ok_or_else(|| ParseError(format!("\\x needs two hex digits in '{s}'")))?;
                out.extend(decode_hex(hex)?);
                rest = &rest[2..];
            }
            other => return Err(ParseError(format!("unknown escape '\\{other}' in '{s}'"))),
        }
    }
    out.extend_from_slice(rest.as_bytes());
    Ok(out)
}

/// Inverse of [`unescape_bytes`]: printable ASCII is kept, the rest escaped.
pub fn escape_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        match b {
            b'\r' => out.push_str("\\r"),
            b'\n' => out.push_str("\\n"),
            b'\t' => out.push_str("\\t"),
            b'\\' => out.push_str("\\\\"),
            b' '..=b'~' => out.push(b as char),
            _ => {
                let _ = write!(out, "\\x{b:02x}");
            }
        }
    }
    out
}

/// Serde adapter: `Vec<u8>` as a hex string.
pub(crate) mod hex_string {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::encode_hex(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        super::decode_hex(&s).map_err(serde::de::Error::custom)
    }
}

/// Serde adapter: `Vec<u8>` as base64 text, which is much smaller than a JSON
/// array of numbers. An array is accepted as well.
pub(crate) mod base64_string {
    use base64::prelude::{Engine, BASE64_STANDARD};
    use serde::de::{SeqAccess, Visitor};
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&BASE64_STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        struct Bytes;

        impl<'de> Visitor<'de> for Bytes {
            type Value = Vec<u8>;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("base64 text or an array of bytes")
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Vec<u8>, E> {
                BASE64_STANDARD
                    .decode(text)
                    .map_err(|e| E::custom(format!("invalid base64: {e}")))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u8>, A::Error> {
                let mut bytes = Vec::new();
                while let Some(byte) = seq.next_element()? {
                    bytes.push(byte);
                }
                Ok(bytes)
            }
        }

        d.deserialize_any(Bytes)
    }
}

/// Serde adapter: a list of names as one comma-separated string. A JSON array
/// is accepted as well.
pub(crate) mod comma_separated {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(items: &[String], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&items.join(","))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Either {
            Joined(String),
            List(Vec<String>),
        }
        Ok(match Either::deserialize(d)? {
            Either::Joined(s) => super::split_list(&s),
            Either::List(items) => items,
        })
    }
}

/// Split a comma-separated list, trimming entries and dropping empty ones.
pub fn split_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        for (input, expected) in [
            ("500ms", Duration::from_millis(500)),
            ("1.5s", Duration::from_millis(1500)),
            ("30s", Duration::from_secs(30)),
            ("5m", Duration::from_secs(300)),
            ("1h", Duration::from_secs(3600)),
            ("0.5h", Duration::from_secs(1800)),
            (" 60 ", Duration::from_secs(60)),
            ("0s", Duration::ZERO),
        ] {
            assert_eq!(parse_duration(input), Ok(expected), "{input}");
        }
    }

    #[test]
    fn durations_are_written_as_they_are_read() {
        for (duration, text) in [
            (Duration::ZERO, "0s"),
            (Duration::from_secs(90), "90s"),
            (Duration::from_millis(1500), "1.5s"),
            (Duration::from_millis(50), "0.05s"),
            (Duration::from_nanos(1), "0.000000001s"),
        ] {
            assert_eq!(format_duration(duration), text);
            assert_eq!(parse_duration(text).unwrap(), duration);
        }
    }

    #[test]
    fn unrepresentable_durations_are_errors() {
        for input in [
            "",
            "abc",
            "s",
            "-1s",
            "-5",
            "-1ms",
            "-0.5h",
            "nan",
            "NaNs",
            "infs",
            "1e300s",
            "inf",
            "infm",
            "1e300",
            "1e300h",
            "99999999999999999999s",
            "5d",
        ] {
            assert!(parse_duration(input).is_err(), "{input:?} must be rejected");
        }
    }

    #[test]
    fn distributions() {
        use ValueDistribution as D;
        assert_eq!(parse_distribution::<u16>("1200"), Ok(D::Fixed(1200)));
        assert_eq!(parse_distribution::<u32>("fixed:7"), Ok(D::Fixed(7)));
        assert_eq!(
            parse_distribution::<u16>("uniform:200, 1500"),
            Ok(D::Uniform {
                min: 200,
                max: 1500
            })
        );
        assert_eq!(
            parse_distribution::<u32>("normal:100,20"),
            Ok(D::Normal {
                mean: 100.0,
                stddev: 20.0
            })
        );
        assert_eq!(
            parse_distribution::<u16>("weighted:200@30,1500@70"),
            Ok(D::Weighted(vec![
                WeightedValue::new(200, 30.0),
                WeightedValue::new(1500, 70.0)
            ]))
        );
        assert_eq!(
            parse_distribution::<u32>("exp:50"),
            Ok(D::Exponential { mean: 50.0 })
        );
        assert_eq!(
            parse_distribution::<u32>("lognormal:5,0.5"),
            Ok(D::LogNormal {
                mu: 5.0,
                sigma: 0.5
            })
        );
        assert_eq!(
            parse_distribution::<u32>("pareto:10,2"),
            Ok(D::Pareto {
                scale: 10.0,
                shape: 2.0
            })
        );
        assert_eq!(
            parse_distribution::<u32>("zipf:1000,0.99"),
            Ok(D::Zipf {
                n: 1000,
                exponent: 0.99
            })
        );
    }

    #[test]
    fn invalid_distributions_are_errors() {
        for input in [
            "",
            "nocolon",
            "bogus:1",
            "-5",
            "70000",
            "fixed:70000",
            "fixed:-1",
            "uniform:5",
            "uniform:10,5",
            "normal:nan,1",
            "normal:100,-1",
            "normal:inf,1",
            "weighted:",
            "weighted:5",
            "weighted:5@0",
            "weighted:5@-1",
            "weighted:5@nan",
            "exponential:0",
            "exponential:-3",
            "lognormal:1,-1",
            "pareto:0,1",
            "pareto:1,0",
            "zipf:0,1",
            "zipf:10,-1",
            "zipf:-1,1",
        ] {
            assert!(
                parse_distribution::<u16>(input).is_err(),
                "{input:?} must be rejected"
            );
        }
    }

    #[test]
    fn hex_roundtrip_and_errors() {
        assert_eq!(decode_hex("48 65\n6C6c6f").unwrap(), b"Hello");
        assert_eq!(decode_hex("").unwrap(), b"");
        assert_eq!(encode_hex(&[0x00, 0xff, 0x0a]), "00ff0a");
        for input in ["abc", "zz", "0x41", "4\u{e9}", "\u{20ac}"] {
            assert!(decode_hex(input).is_err(), "{input:?} must be rejected");
        }
    }

    #[test]
    fn escapes_roundtrip_and_errors() {
        assert_eq!(unescape_bytes("a\\r\\n\\x00\\\\").unwrap(), b"a\r\n\0\\");
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(unescape_bytes(&escape_bytes(&all)).unwrap(), all);
        for input in ["\\", "\\q", "\\x1", "\\xzz", "\\x\u{e9}"] {
            assert!(unescape_bytes(input).is_err(), "{input:?} must be rejected");
        }
    }
}
