//! Agent server: a remotely controllable load test node.
//!
//! Wraps the existing control endpoints with lifecycle management.
//! Accepts `POST /test/start` to begin a test, `GET /info` for node info,
//! plus all control endpoints (`GET /metrics`, `PUT /rate`, `POST /stop`).
//!
//! Who may do that, and from where, is decided by `netanvil_serve`.
//!
//! An operator starts a test with `POST /test/start`. A leader uses the commands
//! under `/cluster` instead, which name the test that they are about.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::{header, Method, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use netanvil_core::WorkerCommand;
use netanvil_types::{
    ControllerView, HoldCommand, NodeId, NodeInfo, PluginLimits, SubmissionPolicy, TestConfig,
};

use netanvil_api::handlers;
use netanvil_proto::cluster::{NodeDescription, PROTOCOL_VERSION, RELEASE};
use netanvil_proto::*;
use netanvil_serve::{Access, Role, Route, Routes, Service, Token};

use crate::cluster;
use crate::lifecycle::{Agent, Outcome, StartError};

/// Agent server: long-lived HTTP server that accepts tests on demand.
///
/// It runs whatever its clients send, so by default it only listens on loopback.
/// Use [`with_access`](Self::with_access) for others.
pub struct AgentServer {
    service: Service,
    /// Optional second listener for metrics only.
    metrics: Option<Service>,
    agent: Agent,
}

impl AgentServer {
    /// Create an agent that needs no authentication, on a loopback address.
    pub fn new(bind_addr: &str, cores: usize, node_id: Option<String>) -> std::io::Result<Self> {
        Self::with_access(bind_addr, cores, node_id, Access::default())
    }

    /// Create an agent for clients that `access` lets in.
    ///
    /// `bind_addr` is a port, or an address and a port, see [`Access::listen`].
    /// `node_id` is an optional human-readable identifier for metrics/logging.
    pub fn with_access(
        bind_addr: &str,
        cores: usize,
        node_id: Option<String>,
        access: Access,
    ) -> std::io::Result<Self> {
        let service = Service::bind(bind_addr, access)?;
        let addr = service.local_addr()?;
        let id = NodeId(node_id.unwrap_or_else(|| default_id(addr.port())));
        id.check()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let agent = Agent::new(id, addr.to_string(), cores, AGENT_START_TIMEOUT);
        Ok(Self {
            service,
            metrics: None,
            agent,
        })
    }

    /// The address that the agent listens on.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.service.local_addr()
    }

    /// Also serve metrics, and nothing else, over plain HTTP. Clients need the
    /// token if there is one. Returns the address.
    pub fn serve_metrics(
        &mut self,
        bind_addr: &str,
        token: Option<Token>,
    ) -> std::io::Result<SocketAddr> {
        let service = Service::bind_metrics(bind_addr, token)?;
        let addr = service.local_addr()?;
        self.metrics = Some(service);
        Ok(addr)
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

    /// Run the agent server (blocking). Call from the main thread.
    ///
    /// A single tokio `current_thread` runtime does all control-plane HTTP
    /// serving.
    pub fn run(self) -> std::io::Result<()> {
        // A leader that gets no answer takes this agent for lost.
        let _responsive = netanvil_core::priority::stay_responsive();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let Self {
            service,
            metrics,
            agent,
        } = self;
        rt.block_on(async move {
            let metrics = metrics.map(|service| service.serve(routes().with_state(agent.clone())));
            let metrics = async {
                match metrics {
                    Some(serving) => serving.await,
                    None => std::future::pending().await,
                }
            };
            let main = service.serve(routes().with_state(agent));
            tokio::select! {
                ended = main => ended,
                ended = metrics => ended,
            }
        })
    }
}

/// What an agent answers to.
pub fn route_list() -> Vec<Route> {
    routes().list().to_vec()
}

fn routes() -> Routes<Agent> {
    use Role::{Control, Metrics};
    let routes = Routes::default()
        .add(Metrics, Method::GET, "/metrics", get_metrics)
        .add(
            Metrics,
            Method::GET,
            "/metrics/prometheus",
            get_metrics_prometheus,
        )
        .add(Control, Method::POST, "/test/start", post_test_start)
        .add(Control, Method::GET, "/info", get_info)
        .add(Control, Method::GET, "/status", get_status)
        .add(Control, Method::PUT, "/rate", put_rate)
        .add(Control, Method::PUT, "/hold", put_hold)
        .add(Control, Method::DELETE, "/hold", delete_hold)
        .add(Control, Method::GET, "/controller", get_controller)
        .add(Control, Method::PUT, "/controller", put_controller)
        .add(Control, Method::PUT, "/targets", put_targets)
        .add(Control, Method::PUT, "/headers", put_headers)
        .add(Control, Method::GET, "/test/result", get_test_result)
        .add(Control, Method::PUT, "/signal", put_signal)
        .add(Control, Method::POST, "/stop", post_stop)
        .fallback(handle_not_found);
    cluster::add_to(routes)
}

async fn handle_not_found() -> impl IntoResponse {
    (StatusCode::NOT_FOUND, Json(ApiResponse::error("not found")))
}

/// Extract JSON body, returning our ApiResponse format on parse failure.
fn json_or_error<T: serde::de::DeserializeOwned>(
    result: Result<Json<T>, JsonRejection>,
) -> Result<T, (StatusCode, Json<ApiResponse>)> {
    match result {
        Ok(Json(v)) => Ok(v),
        Err(rejection) => Err((
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::error(format!("invalid JSON: {rejection}"))),
        )),
    }
}

type Refused = (StatusCode, Json<ApiResponse>);

fn conflict(message: impl Into<String>) -> Refused {
    (StatusCode::CONFLICT, Json(ApiResponse::error(message)))
}

/// The command channel of the running test, or 409.
fn commands(agent: &Agent) -> Result<flume::Sender<WorkerCommand>, Refused> {
    match agent.lock().active_test() {
        Some(test) => Ok(test.commands.clone()),
        None => Err(conflict("no test running")),
    }
}

/// Same, for commands that change the test. A leader's test is up to the leader:
/// it would overwrite a rate, and its result would not tell about other changes.
fn change_commands(agent: &Agent) -> Result<flume::Sender<WorkerCommand>, Refused> {
    match agent.lock().active_test() {
        Some(test) if test.owner.is_some() => Err(conflict(format!(
            "only the leader can change this test: this agent is running {}",
            test.describe()
        ))),
        Some(test) => Ok(test.commands.clone()),
        None => Err(conflict("no test running")),
    }
}

// --- Handlers ---------------------------------------------------------------

async fn get_status(State(state): State<Agent>) -> Json<TestStatus> {
    let node = state.lock();
    let mut status = node.shared_state.get_status();
    if node.is_blocked() {
        status.state = "stuck".into();
    }
    Json(status)
}

async fn get_metrics(State(state): State<Agent>) -> impl IntoResponse {
    let inner = state.lock();
    match inner.shared_state.get_metrics() {
        Some(metrics) => Json(serde_json::to_value(metrics).unwrap()).into_response(),
        None => Json(ApiResponse::error("no metrics yet")).into_response(),
    }
}

async fn get_metrics_prometheus(State(state): State<Agent>) -> impl IntoResponse {
    let inner = state.lock();
    let body = handlers::build_prometheus_body(&inner.shared_state);
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
}

async fn get_info(State(state): State<Agent>) -> Json<NodeDescription> {
    let node = state.lock();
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
    })
}

async fn post_test_start(
    State(state): State<Agent>,
    body: Result<Json<TestConfig>, JsonRejection>,
) -> impl IntoResponse {
    let config = match json_or_error(body) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };

    let (status, error) = match state.start(config).await {
        Ok(()) => return Json(ApiResponse::success()).into_response(),
        Err(StartError::Busy(with)) => (
            StatusCode::CONFLICT,
            format!("test already running: {with}"),
        ),
        Err(StartError::Blocked(e)) => (StatusCode::CONFLICT, e),
        Err(StartError::Rejected(e)) => (StatusCode::BAD_REQUEST, e),
        Err(StartError::Failed(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    tracing::warn!("test rejected: {error}");
    (status, Json(ApiResponse::error(error))).into_response()
}

async fn get_test_result(State(state): State<Agent>) -> impl IntoResponse {
    let node = state.lock();
    let missing = |error: String| {
        let body = Json(ApiResponse::error(error));
        (StatusCode::NOT_FOUND, body).into_response()
    };
    match node.test.as_ref().and_then(|t| t.outcome.as_ref()) {
        // The test failed, but what is known of it may still help.
        Some(Outcome {
            result: Some(r), ..
        }) if r.stuck_threads > 0 => Json(r).into_response(),
        Some(Outcome { error: Some(e), .. }) => missing(format!("the last test failed: {e}")),
        Some(Outcome {
            result: Some(r), ..
        }) => Json(r).into_response(),
        _ => missing("no test result available".into()),
    }
}

async fn put_rate(
    State(state): State<Agent>,
    body: Result<Json<UpdateRateRequest>, JsonRejection>,
) -> impl IntoResponse {
    let rps = handlers::accept_rate(&json_or_error(body)?)?;
    let tx = change_commands(&state)?;
    let _ = tx.send(WorkerCommand::UpdateRate(rps));
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(ApiResponse::success()))
}

async fn put_hold(
    State(state): State<Agent>,
    body: Result<Json<UpdateRateRequest>, JsonRejection>,
) -> impl IntoResponse {
    let rps = handlers::accept_rate(&json_or_error(body)?)?;
    let tx = change_commands(&state)?;
    let _ = tx.send(WorkerCommand::Hold(HoldCommand::Hold(rps)));
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(serde_json::json!({
        "ok": true,
        "held_rps": rps,
        "controller_paused": true,
    })))
}

async fn delete_hold(State(state): State<Agent>) -> impl IntoResponse {
    let tx = change_commands(&state)?;
    let _ = tx.send(WorkerCommand::Hold(HoldCommand::Release));
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(serde_json::json!({"ok": true, "resumed": true})))
}

async fn get_controller(State(state): State<Agent>) -> impl IntoResponse {
    let tx = match commands(&state) {
        Ok(tx) => tx,
        Err(e) => return e.into_response(),
    };
    let (response_tx, response_rx) = flume::bounded::<ControllerView>(1);
    let _ = tx.send(WorkerCommand::ControllerInfo { response_tx });
    match tokio::time::timeout(Duration::from_secs(10), response_rx.recv_async()).await {
        Ok(Ok(view)) => Json(serde_json::to_value(view).unwrap()).into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiResponse::error("timeout waiting for coordinator")),
        )
            .into_response(),
    }
}

async fn put_controller(
    State(state): State<Agent>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> impl IntoResponse {
    let body = match json_or_error(body) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let action = match body.get("action").and_then(|v| v.as_str()) {
        Some(a) => a.to_string(),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"ok": false, "error": "missing 'action' field"})),
            )
                .into_response()
        }
    };
    let tx = match change_commands(&state) {
        Ok(tx) => tx,
        Err(e) => return e.into_response(),
    };
    let (response_tx, response_rx) = flume::bounded(1);
    let _ = tx.send(WorkerCommand::ControllerUpdate {
        action,
        params: body,
        response_tx,
    });
    match tokio::time::timeout(Duration::from_secs(10), response_rx.recv_async()).await {
        Ok(Ok(Ok(response))) => Json(response).into_response(),
        Ok(Ok(Err(e))) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": e})),
        )
            .into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiResponse::error("timeout waiting for coordinator")),
        )
            .into_response(),
    }
}

async fn put_targets(
    State(state): State<Agent>,
    body: Result<Json<UpdateTargetsRequest>, JsonRejection>,
) -> impl IntoResponse {
    let body = match json_or_error(body) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let tx = match change_commands(&state) {
        Ok(tx) => tx,
        Err(e) => return e.into_response(),
    };
    let protocol = state.lock().shared_state.protocol();
    let targets = match handlers::accept_targets(protocol, body.targets).await {
        Ok(targets) => targets,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(ApiResponse::error(e))).into_response(),
    };
    let _ = tx.send(WorkerCommand::UpdateTargets(targets));
    Json(ApiResponse::success()).into_response()
}

async fn put_headers(
    State(state): State<Agent>,
    body: Result<Json<UpdateMetadataRequest>, JsonRejection>,
) -> impl IntoResponse {
    let body = json_or_error(body)?;
    let tx = change_commands(&state)?;
    let (protocol, length) = {
        let node = state.lock();
        (
            node.shared_state.protocol(),
            node.shared_state.body_length(),
        )
    };
    let headers = handlers::accept_headers(protocol, length, body.headers)?;
    let _ = tx.send(WorkerCommand::UpdateMetadata(headers));
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(ApiResponse::success()))
}

async fn put_signal(
    State(state): State<Agent>,
    body: Result<Json<PushSignalRequest>, JsonRejection>,
) -> impl IntoResponse {
    let body = json_or_error(body)?;
    tracing::debug!(name = %body.name, value = body.value, "received pushed signal");
    let inner = state.lock();
    inner.shared_state.push_signal(body.name, body.value);
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(ApiResponse::success()))
}

async fn post_stop(State(state): State<Agent>) -> impl IntoResponse {
    let mut node = state.lock();
    match &mut node.test {
        Some(test) if !test.is_finished() => {
            test.stop_locally();
            Ok(Json(ApiResponse::success()))
        }
        _ => Err(conflict("no test running")),
    }
}

// --- Shared logic -----------------------------------------------------------

fn default_id(port: u16) -> String {
    let hostname = hostname::get()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "unknown".into());
    format!("{hostname}:{port}")
}
