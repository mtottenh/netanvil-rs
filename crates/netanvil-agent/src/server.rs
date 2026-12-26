//! Agent server: a remotely controllable load test node.
//!
//! Accepts `POST /test/start` to begin a test, and has everything that a running
//! test answers to (`netanvil_api::control`).
//!
//! Who may do that, and from where, is decided by `netanvil_serve`.
//!
//! An operator starts a test with `POST /test/start`. A leader uses the commands
//! under `/cluster` instead, which name the test that they are about.

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use netanvil_types::old_format::{explain_test, IF_LARGE};
use netanvil_types::text::printable;
use netanvil_types::{NodeId, NodeInfo, PluginLimits, SubmissionPolicy, TestConfig};
use serde::Serialize;
use utoipa::ToSchema;

use netanvil_api::control::{self, Controls, Needed, Purpose, RunningTest};
use netanvil_api::{document, SharedState};
use netanvil_proto::cluster::{NodeDescription, TestPhase, PROTOCOL_VERSION, RELEASE};
use netanvil_proto::log::Log;
use netanvil_proto::*;
use netanvil_serve::{
    route, Access, ApiResponse, Caller, ClientAddress, Explain, HealthPort, JsonBody, LargeAnswers,
    Permission, Port, Refused, Route, Routes, Service,
};

use crate::cluster;
use crate::lifecycle::{Agent, By, Outcome, StartError};
use crate::runner::TestRunner;

/// Agent server: long-lived HTTP server that accepts tests on demand.
///
/// It runs whatever a leader sends.
pub struct AgentServer {
    service: Service,
    /// Optional second listener for metrics only.
    metrics: Option<Service>,
    /// Optional listener for those without a certificate.
    health: Option<HealthPort>,
    agent: Agent,
}

impl AgentServer {
    /// Create an agent for clients that `access` lets in.
    ///
    /// `bind_addr` is a port, or an address and a port, see [`Service::bind`].
    /// `node_id` is an optional human-readable identifier for metrics/logging.
    pub fn new(
        bind_addr: &str,
        cores: usize,
        node_id: Option<String>,
        access: Access,
    ) -> std::io::Result<Self> {
        let tls = access.tls.clone();
        let service = Service::bind(Port::Agent, bind_addr, access)?;
        let addr = service.local_addr()?;
        let id = NodeId(node_id.unwrap_or_else(|| default_id(addr.port())));
        id.check()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        if let Err(why) = tls.may_run_code() {
            // Whoever sets this up should not learn that from a test.
            tracing::warn!("{why}");
        }
        let agent = Agent::new(id, addr.to_string(), cores, AGENT_START_TIMEOUT, tls);
        Ok(Self {
            service,
            metrics: None,
            health: None,
            agent,
        })
    }

    /// The address that the agent listens on.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.service.local_addr()
    }

    /// The way in for clients in this process, whose connections are made in
    /// memory: for tests on a clock that they have paused.
    #[cfg(feature = "testing")]
    pub fn local(&mut self) -> netanvil_serve::Local {
        self.service.local()
    }

    /// Also serve metrics, and nothing else, on another port. Returns the address.
    pub fn serve_metrics(
        &mut self,
        bind_addr: &str,
        access: Access,
    ) -> std::io::Result<SocketAddr> {
        let service = Service::bind_metrics(Port::Agent, bind_addr, access)?;
        let addr = service.local_addr()?;
        self.metrics = Some(service);
        Ok(addr)
    }

    /// Also tell everybody who can reach this address whether a restart would help:
    /// that is so if threads of an earlier test are in the way of every other one, or if
    /// nobody looks at the certificates any more. An agent that is busy with a test is
    /// healthy. Returns the address.
    pub fn serve_health(&mut self, addr: SocketAddr) -> std::io::Result<SocketAddr> {
        let port = HealthPort::bind(addr)?;
        let addr = port.local_addr()?;
        self.health = Some(port);
        Ok(addr)
    }

    /// What this process says, for leaders whose users want to see that. It has
    /// everything that is written to `log`, not only what is about a test.
    pub fn set_log(&mut self, log: Arc<Log>) {
        self.agent.log = Some(log);
    }

    /// Let tests create files in this directory.
    pub fn set_artifact_dir(&mut self, dir: PathBuf) {
        self.agent.policy = SubmissionPolicy::for_agent(Some(dir));
    }

    /// The most that a test may ask for as the limits of its plugin. By default,
    /// the plugins on all cores can use half of the memory.
    pub fn set_max_plugin_limits(&mut self, limits: PluginLimits) {
        self.agent.lock().max_plugin_limits = limits;
    }

    pub fn max_plugin_limits(&self) -> PluginLimits {
        self.agent.lock().max_plugin_limits
    }

    /// How long a test may take to start, [`AGENT_START_TIMEOUT`] by default.
    /// The leader's patience is fixed, so this should not be longer.
    pub fn set_start_timeout(&mut self, timeout: Duration) {
        self.agent.start_timeout = timeout;
    }

    /// What prepares and runs the tests, in place of
    /// [`OnItsThread`](crate::runner::OnItsThread).
    pub fn set_runner(&mut self, runner: Arc<dyn TestRunner>) {
        self.agent.runner = runner;
    }

    /// Run the agent server (blocking). Call from the main thread.
    ///
    /// A single tokio `current_thread` runtime does all control-plane HTTP
    /// serving. A leader takes this agent for lost if it does not get answers, so
    /// everything that takes long with a large test is done on other threads.
    pub fn run(self) -> std::io::Result<()> {
        // A leader that gets no answer takes this agent for lost.
        let _responsive = netanvil_core::priority::stay_responsive();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            // They work on large bodies, which can wait.
            .on_thread_start(netanvil_core::priority::be_ordinary)
            .build()?;
        // Without a file for a connection, it would listen but answer nobody.
        std::fs::File::open("/dev/null")?;
        rt.block_on(self.serve())
    }

    /// Serve on the runtime of the caller, until one of the listeners fails.
    /// [`run`](Self::run) does this on a runtime of its own.
    pub async fn serve(self) -> std::io::Result<()> {
        let Self {
            service,
            metrics,
            health,
            agent,
        } = self;
        let metrics = metrics.map(|service| service.serve(routes().with_state(agent.clone())));
        let health = health.map(|port| {
            let agent = agent.clone();
            port.serve(move || !agent.needs_restart())
        });
        let watching = agent.clone().watch_certificates();
        tokio::select! {
            ended = service.serve(routes().with_state(agent)) => ended,
            ended = if_any(metrics) => ended,
            ended = if_any(health) => ended,
            never = watching => match never {},
        }
    }
}

/// Wait for a service that there may be. Otherwise, nothing ends.
async fn if_any<T>(service: Option<impl Future<Output = T>>) -> T {
    match service {
        Some(serving) => serving.await,
        None => std::future::pending().await,
    }
}

/// What an agent answers to.
pub fn route_list() -> Vec<Route> {
    routes().list()
}

/// Whoever uses an agent can use all of it, except that others can read metrics.
fn routes() -> Routes<Agent> {
    let drive = Permission::DriveAgent;
    let routes = control::routes()
        .add_large(drive, route!(post_test_start))
        .add_large(drive, route!(get_test_result))
        .add(drive, route!(get_info));
    cluster::add_to(routes).docs(drive, "NetAnvil: agent")
}

impl Controls for Agent {
    const NEEDED: Needed = Needed {
        look: Permission::DriveAgent,
        signal: Permission::DriveAgent,
        change: Permission::DriveAgent,
    };

    fn test(&self, purpose: Purpose) -> Result<RunningTest, Refused> {
        let node = self.lock();
        let test = node.active_test().ok_or_else(no_test)?;
        // A leader's test is up to the leader: it would overwrite a rate, and its
        // result would not tell about other changes.
        if purpose == Purpose::Change && test.owner.is_some() {
            return Err(Refused::conflict(format!(
                "only the leader can change this test: this agent is running {}",
                test.describe()
            )));
        }
        if test.is_ending() {
            return Err(control::is_ending());
        }
        Ok(RunningTest {
            shown: node.shared_state.clone(),
            commands: test.commands.clone(),
        })
    }

    fn shown(&self) -> SharedState {
        self.lock().shared_state.clone()
    }

    fn status(&self) -> TestStatus {
        let node = self.lock();
        let mut status = node.shared_state.get_status();
        status.state = match node.active_test() {
            Some(test) if test.is_ending() => "draining",
            Some(test) if test.phase < TestPhase::Running => "starting",
            Some(_) => "running",
            None if node.is_blocked() => "stuck",
            None if status.state == "completed" => "completed",
            // Also after a test that has failed.
            None => "",
        }
        .into();
        status
    }

    fn stop(&self) -> Result<(), Refused> {
        let mut node = self.lock();
        let test = node.test.as_mut().filter(|test| !test.is_finished());
        test.ok_or_else(no_test)?.stop_locally();
        Ok(())
    }
}

fn no_test() -> Refused {
    Refused::conflict("no test running")
}

// --- Handlers ---------------------------------------------------------------

/// What this agent is, and what it is doing.
#[utoipa::path(get, path = "/info",
    responses(
        (status = 200, body = NodeDescription),
    ),
    tag = "agent")]
async fn get_info(
    State(state): State<Agent>,
    caller: Caller,
    ClientAddress(address): ClientAddress,
) -> Json<NodeDescription> {
    let revocation_lists = cluster::revocation_lists(&state, &caller);
    let node = state.lock();
    let last_uses = node.last_uses.iter().map(|last| last.describe(address));
    Json(NodeDescription {
        node: NodeInfo {
            id: node.id.clone(),
            addr: node.listen_addr.clone(),
            cores: node.cores,
            state: node.state(),
        },
        protocol_version: PROTOCOL_VERSION,
        release: RELEASE.into(),
        instance: node.instance.clone(),
        busy_with: node
            .active_test()
            .and_then(|t| Some(t.owner.as_ref()?.test.clone())),
        last_uses: last_uses.collect(),
        revocation_lists,
    })
}

/// Start a test. The answer comes when it runs.
#[utoipa::path(post, path = "/test/start",
    request_body(content = Object, description = "`targets`, `duration` and `rate`, and more as described in netanvil-cli-leader-server(1)"),
    responses(
        (status = 200, body = ApiResponse),
        (status = 400, body = ApiResponse, description = "What is wrong with the request"),
        (status = 409, body = ApiResponse, description = "Another test is running, or threads of an earlier one do not end"),
        (status = 500, body = ApiResponse, description = "The test could not be started"),
    ),
    tag = "agent")]
async fn post_test_start(
    State(state): State<Agent>,
    caller: Caller,
    ClientAddress(address): ClientAddress,
    request: Request,
) -> Result<Json<ApiResponse>, Refused> {
    let agent = state.clone();
    let check = move |config| match agent.check(&config) {
        Ok(()) => Ok(config),
        Err(e) => Err(rejected(e)),
    };
    let explain = Explain {
        explain: explain_test,
        if_large: IF_LARGE,
    };
    let config: TestConfig = JsonBody::read(request, Some(explain), check).await?;
    let leader = caller.who();
    tracing::info!(
        leader = %leader.name,
        serial = %leader.serial,
        %address,
        "starting a test without a leader's control"
    );
    let by = By {
        leader: caller,
        address,
    };
    let started = state.start(config, &by).await;
    started
        .map(|()| Json(ApiResponse::success()))
        .map_err(rejected)
}

fn rejected(error: StartError) -> Refused {
    let refused = match error {
        StartError::NotAllowed(refused) => return refused,
        StartError::Busy(with) => Refused::conflict(format!("test already running: {with}")),
        StartError::Blocked(e) => Refused::conflict(e),
        StartError::Rejected(e) => Refused::invalid(e),
        StartError::Failed(e) => Refused::new(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    tracing::warn!("test rejected: {}", printable(&refused.error));
    refused
}

/// A result without a verdict, whose notes would say this.
#[derive(Serialize, ToSchema)]
struct OwnResult {
    #[serde(flatten)]
    document: ResultDocument,
    /// What went wrong with the control of the rate, and whether somebody held it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
}

/// The result of the last test, of a leader as well.
#[utoipa::path(get, path = "/test/result",
    responses(
        (status = 200, body = OwnResult),
        (status = 404, body = ApiResponse, description = "There is none, or the test has failed"),
    ),
    tag = "agent")]
async fn get_test_result(
    State(state): State<Agent>,
    answers: LargeAnswers,
) -> Result<Response, Refused> {
    answers.make(None, move || test_result(&state)).await
}

fn test_result(state: &Agent) -> Result<OwnResult, Refused> {
    let node = state.lock();
    let outcome = node.test.as_ref().and_then(|t| t.outcome.as_ref());
    let Outcome { result, error, .. } =
        outcome.ok_or_else(|| Refused::not_found("no test result available"))?;
    let own = |result| {
        Ok(OwnResult {
            document: document(result, None, None),
            notes: result.rate_warnings.clone(),
        })
    };
    match (result, error) {
        // The test failed, but what is known of it may still help. It says what is missing.
        (Some(r), Some(_)) if r.stuck_threads > 0 => own(r),
        (_, Some(e)) => Err(Refused::not_found(format!("the last test failed: {e}"))),
        (Some(r), None) => own(r),
        (None, None) => Err(Refused::not_found("no test result available")),
    }
}

// --- Shared logic -----------------------------------------------------------

fn default_id(port: u16) -> String {
    let hostname = hostname::get()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "unknown".into());
    format!("{hostname}:{port}")
}
