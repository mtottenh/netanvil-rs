//! Agent server: a remotely controllable load test node.
//!
//! Wraps the existing control endpoints with lifecycle management.
//! Accepts `POST /test/start` to begin a test, `GET /info` for node info,
//! plus all control endpoints (`GET /metrics`, `PUT /rate`, `POST /stop`).
//!
//! Supports two modes via a unified axum router:
//! - **Plain HTTP** (default): standard TCP listener
//! - **TLS/mTLS**: axum-server with rustls, client certificate verification
//!
//! Lifecycle: idle → POST /test/start → running → (test ends or POST /stop) → idle

use std::net::{SocketAddr, TcpListener};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use netanvil_core::{TestResult, WorkerCommand};
use netanvil_types::{
    ControllerView, HoldCommand, NetAnvilError, NodeId, NodeInfo, NodeState, PluginLimits,
    TestConfig, TlsConfig,
};

use netanvil_api::{handlers, SharedState};
use netanvil_proto::*;
use netanvil_runner::Hooks;

use crate::capacity::{check_plugin_limits, default_plugin_limits, AbandonedTests};
use crate::identity;

/// Internal state for agent lifecycle.
#[derive(Debug)]
struct AgentInner {
    node_id: NodeId,
    listen_addr: String,
    cores: usize,
    state: NodeState,
    shared_state: SharedState,
    /// Command sender for the running test (None when idle).
    command_tx: Option<flume::Sender<WorkerCommand>>,
    /// Outcome of the latest test, once it has ended.
    last_outcome: Option<Result<TestResult, String>>,
    /// The test that owns this node, if any.
    test: Option<OwningTest>,
    /// How many tests were started, which identifies them.
    tests_started: u64,
    abandoned: AbandonedTests,
    /// The most that a test may ask for.
    max_plugin_limits: PluginLimits,
}

#[derive(Debug)]
struct OwningTest {
    id: u64,
    /// The configuration is still being prepared: no load is generated yet.
    preparing: bool,
    /// How long loading the plugin may take.
    load_timeout: Duration,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AgentInner {
    /// How many threads of earlier tests cannot be stopped, and take a core or
    /// more from every other test.
    fn stuck_threads(&mut self) -> usize {
        netanvil_core::leftover_threads() + self.abandoned.stuck()
    }

    fn is_blocked(&mut self) -> bool {
        self.test.is_none() && self.stuck_threads() > 0
    }

    /// End test `id`. Does nothing if it no longer owns the node.
    fn release(&mut self, id: u64, outcome: Result<TestResult, String>) {
        if self.test.as_ref().is_some_and(|t| t.id == id) {
            self.test = None;
            self.state = NodeState::Idle;
            self.command_tx = None;
            self.last_outcome = Some(outcome);
        }
    }

    /// Move test `id` from preparing to running. False if it was abandoned.
    fn begin_run(&mut self, id: u64) -> bool {
        match &mut self.test {
            Some(test) if test.id == id => {
                test.preparing = false;
                true
            }
            _ => false,
        }
    }
}

/// Shared state for agent axum handlers.
#[derive(Clone)]
pub struct AgentState {
    inner: Arc<Mutex<AgentInner>>,
    start_timeout: Duration,
}

/// Agent server: long-lived HTTP server that accepts tests on demand.
///
/// Create with `new()` for plain HTTP or `with_tls()` for TLS/mTLS.
/// When running TLS, an optional plain HTTP metrics-only listener can be
/// started on a separate port so Prometheus can scrape without client certs.
pub struct AgentServer {
    listener: TcpListener,
    /// TLS server config (None = plain HTTP).
    tls_config: Option<Arc<rustls::ServerConfig>>,
    /// Optional plain HTTP listener for Prometheus metrics when running TLS.
    metrics_listener: Option<TcpListener>,
    /// Trusted SANs from leader certificates. When non-empty, the SAN
    /// verification middleware rejects requests from certs not in this list.
    trusted_sans: Vec<String>,
    start_timeout: Duration,
    inner: Arc<Mutex<AgentInner>>,
}

impl AgentServer {
    /// Create a plain HTTP agent (no TLS).
    ///
    /// `bind_addr` is the address to listen on (e.g. "0.0.0.0:9090" or "10.0.0.2:9090").
    /// `node_id` is an optional human-readable identifier for metrics/logging.
    pub fn new(bind_addr: &str, cores: usize, node_id: Option<String>) -> std::io::Result<Self> {
        let listener = listen(bind_addr)?;
        let inner = make_inner(listener.local_addr()?, cores, node_id);

        Ok(Self {
            listener,
            tls_config: None,
            metrics_listener: None,
            trusted_sans: Vec::new(),
            start_timeout: AGENT_START_TIMEOUT,
            inner,
        })
    }

    /// Create a TLS/mTLS agent with client certificate verification.
    ///
    /// `bind_addr` is the address to listen on (e.g. "0.0.0.0:9090" or "10.0.0.2:9090").
    /// `node_id` is an optional human-readable identifier for metrics/logging.
    pub fn with_tls(
        bind_addr: &str,
        cores: usize,
        node_id: Option<String>,
        tls: &TlsConfig,
    ) -> std::io::Result<Self> {
        let tls_config = netanvil_proto::tls::build_server_config(tls)
            .map_err(|e| std::io::Error::other(format!("TLS setup: {e}")))?;

        let listener = listen(bind_addr)?;
        let inner = make_inner(listener.local_addr()?, cores, node_id);

        Ok(Self {
            listener,
            tls_config: Some(tls_config),
            metrics_listener: None,
            trusted_sans: Vec::new(),
            start_timeout: AGENT_START_TIMEOUT,
            inner,
        })
    }

    /// The address that the agent listens on.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Also serve metrics over plain HTTP on this port, for Prometheus.
    /// Only meaningful when running in TLS mode — in plain HTTP mode,
    /// `/metrics/prometheus` is already available on the main port.
    pub fn set_metrics_port(&mut self, port: u16) -> std::io::Result<()> {
        self.metrics_listener = Some(listen(&format!("0.0.0.0:{port}"))?);
        Ok(())
    }

    /// Set trusted SANs for client certificate verification.
    /// When non-empty, only clients whose certificate SAN matches
    /// one of these values are allowed to make requests.
    /// Only effective when TLS is enabled.
    pub fn set_trusted_sans(&mut self, sans: Vec<String>) {
        self.trusted_sans = sans;
    }

    /// The most that a test may ask for as the limits of its plugin. By default,
    /// the plugins on all cores can use half of the memory.
    pub fn set_max_plugin_limits(&mut self, limits: PluginLimits) {
        self.inner.lock().unwrap().max_plugin_limits = limits;
    }

    pub fn max_plugin_limits(&self) -> PluginLimits {
        self.inner.lock().unwrap().max_plugin_limits
    }

    /// How long a test may take to start, [`AGENT_START_TIMEOUT`] by default.
    /// The leader's patience is fixed, so this should not be longer.
    pub fn set_start_timeout(&mut self, timeout: Duration) {
        self.start_timeout = timeout;
    }

    /// Run the agent server (blocking). Call from the main thread.
    ///
    /// Creates a single tokio `current_thread` runtime for all control-plane
    /// HTTP serving. When a metrics-only port is configured, both the main
    /// server and the metrics server run cooperatively on the same runtime.
    pub fn run(self) {
        // Set node_id on shared state so Prometheus metrics include it.
        {
            let agent = self.inner.lock().unwrap();
            agent.shared_state.set_node_id(agent.node_id.0.clone());
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio current_thread runtime for agent");

        let state = AgentState {
            inner: self.inner.clone(),
            start_timeout: self.start_timeout,
        };
        let router = agent_router(state.clone());
        let Self {
            listener,
            tls_config,
            metrics_listener,
            trusted_sans,
            ..
        } = self;

        rt.block_on(async move {
            // Build the main server future.
            let main_server = async {
                if let Some(tls_config) = tls_config {
                    // When TLS is enabled, apply SAN verification if trusted SANs are configured.
                    let router = if trusted_sans.is_empty() {
                        tracing::info!("SAN verification disabled (no --trusted-san configured)");
                        router
                    } else {
                        tracing::info!(
                            trusted_sans = ?trusted_sans,
                            "SAN verification enabled"
                        );
                        router.layer(identity::SanVerifierLayer::new(trusted_sans))
                    };

                    let rustls_config =
                        axum_server::tls_rustls::RustlsConfig::from_config(tls_config);
                    let acceptor = identity::CertExtractingAcceptor::new(rustls_config);
                    axum_server::from_tcp(listener)
                        .acceptor(acceptor)
                        .serve(router.into_make_service())
                        .await
                        .expect("agent TLS serve");
                } else {
                    let listener = tokio::net::TcpListener::from_std(listener)
                        .expect("register agent listener");
                    axum::serve(listener, router).await.expect("agent serve");
                }
            };

            // Optionally serve metrics on a separate plain HTTP port
            // (for Prometheus to scrape without TLS client certs).
            if let Some(listener) = metrics_listener {
                let metrics_app = Router::new()
                    .route("/metrics/prometheus", get(get_metrics_prometheus))
                    .route("/metrics", get(get_metrics))
                    .with_state(state);
                let listener =
                    tokio::net::TcpListener::from_std(listener).expect("register metrics listener");
                let metrics_server = axum::serve(listener, metrics_app);

                tokio::select! {
                    _ = main_server => {},
                    _ = metrics_server => {},
                }
            } else {
                main_server.await;
            }
        });
    }
}

/// Build the agent API router.
fn agent_router(state: AgentState) -> Router {
    Router::new()
        .route("/test/start", post(post_test_start))
        .route("/info", get(get_info))
        .route("/status", get(get_status))
        .route("/metrics", get(get_metrics))
        .route("/metrics/prometheus", get(get_metrics_prometheus))
        .route("/rate", put(put_rate))
        .route("/hold", put(put_hold).delete(delete_hold))
        .route("/controller", get(get_controller).put(put_controller))
        .route("/targets", put(put_targets))
        .route("/headers", put(put_headers))
        .route("/test/result", get(get_test_result))
        .route("/signal", put(put_signal))
        .route("/stop", post(post_stop))
        .fallback(handle_not_found)
        .with_state(state)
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

/// Helper: get command_tx from inner, or 409 if no test running.
fn require_command_tx(
    inner: &Mutex<AgentInner>,
) -> Result<flume::Sender<WorkerCommand>, (StatusCode, Json<ApiResponse>)> {
    let guard = inner.lock().unwrap();
    guard.command_tx.clone().ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            Json(ApiResponse::error("no test running")),
        )
    })
}

// --- Handlers ---------------------------------------------------------------

async fn get_status(State(state): State<AgentState>) -> Json<TestStatus> {
    let mut inner = state.inner.lock().unwrap();
    let mut status = inner.shared_state.get_status();
    if inner.is_blocked() {
        status.state = "stuck".into();
    }
    Json(status)
}

async fn get_metrics(State(state): State<AgentState>) -> impl IntoResponse {
    let inner = state.inner.lock().unwrap();
    match inner.shared_state.get_metrics() {
        Some(metrics) => Json(serde_json::to_value(metrics).unwrap()).into_response(),
        None => Json(ApiResponse::error("no metrics yet")).into_response(),
    }
}

async fn get_metrics_prometheus(State(state): State<AgentState>) -> impl IntoResponse {
    let inner = state.inner.lock().unwrap();
    let body = handlers::build_prometheus_body(&inner.shared_state);
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
}

async fn get_info(State(state): State<AgentState>) -> Json<NodeInfo> {
    let mut inner = state.inner.lock().unwrap();
    let blocked = inner.is_blocked();
    Json(NodeInfo {
        id: inner.node_id.clone(),
        addr: inner.listen_addr.clone(),
        cores: inner.cores,
        state: if blocked {
            NodeState::Failed
        } else {
            inner.state
        },
    })
}

async fn post_test_start(
    State(state): State<AgentState>,
    body: Result<Json<TestConfig>, JsonRejection>,
) -> impl IntoResponse {
    let config = match json_or_error(body) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };

    match start_test(&state, config).await {
        Ok(()) => Json(ApiResponse::success()).into_response(),
        Err(e) => {
            tracing::warn!("test rejected: {}", e.message());
            (e.status(), Json(ApiResponse::error(e.message()))).into_response()
        }
    }
}

async fn get_test_result(State(state): State<AgentState>) -> impl IntoResponse {
    let inner = state.inner.lock().unwrap();
    match &inner.last_outcome {
        Some(Ok(r)) => Json(serde_json::to_value(r).unwrap()).into_response(),
        Some(Err(e)) => (
            StatusCode::NOT_FOUND,
            Json(ApiResponse::error(format!("the last test failed: {e}"))),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(ApiResponse::error("no test result available")),
        )
            .into_response(),
    }
}

async fn put_rate(
    State(state): State<AgentState>,
    body: Result<Json<UpdateRateRequest>, JsonRejection>,
) -> impl IntoResponse {
    let rps = handlers::accept_rate(&json_or_error(body)?)?;
    let tx = require_command_tx(&state.inner)?;
    // Agent-level PUT /rate uses UpdateRate (not Hold) because agents run
    // StaticRateController and the leader distributes rate shares this way.
    let _ = tx.send(WorkerCommand::UpdateRate(rps));
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(ApiResponse::success()))
}

async fn put_hold(
    State(state): State<AgentState>,
    body: Result<Json<UpdateRateRequest>, JsonRejection>,
) -> impl IntoResponse {
    let rps = handlers::accept_rate(&json_or_error(body)?)?;
    let tx = require_command_tx(&state.inner)?;
    let _ = tx.send(WorkerCommand::Hold(HoldCommand::Hold(rps)));
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(serde_json::json!({
        "ok": true,
        "held_rps": rps,
        "controller_paused": true,
    })))
}

async fn delete_hold(State(state): State<AgentState>) -> impl IntoResponse {
    let tx = require_command_tx(&state.inner)?;
    let _ = tx.send(WorkerCommand::Hold(HoldCommand::Release));
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(serde_json::json!({"ok": true, "resumed": true})))
}

async fn get_controller(State(state): State<AgentState>) -> impl IntoResponse {
    let tx = match require_command_tx(&state.inner) {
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
    State(state): State<AgentState>,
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
    let tx = match require_command_tx(&state.inner) {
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
    State(state): State<AgentState>,
    body: Result<Json<UpdateTargetsRequest>, JsonRejection>,
) -> impl IntoResponse {
    let body = match json_or_error(body) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let tx = match require_command_tx(&state.inner) {
        Ok(tx) => tx,
        Err(e) => return e.into_response(),
    };
    let protocol = state.inner.lock().unwrap().shared_state.protocol();
    let targets = match handlers::accept_targets(protocol, body.targets).await {
        Ok(targets) => targets,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(ApiResponse::error(e))).into_response(),
    };
    let _ = tx.send(WorkerCommand::UpdateTargets(targets));
    Json(ApiResponse::success()).into_response()
}

async fn put_headers(
    State(state): State<AgentState>,
    body: Result<Json<UpdateMetadataRequest>, JsonRejection>,
) -> impl IntoResponse {
    let body = json_or_error(body)?;
    let tx = require_command_tx(&state.inner)?;
    let _ = tx.send(WorkerCommand::UpdateMetadata(body.headers));
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(ApiResponse::success()))
}

async fn put_signal(
    State(state): State<AgentState>,
    body: Result<Json<PushSignalRequest>, JsonRejection>,
) -> impl IntoResponse {
    let body = json_or_error(body)?;
    tracing::debug!(name = %body.name, value = body.value, "received pushed signal");
    let inner = state.inner.lock().unwrap();
    inner.shared_state.push_signal(body.name, body.value);
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(ApiResponse::success()))
}

async fn post_stop(State(state): State<AgentState>) -> impl IntoResponse {
    let tx = require_command_tx(&state.inner)?;
    let _ = tx.send(WorkerCommand::Stop);
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(ApiResponse::success()))
}

// --- Shared logic -----------------------------------------------------------

fn listen(addr: &str) -> std::io::Result<TcpListener> {
    let listener = TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn make_inner(addr: SocketAddr, cores: usize, node_id: Option<String>) -> Arc<Mutex<AgentInner>> {
    let node_id = node_id.unwrap_or_else(|| {
        let hostname = hostname::get()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "unknown".into());
        format!("{hostname}:{}", addr.port())
    });

    Arc::new(Mutex::new(AgentInner {
        node_id: NodeId(node_id),
        listen_addr: addr.to_string(),
        cores,
        state: NodeState::Idle,
        shared_state: SharedState::new(),
        command_tx: None,
        last_outcome: None,
        test: None,
        tests_started: 0,
        abandoned: AbandonedTests::default(),
        max_plugin_limits: default_plugin_limits(cores),
    }))
}

/// Why a test was not started.
enum StartError {
    AlreadyRunning,
    /// Threads of earlier tests are still running.
    Blocked(String),
    /// The configuration cannot be run on this node.
    Rejected(String),
    /// The configuration is fine but the test did not come up.
    Failed(String),
}

impl StartError {
    fn status(&self) -> StatusCode {
        match self {
            Self::AlreadyRunning | Self::Blocked(_) => StatusCode::CONFLICT,
            Self::Rejected(_) => StatusCode::BAD_REQUEST,
            Self::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn message(&self) -> &str {
        match self {
            Self::AlreadyRunning => "test already running",
            Self::Blocked(m) | Self::Rejected(m) | Self::Failed(m) => m,
        }
    }
}

impl From<NetAnvilError> for StartError {
    fn from(e: NetAnvilError) -> Self {
        match e {
            NetAnvilError::Config(_) => Self::Rejected(e.to_string()),
            _ => Self::Failed(e.to_string()),
        }
    }
}

/// Start a test and wait until it accepts commands.
///
/// The test runs on its own thread; the wait is asynchronous so that the
/// server keeps answering. When the wait ends early, because of the timeout or
/// because the client went away and axum dropped this future, nobody knows
/// about the test any more, so it must not generate load: see [`StartGuard`].
async fn start_test(state: &AgentState, config: TestConfig) -> Result<(), StartError> {
    config.validate()?;
    wait_until_free(&state.inner).await?;
    let started = spawn_test(&state.inner, config)?;
    let mut guard = StartGuard {
        inner: state.inner.clone(),
        id: started.id,
        stop: Some(started.stop),
        reason: "the client that started the test went away",
    };
    match tokio::time::timeout(state.start_timeout, started.ready.recv_async()).await {
        Ok(Ok(())) => {
            guard.stop = None;
            Ok(())
        }
        // The sender is dropped without a message when the test ends early.
        Ok(Err(_)) => Err(match started.error.recv_async().await {
            Ok(e) => e.into(),
            Err(_) => StartError::Failed("the test ended during startup".into()),
        }),
        Err(_) => {
            guard.reason = "test startup timed out";
            Err(StartError::Failed(guard.reason.into()))
        }
    }
}

/// Give threads of the previous test a moment to end. If they do not, a new
/// test would have to share its cores with them.
async fn wait_until_free(inner: &Mutex<AgentInner>) -> Result<(), StartError> {
    for _ in 0..100 {
        if !inner.lock().unwrap().is_blocked() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let stuck = inner.lock().unwrap().stuck_threads();
    Err(StartError::Blocked(format!(
        "{stuck} threads of earlier tests do not stop, probably because of their plugins; \
         restart the agent if this does not change"
    )))
}

/// Abandons a test on drop, unless `stop` was taken because it started.
///
/// A test that is still preparing loses the node at once, however long its
/// thread goes on: a plugin may take long to load. The thread checks that it
/// still owns the node before it generates load. A test past that point
/// keeps the node until it has stopped.
struct StartGuard {
    inner: Arc<Mutex<AgentInner>>,
    id: u64,
    stop: Option<flume::Sender<WorkerCommand>>,
    reason: &'static str,
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        let Some(stop) = self.stop.take() else { return };
        let mut agent = self.inner.lock().unwrap();
        match &mut agent.test {
            Some(test) if test.id == self.id => {
                tracing::warn!("abandoning a test that did not start: {}", self.reason);
                if test.preparing {
                    let load_timeout = test.load_timeout;
                    if let Some(thread) = test.thread.take() {
                        agent.abandoned.add(thread, load_timeout);
                    }
                    agent.release(self.id, Err(self.reason.into()));
                } else {
                    let _ = stop.send(WorkerCommand::Stop);
                }
            }
            _ => {}
        }
    }
}

struct Started {
    id: u64,
    ready: flume::Receiver<()>,
    /// Receives the error of a test that failed.
    error: flume::Receiver<NetAnvilError>,
    stop: flume::Sender<WorkerCommand>,
}

fn spawn_test(
    inner: &Arc<Mutex<AgentInner>>,
    mut config: TestConfig,
) -> Result<Started, StartError> {
    let (command_tx, command_rx) = flume::unbounded();
    let (id, shared_state) = {
        let mut agent = inner.lock().unwrap();
        if agent.test.is_some() {
            return Err(StartError::AlreadyRunning);
        }

        // Override auto-detect with the agent's pre-computed core count.
        // After CPU isolation, the engine thread's affinity mask may be
        // restricted to the housekeeping core, causing available_parallelism()
        // to return 1. Use the value computed at agent startup (before isolation).
        if config.num_cores == 0 {
            config.num_cores = agent.cores;
        }
        check_plugin_limits(&config, &agent.max_plugin_limits, agent.cores)
            .map_err(StartError::Rejected)?;

        agent.tests_started += 1;
        let id = agent.tests_started;
        agent.test = Some(OwningTest {
            id,
            preparing: true,
            load_timeout: config
                .plugin
                .as_ref()
                .map_or(Duration::ZERO, |plugin| plugin.limits.load_timeout()),
            thread: None,
        });
        agent.state = NodeState::Running;
        agent.shared_state = SharedState::new();
        agent.shared_state.set_node_id(agent.node_id.0.clone());
        agent.shared_state.set_protocol(config.protocol_kind());
        agent.command_tx = Some(command_tx.clone());
        agent.last_outcome = None;
        (id, agent.shared_state.clone())
    };

    let (ready_tx, ready_rx) = flume::bounded(1);
    let (error_tx, error_rx) = flume::bounded(1);
    let inner_clone = inner.clone();
    let spawned = std::thread::Builder::new()
        .name("netanvil-agent-test".into())
        .spawn(move || {
            let progress = shared_state.clone();
            let signals = shared_state.clone();
            let hooks = Hooks::new()
                .on_progress(move |update| progress.update_from_progress(update))
                .commands(command_rx)
                .pushed_signals(move || signals.pushed_signals())
                .ready(ready_tx);
            let begin_run = || inner_clone.lock().unwrap().begin_run(id);
            let Some(result) = run_unless_abandoned(config, hooks, begin_run) else {
                return;
            };
            match &result {
                Ok(r) => tracing::info!(
                    total_requests = r.total_requests,
                    total_errors = r.total_errors,
                    "test completed"
                ),
                Err(e) => tracing::error!("test failed: {e}"),
            }
            let (outcome, error) = match result {
                Ok(r) => (Ok(r), None),
                Err(e) => (Err(e.to_string()), Some(e)),
            };
            inner_clone.lock().unwrap().release(id, outcome);
            // Only now, so that a client told of a failure finds the node idle.
            if let Some(e) = error {
                let _ = error_tx.send(e);
            }

            // Defer metrics reset so the leader (and Prometheus) can fetch
            // final metrics before they're cleared. The next test start also
            // resets metrics, so this is just a cleanup backstop.
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(5));
                shared_state.reset_metrics();
                tracing::debug!("deferred metrics reset complete");
            });
        });
    let mut agent = inner.lock().unwrap();
    match spawned {
        // It may have ended already.
        Ok(thread) => {
            if let Some(test) = agent.test.as_mut().filter(|test| test.id == id) {
                test.thread = Some(thread);
            }
        }
        Err(e) => {
            let reason = format!("spawn test thread: {e}");
            agent.release(id, Err(reason.clone()));
            return Err(StartError::Failed(reason));
        }
    }
    drop(agent);

    Ok(Started {
        id,
        ready: ready_rx,
        error: error_rx,
        stop: command_tx,
    })
}

/// Prepare and run a test. `begin_run` is asked in between; `None` means that
/// it said no.
///
/// A panic becomes an error: an agent has to survive whatever a configuration
/// provokes and be ready for the next test.
fn run_unless_abandoned(
    config: TestConfig,
    hooks: Hooks,
    begin_run: impl FnOnce() -> bool,
) -> Option<netanvil_types::Result<TestResult>> {
    let run = || match netanvil_runner::prepare(config) {
        Err(e) => Some(Err(e)),
        Ok(test) => begin_run().then(|| test.run(hooks)),
    };
    // Nothing the closure touches is used after a panic.
    catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|panic| {
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("unknown reason");
        Some(Err(NetAnvilError::Other(format!(
            "the test panicked: {message}"
        ))))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_becomes_an_error() {
        let config = TestConfig {
            targets: vec!["http://127.0.0.1:9".into()],
            ..Default::default()
        };
        let outcome = run_unless_abandoned(config.clone(), Hooks::new(), || panic!("boom {}", 1));
        let error = outcome.unwrap().unwrap_err().to_string();
        assert!(error.contains("boom 1"), "{error}");

        assert!(run_unless_abandoned(config, Hooks::new(), || false).is_none());
    }

    #[test]
    fn only_the_owner_can_release_the_node() {
        let inner = make_inner("127.0.0.1:1".parse().unwrap(), 1, None);
        let mut agent = inner.lock().unwrap();
        agent.test = Some(OwningTest {
            id: 2,
            preparing: true,
            load_timeout: Duration::ZERO,
            thread: None,
        });
        agent.state = NodeState::Running;
        assert!(!agent.begin_run(1));
        agent.release(1, Err("stale".into()));
        assert_eq!(agent.state, NodeState::Running);
        assert!(agent.begin_run(2));
        agent.release(2, Err("over".into()));
        assert_eq!(agent.state, NodeState::Idle);
        assert!(matches!(&agent.last_outcome, Some(Err(e)) if e == "over"));
    }
}
