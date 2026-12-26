//! Identity and state of the tests of a leader.

use std::time::SystemTime;

use netanvil_serve::{timestamp, Permission, Who};
use netanvil_types::TestConfig;
use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Test ID
// ---------------------------------------------------------------------------

/// Unique identifier for a test run.
///
/// Format: `t-YYYYMMDD-HHMMSS-XXXXXXXX` where the end is 8 random hex
/// characters. Releases up to 0.1.36 had 4 of them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
pub struct TestId(pub String);

impl TestId {
    /// Generate a new test ID from the current wall-clock time. Two IDs from the
    /// same second can be equal, however unlikely that is.
    pub fn generate() -> Self {
        let now = timestamp(SystemTime::now());
        let now = now.replace(['-', ':', 'Z'], "").replace('T', "-");
        let random = netanvil_proto::cluster::random_id();
        Self(format!("t-{now}-{}", &random[..8]))
    }

    /// Whether a leader could have made this one.
    pub(crate) fn has_the_form(id: &str) -> bool {
        let parts: Vec<_> = id.split('-').collect();
        let ["t", day, time, random] = parts[..] else {
            return false;
        };
        let is_random = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
        matches!((day.len(), time.len(), random.len()), (8, 6, 4 | 8))
            && [day, time].concat().bytes().all(|b| b.is_ascii_digit())
            && random.bytes().all(is_random)
    }
}

impl std::fmt::Display for TestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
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
    /// The first things that were changed while it was running. Of all signals, only
    /// some are there, and of those with the same name from the same client only the
    /// first one. Not in the list of all tests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<Change>,
    /// How many more changes there were. A signal that is among them does not count
    /// again. The audit log has them all.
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
pub(crate) fn plugin_sha256(config: &TestConfig) -> Option<String> {
    let hash = digest(&SHA256, &config.plugin.as_ref()?.source);
    Some(hash.as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

/// So much of what a client has sent shows what it was.
const LONGEST_CHANGE: usize = 200;

/// How a change begins that is a signal.
const SIGNAL: &str = "signal ";

impl TestInfo {
    /// How many changes are kept with a test. It may run for days, with a program that
    /// changes it every second. The documentation gives this and the next one, and is
    /// tested with them.
    pub const KEPT_CHANGES: usize = 100;

    /// How many of them can be signals. A program can send any number of different ones,
    /// and what people do has to be seen nevertheless.
    pub const KEPT_SIGNALS: usize = 20;

    /// A new test, which waits for its turn.
    pub(crate) fn queued(id: TestId, config_summary: String) -> Self {
        Self {
            id,
            status: TestStatus::Queued,
            created_at: timestamp(SystemTime::now()),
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
                at: timestamp(SystemTime::now()),
                by: by.clone(),
                what: what.chars().take(LONGEST_CHANGE).collect(),
            });
        } else {
            self.changes_left_out += 1;
        }
    }

    /// Same, for a signal, which a program sends every few seconds.
    pub(crate) fn got_signal(&mut self, by: &Who, name: &str) {
        let what = format!("{SIGNAL}{name}");
        let same = |c: &Change| c.by == *by && what.chars().take(LONGEST_CHANGE).eq(c.what.chars());
        if self.changes.iter().any(same) {
            return;
        }
        let signals = self.changes.iter().filter(|c| c.what.starts_with(SIGNAL));
        match signals.count() < Self::KEPT_SIGNALS {
            true => self.changed(by, &what),
            false => self.changes_left_out += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_id_format() {
        let TestId(id) = TestId::generate();
        let form: String = id
            .chars()
            .take(18)
            .map(|c| if c.is_ascii_digit() { '0' } else { c })
            .collect();
        assert_eq!(
            (form.as_str(), id.len()),
            ("t-00000000-000000-", 26),
            "{id}"
        );
        assert!(TestId::has_the_form(&id));
    }

    #[test]
    fn not_everything_with_a_t_is_an_id() {
        for (id, expected) in [
            ("t-20261226-104146-d4173887", true),
            ("t-20261130-093000-9f3c", true),
            ("T-20261226-104146-d4173887", false),
            ("t-20261226-104146-D4173887", false),
            ("t-20261226-104146-d417388", false),
            ("t-20261226-104146-d41738870", false),
            ("t-20261226-104146-d417388g", false),
            ("t-20261226-10414a-d4173887", false),
            ("t-2026122-1041460-d4173887", false),
            ("t-20261226-104146", false),
            ("t-20261226-104146-d4173887-1", false),
            ("x-20261226-104146-d4173887", false),
            ("t-1", false),
            ("t-shirts", false),
            ("", false),
        ] {
            assert_eq!(TestId::has_the_form(id), expected, "{id:?}");
        }
    }
}
