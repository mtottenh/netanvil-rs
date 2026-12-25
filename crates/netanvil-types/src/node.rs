use serde::{Deserialize, Serialize};

use crate::text::printable;

/// Unique identifier for a node in the cluster.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NodeId(pub String);

impl NodeId {
    /// Whether people and Prometheus can read it: it is a label of metrics and
    /// part of messages.
    pub fn check(&self) -> std::result::Result<(), String> {
        const MAX_CHARS: usize = 128;
        let Self(id) = self;
        // Another node can have made up a very long one.
        let (shown, is) = match id.char_indices().nth(MAX_CHARS) {
            Some((end, _)) => (&id[..end], "begins with"),
            None => (&id[..], "is"),
        };
        let has_name = !id.trim().is_empty() && shown == id;
        if has_name && printable(id) == *id && !id.contains(['"', '\\']) {
            return Ok(());
        }
        Err(format!(
            "a node ID needs 1 to {MAX_CHARS} characters without quotes, backslashes and line \
             breaks, but this one {is} {shown:?}"
        ))
    }
}

impl std::fmt::Display for NodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&printable(&self.0))
    }
}

/// Information about a node in the cluster.
/// Reported by agents, consumed by the leader.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NodeInfo {
    pub id: NodeId,
    /// "host:port" for the agent's API
    pub addr: String,
    /// Number of CPU cores available for load generation
    pub cores: usize,
    /// Current lifecycle state
    pub state: NodeState,
}

/// Agent lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum NodeState {
    /// Ready to accept a test.
    Idle,
    /// Currently running a test.
    Running,
    /// Test completed, results available.
    Completed,
    /// Node failed or unreachable.
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_id_can_be_a_label() {
        let check = |id: &str| NodeId(id.into()).check();
        for id in ["agent-1:9090", "Büro 3", &"x".repeat(128)] {
            assert_eq!(check(id), Ok(()));
        }
        for id in [
            "",
            " ",
            "a\"b",
            "a\\",
            "a\nb",
            "a\u{7f}",
            "a\u{202e}b",
            &"x".repeat(129),
        ] {
            assert!(check(id).is_err(), "{id:?}");
        }
        let error = check("a b\"").unwrap_err();
        assert!(error.ends_with(r#"but this one is "a b\"""#), "{error}");
        let error = check(&"\u{e4}".repeat(1000)).unwrap_err();
        let begin = format!("begins with \"{}\"", "\u{e4}".repeat(128));
        assert!(error.ends_with(&begin), "{error}");
    }
}
