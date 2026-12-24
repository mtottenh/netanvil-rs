//! Identity and state of the tests of a leader.

use std::time::SystemTime;

use netanvil_serve::{Permission, Who};
pub use netanvil_types::spec::*;
use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Test ID
// ---------------------------------------------------------------------------

/// Unique identifier for a test run.
///
/// Format: `t-YYYYMMDD-HHMMSS-XXXX` where XXXX is 4 random hex chars.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
pub struct TestId(pub String);

impl TestId {
    /// Generate a new test ID from the current wall-clock time. Two IDs from the
    /// same second can be equal.
    pub fn generate() -> Self {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let secs = now.as_secs();

        // Convert to UTC date/time components (no chrono dependency).
        let (y, m, d, hh, mm, ss) = secs_to_utc(secs);
        let random = netanvil_proto::cluster::random_id();

        Self(format!(
            "t-{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}-{}",
            &random[..4]
        ))
    }
}

impl std::fmt::Display for TestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Convert unix timestamp to (year, month, day, hour, minute, second) in UTC.
fn secs_to_utc(secs: u64) -> (u64, u64, u64, u64, u64, u64) {
    let ss = secs % 60;
    let total_mins = secs / 60;
    let mm = total_mins % 60;
    let total_hours = total_mins / 60;
    let hh = total_hours % 24;
    let mut days = total_hours / 24;

    // Compute year from days since epoch (1970-01-01).
    let mut year = 1970u64;
    loop {
        let days_in_year = if is_leap(year) { 366 } else { 365 };
        if days < days_in_year {
            break;
        }
        days -= days_in_year;
        year += 1;
    }

    // Compute month and day.
    let leap = is_leap(year);
    let month_days: [u64; 12] = if leap {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    let mut month = 1u64;
    for &md in &month_days {
        if days < md {
            break;
        }
        days -= md;
        month += 1;
    }

    (year, month, days + 1, hh, mm, ss)
}

fn is_leap(y: u64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

// ---------------------------------------------------------------------------
// Test entry (shared state for the test queue)
// ---------------------------------------------------------------------------

/// Status of a test in the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TestStatus {
    Queued,
    Starting,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl TestStatus {
    /// Whether the test is over.
    pub fn is_final(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

impl std::fmt::Display for TestStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Queued => write!(f, "queued"),
            Self::Starting => write!(f, "starting"),
            Self::Running => write!(f, "running"),
            Self::Completed => write!(f, "completed"),
            Self::Failed => write!(f, "failed"),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

/// Metadata for a test visible in listings.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct TestInfo {
    pub id: TestId,
    pub status: TestStatus,
    pub created_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub config_summary: String,
    /// Whose test it is. Those of older releases belong to nobody.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_by: Option<Who>,
    /// Who has cancelled it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_by: Option<Who>,
    /// What was changed while it was running. Of the signals with the same name
    /// from the same client only the first. Not in the list of all tests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<Change>,
    /// How many more changes there were. The audit log has them all.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub changes_left_out: u64,
    /// Which plugin generates its requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_sha256: Option<String>,
    /// Why the test failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Whether that is a mistake in the test itself, which the agents noticed
    /// before they sent anything.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub invalid: bool,
    /// Why the final state of the test, with its result, could not be stored.
    /// They are only known until the leader ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_stored: Option<String>,
}

/// Something that somebody has done to a running test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Change {
    pub at: String,
    pub by: Who,
    /// For people to read.
    pub what: String,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Which plugin a test has. The same as `sha256sum` says about its file.
pub(crate) fn plugin_sha256(spec: &TestSpec) -> Option<String> {
    let hash = digest(&SHA256, &spec.plugin.as_ref()?.source);
    Some(hash.as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

/// So much of what a client has sent shows what it was.
const LONGEST_CHANGE: usize = 200;

impl TestInfo {
    /// How many changes are kept with a test. It may run for days, with a program that
    /// changes it every second. The documentation gives this, and is tested with it.
    pub const KEPT_CHANGES: usize = 100;

    /// A new test, which waits for its turn.
    pub(crate) fn queued(id: TestId, config_summary: String) -> Self {
        Self {
            id,
            status: TestStatus::Queued,
            created_at: format_timestamp(SystemTime::now()),
            started_at: None,
            completed_at: None,
            config_summary,
            submitted_by: None,
            stopped_by: None,
            changes: Vec::new(),
            changes_left_out: 0,
            plugin_sha256: None,
            error: None,
            invalid: false,
            not_stored: None,
        }
    }

    /// What somebody needs to control this test, and to see everything in it.
    pub fn needs(&self, who: &Who) -> Permission {
        match &self.submitted_by {
            Some(owner) if owner.is(who) => Permission::ControlOwnTests,
            _ => Permission::ControlAnyTest,
        }
    }

    pub(crate) fn changed(&mut self, by: &Who, what: &str) {
        if self.changes.len() < Self::KEPT_CHANGES {
            self.changes.push(Change {
                at: format_timestamp(SystemTime::now()),
                by: by.clone(),
                what: what.chars().take(LONGEST_CHANGE).collect(),
            });
        } else {
            self.changes_left_out += 1;
        }
    }

    /// Same, for something that a program does every few seconds.
    pub(crate) fn keeps_changing(&mut self, by: &Who, what: &str) {
        let same = |c: &Change| c.by == *by && what.chars().take(LONGEST_CHANGE).eq(c.what.chars());
        let is_known = self.changes.iter().any(same);
        if !is_known && self.changes.len() < Self::KEPT_CHANGES {
            self.changed(by, what);
        }
    }
}

/// ISO 8601 timestamp from SystemTime (no chrono dependency).
pub fn format_timestamp(t: SystemTime) -> String {
    let secs = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (y, mo, d, h, mi, s) = secs_to_utc(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn test_id_format() {
        let id = TestId::generate();
        assert!(id.0.starts_with("t-"), "got: {}", id.0);
        assert_eq!(id.0.len(), 22, "got: {}", id.0); // t-YYYYMMDD-HHMMSS-XXXX
    }

    #[test]
    fn test_format_timestamp() {
        // 2026-01-01T00:00:00Z = 1767225600
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1767225600);
        assert_eq!(format_timestamp(t), "2026-01-01T00:00:00Z");
    }

    #[test]
    fn test_secs_to_utc_epoch() {
        assert_eq!(secs_to_utc(0), (1970, 1, 1, 0, 0, 0));
    }

    #[test]
    fn test_secs_to_utc_known_date() {
        // 2024-02-29T12:30:45Z (leap year) = 1709209845
        let (y, m, d, h, mi, s) = secs_to_utc(1709209845);
        assert_eq!((y, m, d, h, mi, s), (2024, 2, 29, 12, 30, 45));
    }
}
