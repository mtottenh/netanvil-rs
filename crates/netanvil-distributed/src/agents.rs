//! The agents as a leader sees them, during its tests and between them.
//!
//! Whoever has a copy of the key of a leader looks like that leader. So an agent tells
//! who has used it last, which can show that there is such a copy, and it gets the list
//! of revoked certificates from its leaders, which makes the copy useless.

use std::cmp::Reverse;
use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use futures::future::join_all;
use netanvil_proto::cluster::{
    LastUse, NodeDescription, RevocationList, RevocationLists, RevokedRequest, TestRef, MAX_LEADERS,
};
use netanvil_serve::timestamp;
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
    /// The last test of each leader, as far as it has said so. The latest comes first.
    pub last_uses: Vec<PastUse>,
    /// How often this leader has noticed that somebody else uses its name there.
    pub unknown_uses: u64,
    /// What the agent knows about certificates that have been revoked.
    pub revocation_lists: RevocationLists,
    /// What people have to know about these lists.
    pub about_lists: Option<String>,
}

/// How an agent was used.
#[derive(Debug, Clone, PartialEq)]
pub struct PastUse {
    pub said: LastUse,
    /// When that was, by the clock of this leader. It was not earlier.
    pub at: SystemTime,
    /// If somebody else seems to use the name of this leader.
    pub warning: Option<String>,
}

/// What a leader knows about its own use of the agents. To them, somebody with a copy of
/// its key looks the same.
pub trait Memory {
    /// Whether this leader has brought that to the agent at `addr`. `None` if it does not
    /// know. `at` is when that was, a little too early rather than too late.
    fn is_own(&self, addr: &str, said: &LastUse, at: SystemTime) -> Option<bool>;

    /// How each of the agents at `addrs` calls the last use by this leader, if that is
    /// known. From now on it is not, as this leader may have used one without getting to
    /// know that.
    fn forget(&self, addrs: &[String]) -> Vec<Option<String>>;

    /// This is how the agents at these addresses call the last use by this leader.
    fn remember(&self, uses: Vec<(String, String)>);
}

/// For a leader that stores nothing.
pub struct NoMemory;

impl Memory for NoMemory {
    fn is_own(&self, _: &str, _: &LastUse, _: SystemTime) -> Option<bool> {
        None
    }

    fn forget(&self, addrs: &[String]) -> Vec<Option<String>> {
        vec![None; addrs.len()]
    }

    fn remember(&self, _: Vec<(String, String)>) {}
}

/// What an agent has said about itself.
#[derive(Debug)]
pub(crate) struct Look {
    pub description: NodeDescription,
    /// By the clock of this leader, before the agent was asked.
    asked: SystemTime,
    about_lists: Option<String>,
}

/// Ask an agent who it is. It then also refuses the certificates that this leader
/// refuses.
pub(crate) async fn look(client: &impl NodeClient, addr: &str) -> Result<Look, NodeError> {
    let asked = SystemTime::now();
    let mut description = within(REQUEST_TIMEOUT, client.describe(addr)).await?;
    let version = description.check_version();
    if let Err(problem) = description.check() {
        return Err(NodeError::NoAnswer(version.err().unwrap_or(problem)));
    }
    let about_lists = match version {
        Ok(()) => {
            let theirs = &mut description.revocation_lists;
            share_lists(client, addr, theirs, None, REQUEST_TIMEOUT).await
        }
        // Who knows what it would make of them.
        Err(_) => None,
    };
    Ok(Look {
        description,
        asked,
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
/// `theirs` are those of the agent, and `test` is the one of this leader that it runs.
/// Returns what people have to know.
pub(crate) async fn share_lists(
    client: &impl NodeClient,
    addr: &str,
    theirs: &mut RevocationLists,
    test: Option<TestRef>,
    limit: Duration,
) -> Option<String> {
    let (own, lists) = client.revocation_lists();
    if differing(&own, theirs).next().is_none() {
        return without_list(&own, theirs);
    }
    let request = RevokedRequest { test, lists };
    let answer = within(limit, client.revoke(addr, &request)).await;
    let checked = answer.and_then(|answer| match answer.check() {
        Ok(()) => Ok(answer),
        Err(problem) => Err(NodeError::NoAnswer(problem)),
    });
    match checked {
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
        return without_list(&own, theirs);
    };
    if theirs.number.is_none() {
        return Some(format!(
            "has no list of what the CA {} has revoked, and does not take that of this leader. \
             Put it into the crl.pem on that machine, or it accepts certificates that have been \
             revoked",
            printable(&own.ca)
        ));
    }
    let describe = |list: &RevocationList| {
        let known = [&list.number, &list.issued].map(|known| known.as_deref().unwrap_or("none"));
        format!("{} of {}", printable(known[0]), printable(known[1]))
    };
    Some(format!(
        "has another list of what the CA {} has revoked: number {}, and this leader has number {}. \
         Copy the newest crl.pem from where the CA is to both machines, or one of them may accept \
         certificates that have been revoked",
        printable(&own.ca),
        describe(theirs),
        describe(own)
    ))
}

/// What to say if neither has a list of a CA that both go by: then nobody can revoke
/// anything of it.
fn without_list(own: &[RevocationList], theirs: &[RevocationList]) -> Option<String> {
    let has_none = |list: &RevocationList, ca: &str| list.ca == ca && list.number.is_none();
    let mut missing = theirs.iter().filter(|theirs| theirs.number.is_none());
    let missing = missing.find(|theirs| own.iter().any(|own| has_none(own, &theirs.ca)))?;
    Some(format!(
        "has no list of what the CA {} has revoked, and this leader has none either. So it \
         accepts every certificate of this CA, also those that have been revoked. Put the newest \
         list of this CA into the crl.pem of this leader, which passes it on",
        printable(&missing.ca)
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
    pub(crate) fn unknown(addr: &str) -> Self {
        Self {
            id: NodeId(addr.into()),
            addr: addr.into(),
            certificate: None,
            cores: 0,
            state: None,
            last_seen: None,
            error: None,
            last_uses: Vec::new(),
            unknown_uses: 0,
            revocation_lists: Vec::new(),
            about_lists: None,
        }
    }

    /// What people have to know about it, beside why it cannot be used.
    pub fn warnings(&self) -> impl Iterator<Item = &str> {
        let has_no_mark = self.certificate.as_ref().is_some_and(|c| c.name.is_none());
        let about_certificate = has_no_mark.then_some(ONLY_AN_ADDRESS);
        let others = self.about_use().into_iter().chain(&self.about_lists);
        about_certificate
            .into_iter()
            .chain(others.map(String::as_str))
    }

    /// Whether somebody else seems to use the name of this leader there.
    pub(crate) fn about_use(&self) -> Option<&String> {
        self.last_uses.iter().find_map(|used| used.warning.as_ref())
    }

    /// Take over what the agent has said now. What it does not say any more is still
    /// known.
    fn update(
        &mut self,
        look: &Result<Look, NodeError>,
        certificate: Option<AgentCertificate>,
        own_name: &str,
        memory: &dyn Memory,
    ) {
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
        let addr = self.addr.clone();
        let is_own = |said: &LastUse, at| memory.is_own(&addr, said, at);
        self.add_uses(&description.last_uses, look.asked, own_name, is_own);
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

    /// Take over what the agent has `said` when it was `asked`. The last use by a leader
    /// that it does not name is still known.
    pub(crate) fn add_uses(
        &mut self,
        said: &[LastUse],
        asked: SystemTime,
        own_name: &str,
        is_own: impl Fn(&LastUse, SystemTime) -> Option<bool>,
    ) {
        for said in said {
            if self.last_uses.iter().any(|known| known.said.id == said.id) {
                continue;
            }
            // An agent has its own clock, but counts as fast as this one.
            let ago = Duration::from_millis(said.ago_ms);
            let at = asked.checked_sub(ago).unwrap_or(SystemTime::UNIX_EPOCH);
            let is_own = match said.leader == own_name {
                true => is_own(said, at),
                false => Some(false),
            };
            let text = describe(said, at);
            let warning = is_somebody_else(said, own_name, is_own)
                .map(|why| format!("{text}. {why}. {IF_THAT_IS_WRONG}"));
            match &warning {
                Some(warning) => {
                    self.unknown_uses += 1;
                    tracing::warn!("{self}: {warning}");
                }
                // Whoever wants to know what this leader does finds it elsewhere.
                None if is_own == Some(true) => {}
                None => tracing::info!("{self}: {text}"),
            }
            self.last_uses.retain(|old| old.said.leader != said.leader);
            let said = said.clone();
            self.last_uses.push(PastUse { said, at, warning });
        }
        self.last_uses.sort_by_key(|used| Reverse(used.at));
        self.last_uses.truncate(MAX_LEADERS);
    }
}

impl std::fmt::Display for AgentStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "agent {} ({})", self.id, self.addr)
    }
}

const ONLY_AN_ADDRESS: &str = "its certificate only says that it is for this address, and not \
                               that it is for an agent. One from 'netanvil-cli certs' says both";

const IF_THAT_IS_WRONG: &str = "If nobody has done that on purpose, somebody else has a copy of \
                                the key of this leader: see REVOKING in netanvil-cli-certs(1)";

fn describe(said: &LastUse, at: SystemTime) -> String {
    let test = match &said.test {
        Some(test) => test.to_string(),
        None => "a test that was started by hand".into(),
    };
    format!(
        "last used at {} by leader \"{}\" (serial {}) from {}, {test}",
        timestamp(at),
        printable(&said.leader),
        printable(&said.serial),
        said.address
    )
}

/// Why that seems to have been somebody else than this leader, but with its name.
/// `is_own` is what this leader remembers.
fn is_somebody_else(said: &LastUse, own_name: &str, is_own: Option<bool>) -> Option<String> {
    if said.leader != own_name {
        return None;
    }
    let is_same_address = said.address == said.your_address;
    let has_other_address = format!("this leader has the address {}", said.your_address);
    match is_own {
        Some(true) => None,
        Some(false) if is_same_address => Some(
            "That is the name of this leader, which did not start that test at that time. \
             'netanvil-cli leader' on the same machine has the same name"
                .into(),
        ),
        Some(false) => Some(format!(
            "That is the name of this leader, which did not start that test at that time, and \
             {has_other_address}"
        )),
        None if is_same_address => None,
        None => Some(format!(
            "That is the name of this leader, but {has_other_address}"
        )),
    }
}

/// Take over what a look at each of the agents at `addrs` has shown.
pub(crate) fn update(
    agents: &Mutex<Vec<AgentStatus>>,
    client: &impl NodeClient,
    addrs: &[String],
    looks: &[Result<Look, NodeError>],
    memory: &dyn Memory,
) {
    let own_name = client.name().to_string();
    let mut agents = agents.lock().unwrap();
    let mut before = std::mem::take(&mut *agents);
    for (addr, look) in addrs.iter().zip(looks) {
        let known = before.iter().position(|agent| agent.addr == *addr);
        let mut agent = match known {
            Some(i) => before.swap_remove(i),
            None => AgentStatus::unknown(addr),
        };
        agent.update(look, client.certificate(addr), &own_name, memory);
        agents.push(agent);
    }
}

/// The same between tests, when nobody else would say that an agent cannot be used.
pub(crate) async fn look_after(
    agents: &Mutex<Vec<AgentStatus>>,
    client: &impl NodeClient,
    addrs: &[String],
    memory: &dyn Memory,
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
    update(agents, client, addrs, &looks, memory);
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

    fn last_use(leader: &str, address: &str, test: Option<&str>) -> LastUse {
        LastUse {
            id: "1".into(),
            leader: leader.into(),
            serial: "4f2a".into(),
            address: address.parse().unwrap(),
            test: test.map(|test| TestRef {
                test_id: test.into(),
                leader_id: "l".into(),
            }),
            ago_ms: 0,
            your_address: "10.0.0.1".parse().unwrap(),
        }
    }

    #[test]
    fn whoever_has_the_name_of_this_leader_should_be_this_leader() {
        const HERE: &str = "10.0.0.1";
        const ELSEWHERE: &str = "10.0.0.9";
        for (address, is_own, expected) in [
            (HERE, Some(true), &[][..]),
            // The address can change.
            (ELSEWHERE, Some(true), &[]),
            (HERE, None, &[]),
            (ELSEWHERE, None, &["has the address 10.0.0.1"]),
            (HERE, Some(false), &["did not start", "netanvil-cli leader"]),
            (
                ELSEWHERE,
                Some(false),
                &["did not start", "the address 10.0.0.1"],
            ),
        ] {
            let why = is_somebody_else(&last_use("a", address, Some("t")), "a", is_own);
            assert_eq!(why.is_some(), !expected.is_empty(), "{address} {is_own:?}");
            for part in expected {
                assert!(why.as_ref().unwrap().contains(part), "{why:?}");
            }
            let other = is_somebody_else(&last_use("b", address, Some("t")), "a", is_own);
            assert_eq!(other, None);
        }
    }

    #[test]
    fn a_use_is_described_with_all_that_is_known() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        assert_eq!(
            describe(&last_use("a", "10.0.0.9", Some("17")), at),
            "last used at 2027-01-15T08:00:00Z by leader \"a\" (serial 4f2a) from 10.0.0.9, \
             test 17 of leader l"
        );
        // An agent could say anything.
        let odd = describe(&last_use("a\n\x1b[2J", "fd00::9", None), at);
        assert!(odd.contains("leader \"a\\n\\u{1b}[2J\" (serial"), "{odd}");
        assert!(
            odd.ends_with("from fd00::9, a test that was started by hand"),
            "{odd}"
        );
    }

    /// Only what it says about the past is kept: a new process does not know it.
    #[test]
    fn an_agent_that_does_not_answer_is_still_known() {
        let mut agent = AgentStatus::unknown("10.0.0.2:7070");
        let refused = || Err(NodeError::NoAnswer("connection refused".into()));
        agent.update(&refused(), None, "a", &NoMemory);
        assert_eq!((agent.state, agent.last_seen), (None, None));
        assert_eq!(agent.error.as_deref(), Some("connection refused"));
        assert_eq!(agent.id.0, "10.0.0.2:7070");

        agent.last_seen = Some(SystemTime::UNIX_EPOCH);
        let used = [last_use("a", "10.0.0.9", Some("t"))];
        agent.add_uses(&used, SystemTime::now(), "a", |_, _| None);
        agent.set_lists(Vec::new(), Some("has another list".into()));
        let before = agent.clone();
        agent.update(&refused(), None, "a", &NoMemory);
        agent.add_uses(&[], SystemTime::now(), "a", |_, _| None);
        assert_eq!(agent, before);
        let warnings: Vec<_> = agent.warnings().collect();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
    }

    /// One leader cannot hide what somebody else has done with the name of another.
    #[test]
    fn the_last_use_by_each_leader_is_kept() {
        let mut agent = AgentStatus::unknown("a:1");
        let now = SystemTime::now();
        let used = |leader: &str, id: &str, ago: u64| LastUse {
            id: id.into(),
            ago_ms: ago * 1000,
            ..last_use(leader, "10.0.0.9", Some(id))
        };
        let asked_about = std::cell::RefCell::new(Vec::new());
        let mut add = |uses: &[LastUse], after: u64| {
            agent.add_uses(uses, now + Duration::from_secs(after), "own", |said, _| {
                asked_about.borrow_mut().push(said.id.clone());
                Some(said.id.starts_with("own"))
            });
            let known = agent.last_uses.iter().map(|used| used.said.id.clone());
            let known = known.collect::<Vec<_>>().join(" ");
            (known, agent.warnings().count(), agent.unknown_uses)
        };
        let known = |ids: &str, warnings, uses| (ids.to_string(), warnings, uses);
        // As the agent says it, the latest comes first.
        let first = [used("other", "o1", 1), used("own", "stolen", 5)];
        assert_eq!(add(&first, 0), known("o1 stolen", 1, 1));
        assert_eq!(add(&first, 60), known("o1 stolen", 1, 1));
        // The agent was started again, and knows nothing of that.
        assert_eq!(
            add(&[used("third", "t1", 1)], 70),
            known("t1 o1 stolen", 1, 1)
        );
        assert_eq!(
            add(&[used("own", "own1", 1)], 80),
            known("own1 t1 o1", 0, 1)
        );
        // Nobody asks whether others are this leader.
        assert_eq!(asked_about.borrow().join(" "), "stolen own1");

        // An agent could go on for ever.
        for i in 0..2 * MAX_LEADERS as u64 {
            let name = format!("n{i}");
            add(&[used(&name, &name, 0)], 100 + i);
        }
        assert_eq!(agent.last_uses.len(), MAX_LEADERS);
        assert_eq!(agent.last_uses[0].said.id, "n31");
    }
}
