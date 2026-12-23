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
//! An operator starts a test with `POST /test/start`. A leader uses the commands
//! under `/cluster` instead, which name the test that they are about.

use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use netanvil_core::WorkerCommand;
use netanvil_types::{
    ControllerView, HoldCommand, NodeId, NodeInfo, PluginLimits, TestConfig, TlsConfig,
};

use netanvil_api::handlers;
use netanvil_proto::cluster::{NodeDescription, MAX_BODY_BYTES, PROTOCOL_VERSION, RELEASE};
use netanvil_proto::*;

use crate::lifecycle::{Agent, Outcome, StartError};
use crate::{cluster, identity};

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
    agent: Agent,
}

impl AgentServer {
    /// Create a plain HTTP agent (no TLS).
    ///
    /// `bind_addr` is the address to listen on (e.g. "0.0.0.0:9090" or "10.0.0.2:9090").
    /// `node_id` is an optional human-readable identifier for metrics/logging.
    pub fn new(bind_addr: &str, cores: usize, node_id: Option<String>) -> std::io::Result<Self> {
        let listener = listen(bind_addr)?;
        let agent = make_agent(listener.local_addr()?, cores, node_id);

        Ok(Self {
            listener,
            tls_config: None,
            metrics_listener: None,
            trusted_sans: Vec::new(),
            agent,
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
        let agent = make_agent(listener.local_addr()?, cores, node_id);

        Ok(Self {
            listener,
            tls_config: Some(tls_config),
            metrics_listener: None,
            trusted_sans: Vec::new(),
            agent,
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
    /// Creates a single tokio `current_thread` runtime for all control-plane
    /// HTTP serving. When a metrics-only port is configured, both the main
    /// server and the metrics server run cooperatively on the same runtime.
    pub fn run(self) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio current_thread runtime for agent");

        let state = self.agent;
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
fn agent_router(state: Agent) -> Router {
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
        .merge(cluster::routes())
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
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

/// Same, for commands that change the rate. That of a leader's test is up to
/// the leader, which would overwrite the change.
fn rate_commands(agent: &Agent) -> Result<flume::Sender<WorkerCommand>, Refused> {
    match agent.lock().active_test() {
        Some(test) if test.owner.is_some() => Err(conflict(format!(
            "the rate is set by the leader: this agent is running {}",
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
    let tx = rate_commands(&state)?;
    let _ = tx.send(WorkerCommand::UpdateRate(rps));
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(ApiResponse::success()))
}

async fn put_hold(
    State(state): State<Agent>,
    body: Result<Json<UpdateRateRequest>, JsonRejection>,
) -> impl IntoResponse {
    let rps = handlers::accept_rate(&json_or_error(body)?)?;
    let tx = rate_commands(&state)?;
    let _ = tx.send(WorkerCommand::Hold(HoldCommand::Hold(rps)));
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(serde_json::json!({
        "ok": true,
        "held_rps": rps,
        "controller_paused": true,
    })))
}

async fn delete_hold(State(state): State<Agent>) -> impl IntoResponse {
    let tx = rate_commands(&state)?;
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
    let tx = match rate_commands(&state) {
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
    let tx = match commands(&state) {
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
    let tx = commands(&state)?;
    let _ = tx.send(WorkerCommand::UpdateMetadata(body.headers));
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
            if test.owner.is_some() {
                test.abandon("stopped through the agent's own API");
            } else {
                test.stop();
            }
            Ok(Json(ApiResponse::success()))
        }
        _ => Err(conflict("no test running")),
    }
}

// --- Shared logic -----------------------------------------------------------

fn listen(addr: &str) -> std::io::Result<TcpListener> {
    let listener = TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn make_agent(addr: SocketAddr, cores: usize, node_id: Option<String>) -> Agent {
    let node_id = node_id.unwrap_or_else(|| {
        let hostname = hostname::get()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "unknown".into());
        format!("{hostname}:{}", addr.port())
    });
    Agent::new(
        NodeId(node_id),
        addr.to_string(),
        cores,
        AGENT_START_TIMEOUT,
    )
}
