//! How long certificates are valid.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use netanvil_serve::Kind;

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

/// A number of days, hours or minutes, written like `30d`, `12h` or `90m`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Lifetime(Duration);

impl Lifetime {
    /// Of a CA of ours. Another one means new files on every machine.
    pub const CA: Self = Self::days(5 * 365);

    /// By how much a certificate begins in the past, for machines whose clock is slow.
    pub const HEAD_START: Self = Self(Duration::from_secs(5 * MINUTE));

    /// How long before the end of a certificate it is time for the next one. For a short
    /// life, it is the last third of that.
    pub const LAST_DAYS: Self = Self::days(30);

    /// Of the certificate of an owner of this kind, if the CA of the cluster
    /// signs it. This is the usual life and the longest one.
    pub const fn longest(kind: Kind) -> Self {
        match kind {
            // Its key does not give any rights.
            Kind::Agent => Self::days(365),
            // With one of these keys somebody can use every agent, and with the other one
            // get the tests that users send to a leader, with what is secret in them.
            Kind::Leader | Kind::Server => Self::days(90),
            // A shorter one would mean to visit the administrator every day.
            Kind::Metrics | Kind::Viewer | Kind::Signal | Kind::Submitter | Kind::Operator => {
                Self::days(30)
            }
        }
    }

    /// Of a certificate that the owner has got by logging in at a leader, or
    /// `None` for those who cannot do that.
    pub const fn by_login(kind: Kind) -> Option<Self> {
        match kind {
            // Agents do not trust those who have logged in, and nobody can log in
            // as a server.
            Kind::Agent | Kind::Server | Kind::Leader => None,
            // One login a day.
            Kind::Viewer | Kind::Operator => Some(Self::hours(24)),
            // Longer than nearly every job.
            Kind::Submitter => Some(Self::hours(8)),
            // They have a timer for it, and somebody has to notice if it fails.
            Kind::Metrics | Kind::Signal => Some(Self::days(30)),
        }
    }

    const fn days(days: u64) -> Self {
        Self::hours(24 * days)
    }

    const fn hours(hours: u64) -> Self {
        Self(Duration::from_secs(hours * HOUR))
    }

    /// The life of a certificate for which somebody wants this one, which can be
    /// shorter than the longest, but not longer.
    pub(crate) fn of(kind: Kind, wanted: Option<Self>) -> Result<Self, String> {
        let longest = Self::longest(kind);
        match wanted {
            Some(wanted) if wanted > longest => Err(format!(
                "a certificate of kind {kind} is valid for {longest} at most, not for {wanted}"
            )),
            Some(wanted) => Ok(wanted),
            None => Ok(longest),
        }
    }

    pub fn as_duration(self) -> Duration {
        self.0
    }
}

impl FromStr for Lifetime {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let seconds = [('d', DAY), ('h', HOUR), ('m', MINUTE)]
            .into_iter()
            .find_map(|(unit, seconds)| {
                let number = text.strip_suffix(unit)?;
                // `parse` would allow a plus.
                let digits = number.bytes().all(|b| b.is_ascii_digit());
                let number: u64 = number.parse().ok().filter(|n| digits && *n > 0)?;
                number.checked_mul(seconds)
            });
        seconds
            .map(|seconds| Self(Duration::from_secs(seconds)))
            .ok_or_else(|| {
                format!("{text:?} is not a lifetime: write a number of days, hours or minutes, such as 30d, 12h or 90m")
            })
    }
}

impl fmt::Display for Lifetime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let seconds = self.0.as_secs();
        let (number, unit) = match seconds {
            _ if seconds.is_multiple_of(DAY) => (seconds / DAY, "day"),
            _ if seconds.is_multiple_of(HOUR) => (seconds / HOUR, "hour"),
            _ => (seconds / MINUTE, "minute"),
        };
        let plural = if number == 1 { "" } else { "s" };
        write!(f, "{number} {unit}{plural}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lifetime_has_a_number_and_a_unit() {
        for (text, seconds, shown) in [
            ("30d", 30 * DAY, "30 days"),
            ("1d", DAY, "1 day"),
            ("24h", DAY, "1 day"),
            ("12h", 12 * HOUR, "12 hours"),
            ("90m", 90 * MINUTE, "90 minutes"),
            ("60m", HOUR, "1 hour"),
        ] {
            let lifetime: Lifetime = text.parse().unwrap();
            assert_eq!(lifetime.as_duration().as_secs(), seconds, "{text}");
            assert_eq!(lifetime.to_string(), shown);
        }
        for bad in [
            "",
            "d",
            "12",
            "0h",
            "-1d",
            "+1d",
            "1.5h",
            "1 h",
            " 1h",
            "1h ",
            "1h30m",
            "10s",
            "1y",
            "1w",
            "ten days",
            "99999999999999999999d",
            "999999999999999999d",
        ] {
            assert!(bad.parse::<Lifetime>().is_err(), "{bad}");
        }
    }

    #[test]
    fn a_life_can_only_be_shortened() {
        for kind in Kind::ALL {
            let longest = Lifetime::longest(*kind);
            assert_eq!(Lifetime::of(*kind, None), Ok(longest));
            assert_eq!(Lifetime::of(*kind, Some(longest)), Ok(longest));
            let hour = "1h".parse().unwrap();
            assert_eq!(Lifetime::of(*kind, Some(hour)), Ok(hour));
            let longer = Lifetime(longest.0 + Duration::from_secs(MINUTE));
            let error = Lifetime::of(*kind, Some(longer)).unwrap_err();
            assert!(error.contains(&format!("{longest} at most")), "{error}");
        }
    }

    /// What was decided. The program gets it from `longest`.
    #[test]
    fn who_gets_which_life() {
        let days = |kind| Lifetime::longest(kind).as_duration().as_secs() / DAY;
        assert_eq!(days(Kind::Agent), 365);
        assert_eq!(days(Kind::Server), 90);
        assert_eq!(days(Kind::Leader), 90);
        assert_eq!(Lifetime::CA.as_duration().as_secs() / DAY, 5 * 365);
        assert_eq!(Lifetime::HEAD_START.as_duration().as_secs(), 5 * MINUTE);
        for person in [Kind::Viewer, Kind::Submitter, Kind::Operator] {
            assert_eq!(days(person), 30);
        }
        for program in [Kind::Metrics, Kind::Signal] {
            assert_eq!(days(program), 30);
        }

        let hours = |kind| Some(Lifetime::by_login(kind)?.as_duration().as_secs() / HOUR);
        assert_eq!(hours(Kind::Viewer), Some(24));
        assert_eq!(hours(Kind::Operator), Some(24));
        assert_eq!(hours(Kind::Submitter), Some(8));
        assert_eq!(hours(Kind::Metrics), Some(30 * 24));
        assert_eq!(hours(Kind::Signal), Some(30 * 24));
        for nobody in [Kind::Agent, Kind::Server, Kind::Leader] {
            assert_eq!(hours(nobody), None);
        }
    }
}
