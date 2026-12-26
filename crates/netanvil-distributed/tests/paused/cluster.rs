//! A leader and its agents on the thread of a test, on a clock that only moves
//! when the test waits.
//!
//! The agents are those of [`agent`](crate::agent): real ones, whose tests are
//! played by a runner that follows a script. The leader is the real queue with
//! its scheduler, which reaches the agents through [`InMemory`] in place of the
//! client for the network. A request then takes no time, so whatever takes time
//! is a wait of the leader, of an agent or of a test, and a test here can say
//! exactly how long that is.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{header, Method, Request};
use netanvil_agent::testing::Script;
use netanvil_agent::AgentServer;
use netanvil_certs::testing;
use netanvil_distributed::{
    AgentCertificate, LeaderMetricsState, NodeClient, NodeError, QueueConfig, ResultStore, TestId,
    TestInfo, TestQueue,
};
use netanvil_proto::cluster::{
    NodeDescription, PrepareAnswer, PrepareRequest, RateRequest, Refusal, ReportRequest,
    RevocationList, RevocationLists, RevokedAnswer, RevokedRequest, StartRequest, StopRequest,
    TestOutcome, TestReport, TestRequest,
};
use netanvil_serve::{ClientTls, Kind, Local, Mark, Name, ShownCertificate};
use netanvil_test_servers::json;
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::task::JoinHandle;

use crate::agent::{PausedAgent, World};

/// What is at an address where a leader looks for an agent.
#[derive(Clone)]
enum Place {
    Agent(Local),
    /// Something that takes connections and never says anything.
    Silent,
}

/// The addresses that the leaders of a test can reach. At any other address,
/// nothing listens.
#[derive(Clone, Default)]
pub struct Network(Rc<RefCell<HashMap<String, Way>>>);

/// The way to an address.
struct Way {
    place: Place,
    /// Whether a connection breaks before anything gets through, given how many
    /// have broken before.
    is_broken: Box<dyn Fn(usize) -> bool>,
    broken: usize,
}

impl Way {
    fn to(place: Place) -> Self {
        Self {
            place,
            is_broken: Box::new(|_| false),
            broken: 0,
        }
    }
}

impl Network {
    /// What is at this address, unless nothing is or the connection breaks.
    fn connect(&self, addr: &str) -> Result<Place, NodeError> {
        let mut ways = self.0.borrow_mut();
        let Some(way) = ways.get_mut(addr) else {
            return Err(NodeError::NoAnswer("connection refused".into()));
        };
        if (way.is_broken)(way.broken) {
            way.broken += 1;
            return Err(NodeError::NoAnswer("connection reset".into()));
        }
        Ok(way.place.clone())
    }
}

/// The agents of a [`Network`] for a leader, in place of the client that
/// reaches them over the real network. It does without the limits for answers
/// and without the advice for what fails between two certificates, which are
/// tested with real connections.
pub struct InMemory {
    tls: Arc<dyn ClientTls>,
    network: Network,
    /// What each address has shown last.
    shown: RefCell<HashMap<String, AgentCertificate>>,
}

impl InMemory {
    /// `tls` has the certificate of the leader.
    pub fn new(tls: Arc<dyn ClientTls>, network: Network) -> Self {
        Self {
            tls,
            network,
            shown: RefCell::default(),
        }
    }

    /// The body of a successful answer from the agent at this address.
    async fn body(
        &self,
        addr: &str,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Bytes, NodeError> {
        let local = match self.network.connect(addr)? {
            Place::Agent(local) => local,
            Place::Silent => std::future::pending().await,
        };
        let request = Request::builder()
            .method(method)
            .uri(format!("https://{addr}{path}"));
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body)),
            None => request.body(Body::empty()),
        };
        let answer = local.request(self.tls.config(), request.unwrap()).await;
        let answer = answer.map_err(|e| NodeError::NoAnswer(e.to_string()))?;
        let shown = answer.extensions().get::<ShownCertificate>();
        let ShownCertificate(der) = shown.expect("an agent shows a certificate").clone();
        let certificate = AgentCertificate {
            name: Mark::read(&der)
                .map_err(NodeError::NoAnswer)?
                .map(|mark| mark.name),
            until: self.tls.server_until(&der).map_err(NodeError::NoAnswer)?,
            der,
        };
        self.shown.borrow_mut().insert(addr.into(), certificate);
        let status = answer.status();
        if status.is_success() {
            return Ok(answer.into_body());
        }
        Err(match serde_json::from_slice::<Refusal>(answer.body()) {
            Ok(refusal) => NodeError::Refused {
                code: refusal.code,
                message: refusal.error,
            },
            Err(_) => {
                let said = String::from_utf8_lossy(answer.body());
                NodeError::NoAnswer(format!("HTTP status {status}: {said}"))
            }
        })
    }

    async fn command<T: DeserializeOwned>(
        &self,
        addr: &str,
        command: &str,
        request: &impl Serialize,
    ) -> Result<T, NodeError> {
        let path = format!("/cluster/{command}");
        let request = serde_json::to_vec(request).unwrap();
        let body = self.body(addr, Method::POST, &path, Some(request)).await?;
        json::read(&body)
            .and_then(serde_json::from_value)
            .map_err(|e| NodeError::NoAnswer(format!("cannot understand the answer: {e}")))
    }

    async fn order(
        &self,
        addr: &str,
        command: &str,
        request: &impl Serialize,
    ) -> Result<(), NodeError> {
        let _: serde_json::Value = self.command(addr, command, request).await?;
        Ok(())
    }
}

impl NodeClient for InMemory {
    fn certificate(&self, addr: &str) -> Option<AgentCertificate> {
        self.shown.borrow().get(addr).cloned()
    }

    fn agent_lasts(&self, addr: &str, time: Duration) -> Result<Option<String>, String> {
        let shown = self.shown.borrow();
        let shown = shown.get(addr).ok_or("it has shown no certificate yet")?;
        self.tls.server_lasts(&shown.der, time)
    }

    fn leader_lasts(&self, time: Duration) -> Result<Option<String>, String> {
        self.tls.lasts(time)
    }

    fn name(&self) -> Name {
        self.tls.name()
    }

    fn revocation_lists(&self) -> (RevocationLists, String) {
        let (lists, pem) = self.tls.revocation_lists();
        let lists = lists.into_iter().map(|list| RevocationList {
            ca: list.ca,
            number: list.number,
            issued: list.issued,
        });
        (lists.collect(), pem)
    }

    async fn describe(&self, addr: &str) -> Result<NodeDescription, NodeError> {
        let body = self.body(addr, Method::GET, "/info", None).await?;
        NodeDescription::read(&body).map_err(NodeError::NoAnswer)
    }

    async fn prepare(
        &self,
        addr: &str,
        request: &PrepareRequest,
    ) -> Result<PrepareAnswer, NodeError> {
        self.command(addr, "prepare", request).await
    }

    async fn start(&self, addr: &str, request: &StartRequest) -> Result<(), NodeError> {
        self.order(addr, "start", request).await
    }

    async fn set_rate(&self, addr: &str, request: &RateRequest) -> Result<(), NodeError> {
        self.order(addr, "rate", request).await
    }

    async fn report(&self, addr: &str, request: &ReportRequest) -> Result<TestReport, NodeError> {
        self.command(addr, "report", request).await
    }

    async fn stop(&self, addr: &str, request: &StopRequest) -> Result<(), NodeError> {
        self.order(addr, "stop", request).await
    }

    async fn result(&self, addr: &str, request: &TestRequest) -> Result<TestOutcome, NodeError> {
        self.command(addr, "result", request).await
    }

    async fn revoke(
        &self,
        addr: &str,
        request: &RevokedRequest,
    ) -> Result<RevokedAnswer, NodeError> {
        self.command(addr, "revoked", request).await
    }
}

/// Agents on the thread of the test, and the time that leaders and agents go by.
pub struct Cluster {
    pub world: Rc<World>,
    pub agents: Vec<PausedAgent>,
    network: Network,
}

/// The scheduler of a leader that runs the tests of its queue.
pub struct Leader {
    scheduler: JoinHandle<()>,
}

/// The certificate of the leaders here, which are the same one to an agent.
pub fn leader_tls() -> Arc<dyn ClientTls> {
    testing::client(Kind::Leader, Kind::Agent)
}

/// The queue of a leader that keeps its tests in this directory.
pub fn open_queue(dir: &Path) -> TestQueue {
    TestQueue::new(ResultStore::open(dir, 10).unwrap())
}

impl Cluster {
    /// One agent for each script, whose tests follow it. They are called `a`,
    /// `b` and so on and say that they have one core. The clock begins now.
    pub fn with(scripts: impl IntoIterator<Item = Script>) -> Self {
        let cores = scripts.into_iter().map(|script| (1, script));
        Self::with_cores(cores)
    }

    /// The same for agents that say that they have so many cores.
    pub fn with_cores(agents: impl IntoIterator<Item = (usize, Script)>) -> Self {
        let world = World::start();
        let network = Network::default();
        let agents = agents.into_iter().zip('a'..);
        let agents = agents.map(|((cores, script), id)| {
            let access = testing::access(Kind::Agent);
            // The port only gives the agent an address of its own.
            let server = AgentServer::new("127.0.0.1:0", cores, Some(id.into()), access);
            let agent = PausedAgent::in_world(&world, server.unwrap(), script);
            let way = Way::to(Place::Agent(agent.local()));
            network.0.borrow_mut().insert(agent.addr().into(), way);
            agent
        });
        Self {
            agents: agents.collect(),
            world,
            network,
        }
    }

    /// So many agents whose tests are ready at once and get every answer after a
    /// millisecond.
    pub fn of(agents: usize) -> Self {
        Self::with(vec![Script::default(); agents])
    }

    /// An address at which something takes connections and never answers.
    pub fn silent_place(&self) -> String {
        let addr = format!("127.0.0.1:{}", self.network.0.borrow().len() + 1);
        let ways = &mut self.network.0.borrow_mut();
        ways.insert(addr.clone(), Way::to(Place::Silent));
        addr
    }

    /// From now on, a connection of a leader to this agent breaks before
    /// anything gets through whenever `is_broken` says so, given how many have
    /// broken before.
    pub fn break_connections(
        &self,
        agent: &PausedAgent,
        is_broken: impl Fn(usize) -> bool + 'static,
    ) {
        let ways = &mut self.network.0.borrow_mut();
        let way = ways.get_mut(agent.addr()).unwrap();
        (way.is_broken, way.broken) = (Box::new(is_broken), 0);
    }

    /// How many connections to this agent have broken since
    /// [`break_connections`](Self::break_connections).
    pub fn broken(&self, agent: &PausedAgent) -> usize {
        self.network.0.borrow()[agent.addr()].broken
    }

    /// The addresses of all agents.
    pub fn addrs(&self) -> Vec<String> {
        let addrs = self.agents.iter().map(|agent| agent.addr().to_string());
        addrs.collect()
    }

    /// How a leader reaches the agents.
    pub fn client(&self) -> InMemory {
        InMemory::new(leader_tls(), self.network.clone())
    }

    /// Let a leader run the tests of `queue` on all agents. It has begun when
    /// the test next lets time pass or waits for something.
    pub fn lead(&self, queue: &TestQueue) -> Leader {
        self.lead_at(queue, self.addrs())
    }

    /// The same on the agents that it believes to be at these addresses.
    pub fn lead_at(&self, queue: &TestQueue, workers: Vec<String>) -> Leader {
        let tls = leader_tls();
        let config = QueueConfig {
            workers,
            leader_metrics: LeaderMetricsState::new(tls.clone()),
            tls,
            external_metrics: None,
        };
        let (queue, network) = (queue.clone(), self.network.clone());
        let scheduler = self.world.spawn(async move {
            let connect =
                |tls: &Arc<dyn ClientTls>| Ok(InMemory::new(tls.clone(), network.clone()));
            queue.run_scheduler_with(config, connect).await
        });
        Leader { scheduler }
    }

    /// End a leader like a process that is killed: whatever it was doing is not
    /// finished.
    pub fn kill(&self, leader: Leader) {
        leader.scheduler.abort();
        let ended = self.world.run(leader.scheduler);
        assert!(ended.unwrap_err().is_cancelled());
    }

    /// Wait for the end of a test. Returns what is known about it then, and
    /// when it ended, see [`World::until`].
    pub fn end_of(&self, queue: &TestQueue, id: &TestId) -> (TestInfo, Duration) {
        let info = || queue.get_info(id).unwrap();
        let ended = self.world.until(|| info().status.is_final());
        (info(), ended)
    }

    /// What an agent says it is doing, to somebody with the certificate of a
    /// leader.
    pub fn state_of(&self, agent: &PausedAgent) -> String {
        let (status, info) = agent.get(&*leader_tls(), "/info");
        assert_eq!(status, 200, "{info}");
        info["state"].as_str().unwrap().to_lowercase()
    }
}
