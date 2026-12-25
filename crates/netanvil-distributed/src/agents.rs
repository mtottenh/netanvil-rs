//! The agents as a leader sees them, during its tests and between them.
//!
//! They get the list of revoked certificates from their leaders. So whoever has a copy of
//! the key of a leader cannot use them any more once its certificate has been revoked.

use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use futures::future::join_all;
use netanvil_proto::cluster::{NodeDescription, RevocationList, RevocationLists, RevokedRequest};
use netanvil_types::text::printable;
use netanvil_types::{NodeId, NodeState};

use crate::client::{AgentCertificate, NodeClient, NodeError};

/// Limit for requests before and after an agent has a lease.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a leader without a test looks at its agents, and one with a test at whether
/// they have its lists of revoked certificates. The documentation gives this, and is
/// tested with it.
pub const LOOK_AGAIN: Duration = Duration::from_secs(60);

/// An agent as the leader last saw it.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentStatus {
    /// The address if the agent has never answered.
    pub id: NodeId,
    /// Where the leader reaches the agent.
    pub addr: String,
    /// What it has shown there.
    pub certificate: Option<AgentCertificate>,
    pub cores: usize,
    /// `None` if it does not answer.
    pub state: Option<NodeState>,
    pub last_seen: Option<SystemTime>,
    /// Why this leader cannot use it.
    pub error: Option<String>,
    /// What the agent knows about certificates that have been revoked.
    pub revocation_lists: RevocationLists,
    /// What people have to know about these lists.
    pub about_lists: Option<String>,
}

/// What an agent has said about itself.
#[derive(Debug)]
pub(crate) struct Look {
    pub description: NodeDescription,
    about_lists: Option<String>,
}

/// Ask an agent who it is. It then also refuses the certificates that this leader
/// refuses.
pub(crate) async fn look(client: &impl NodeClient, addr: &str) -> Result<Look, NodeError> {
    let mut description = within(REQUEST_TIMEOUT, client.describe(addr)).await?;
    let about_lists = match description.check_version() {
        Ok(()) => {
            let theirs = &mut description.revocation_lists;
            share_lists(client, addr, theirs, REQUEST_TIMEOUT).await
        }
        // Who knows what it would make of them.
        Err(_) => None,
    };
    Ok(Look {
        description,
        about_lists,
    })
}

/// Look at all of them at once.
pub(crate) async fn look_at(
    client: &impl NodeClient,
    addrs: &[String],
) -> Vec<Result<Look, NodeError>> {
    join_all(addrs.iter().map(|addr| look(client, addr))).await
}

/// Give an agent the lists of revoked certificates of this leader if it goes by others.
/// `theirs` are those of the agent. Returns what people have to know.
pub(crate) async fn share_lists(
    client: &impl NodeClient,
    addr: &str,
    theirs: &mut RevocationLists,
    limit: Duration,
) -> Option<String> {
    let (own, lists) = client.revocation_lists();
    differing(&own, theirs).next()?;
    let request = RevokedRequest { lists };
    match within(limit, client.revoke(addr, &request)).await {
        Ok(answer) => *theirs = answer.revocation_lists,
        Err(e) => {
            return Some(format!(
                "cannot be told which certificates have been revoked, and may still accept \
                 them: {e}"
            ))
        }
    }
    let Some((own, theirs)) = differing(&own, theirs).next() else {
        tracing::info!("the agent at {addr} has got the list of revoked certificates");
        return None;
    };
    let describe = |list: &RevocationList| {
        let known = [&list.number, &list.issued].map(|known| known.as_deref().unwrap_or("none"));
        format!("{} of {}", printable(known[0]), printable(known[1]))
    };
    Some(format!(
        "has another list of what the CA {} has revoked: number {}, and this leader has number {}. \
         Copy the newest crl.pem from where the CA is to the machine of this leader, or it may \
         trust agents whose certificates have been revoked",
        printable(&own.ca),
        describe(theirs),
        describe(own)
    ))
}

/// The lists of this leader that an agent should have, but has not, beside those that it
/// has. If it does not trust a CA, it needs no list of it.
fn differing<'a>(
    own: &'a [RevocationList],
    theirs: &'a [RevocationList],
) -> impl Iterator<Item = (&'a RevocationList, &'a RevocationList)> {
    let own = own.iter().filter(|own| own.number.is_some());
    // Several CAs can have the same name.
    let own = own.filter(|own| !theirs.contains(own));
    own.filter_map(|own| Some((own, theirs.iter().find(|theirs| theirs.ca == own.ca)?)))
}

impl AgentStatus {
    /// Before an agent has answered for the first time.
    fn unknown(addr: &str) -> Self {
        Self {
            id: NodeId(addr.into()),
            addr: addr.into(),
            certificate: None,
            cores: 0,
            state: None,
            last_seen: None,
            error: None,
            revocation_lists: Vec::new(),
            about_lists: None,
        }
    }

    /// What people have to know about it, beside why it cannot be used.
    pub fn warnings(&self) -> impl Iterator<Item = &String> {
        self.about_lists.iter()
    }

    /// Take over what the agent has said now. What it does not say any more is still
    /// known.
    fn update(&mut self, look: &Result<Look, NodeError>, certificate: Option<AgentCertificate>) {
        self.certificate = certificate.or(self.certificate.take());
        let look = match look {
            Ok(look) => look,
            Err(e) => {
                self.state = None;
                self.error = Some(e.to_string());
                return;
            }
        };
        let description = &look.description;
        self.id = description.node.id.clone();
        self.cores = description.node.cores;
        self.state = Some(description.node.state);
        self.last_seen = Some(SystemTime::now());
        self.error = description.check_version().err();
        self.set_lists(
            description.revocation_lists.clone(),
            look.about_lists.clone(),
        );
    }

    pub(crate) fn set_lists(&mut self, lists: RevocationLists, about_lists: Option<String>) {
        self.revocation_lists = lists;
        if let Some(why) = about_lists
            .as_ref()
            .filter(|_| about_lists != self.about_lists)
        {
            tracing::warn!("{self}: {why}");
        }
        self.about_lists = about_lists;
    }
}

impl std::fmt::Display for AgentStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "agent {} ({})", self.id, self.addr)
    }
}

/// Take over what a look at each of the agents at `addrs` has shown.
pub(crate) fn update(
    agents: &Mutex<Vec<AgentStatus>>,
    client: &impl NodeClient,
    addrs: &[String],
    looks: &[Result<Look, NodeError>],
) {
    let mut agents = agents.lock().unwrap();
    let mut before = std::mem::take(&mut *agents);
    for (addr, look) in addrs.iter().zip(looks) {
        let known = before.iter().position(|agent| agent.addr == *addr);
        let mut agent = match known {
            Some(i) => before.swap_remove(i),
            None => AgentStatus::unknown(addr),
        };
        agent.update(look, client.certificate(addr));
        agents.push(agent);
    }
}

/// The same between tests, when nobody else would say that an agent cannot be used.
pub(crate) async fn look_after(
    agents: &Mutex<Vec<AgentStatus>>,
    client: &impl NodeClient,
    addrs: &[String],
) {
    let looks = look_at(client, addrs).await;
    let errors = |agents: &Mutex<Vec<AgentStatus>>| {
        let agents = agents.lock().unwrap();
        let errors = agents
            .iter()
            .map(|agent| (agent.addr.clone(), agent.error.clone()));
        errors.collect::<Vec<_>>()
    };
    let before = errors(agents);
    update(agents, client, addrs, &looks);
    for (addr, error) in errors(agents) {
        let before = before.iter().find(|(a, _)| *a == addr);
        let before = before.and_then(|(_, error)| error.as_ref());
        match &error {
            Some(error) if before != Some(error) => {
                tracing::warn!("the agent at {addr} cannot be used: {error}")
            }
            None if before.is_some() => tracing::info!("the agent at {addr} can be used again"),
            _ => {}
        }
    }
}

pub(crate) async fn within<T>(
    limit: Duration,
    answer: impl Future<Output = Result<T, NodeError>>,
) -> Result<T, NodeError> {
    tokio::time::timeout(limit, answer)
        .await
        .unwrap_or_else(|_| Err(NodeError::NoAnswer(format!("no answer within {limit:?}"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only what it says about the past is kept: a new process does not know it.
    #[test]
    fn an_agent_that_does_not_answer_is_still_known() {
        let mut agent = AgentStatus::unknown("10.0.0.2:7070");
        let refused = || Err(NodeError::NoAnswer("connection refused".into()));
        agent.update(&refused(), None);
        assert_eq!((agent.state, agent.last_seen), (None, None));
        assert_eq!(agent.error.as_deref(), Some("connection refused"));
        assert_eq!(agent.id.0, "10.0.0.2:7070");

        agent.last_seen = Some(SystemTime::UNIX_EPOCH);
        agent.set_lists(Vec::new(), Some("has another list".into()));
        let before = agent.clone();
        agent.update(&refused(), None);
        assert_eq!(agent, before);
        let warnings: Vec<_> = agent.warnings().collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }
}
