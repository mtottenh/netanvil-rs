use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::{header, Method, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use netanvil_core::WorkerCommand;
use netanvil_serve::{Access, Role, Route, Routes, Service};
use netanvil_types::{ControllerView, HoldCommand};
use utoipa::OpenApi;
use utoipa_scalar::Scalar;

use crate::handlers;
use crate::state::SharedState;
use netanvil_proto::*;

/// Handle to a running control server. Drop to shut down.
pub struct ControlServerHandle {
    _thread: std::thread::JoinHandle<()>,
}

/// Shared state for control server handlers.
#[derive(Clone)]
pub struct ControlState {
    pub shared_state: SharedState,
    pub command_tx: flume::Sender<WorkerCommand>,
    /// Somebody has told the test to stop.
    stopping: Arc<AtomicBool>,
}

/// HTTP control server for a running load test.
///
/// Runs on a background `std::thread` using a single-threaded tokio runtime
/// with axum. Communicates with the coordinator via:
/// - `flume::Sender<WorkerCommand>` for injecting commands
/// - `SharedState` (Arc<Mutex>) for reading live metrics
pub struct ControlServer {
    service: Service,
    shared_state: SharedState,
    command_tx: flume::Sender<WorkerCommand>,
}

impl ControlServer {
    /// Listen on a port, or an address and a port, for clients that `access`
    /// lets in. See [`Access::listen`].
    ///
    /// Requests are answered once the server is spawned.
    pub fn new(
        bind_addr: &str,
        access: Access,
        shared_state: SharedState,
        command_tx: flume::Sender<WorkerCommand>,
    ) -> std::io::Result<Self> {
        Ok(Self {
            service: Service::bind(bind_addr, access)?,
            shared_state,
            command_tx,
        })
    }

    /// The address that the server listens on.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.service.local_addr()
    }

    /// Spawn the server on a background thread.
    pub fn spawn(self) -> ControlServerHandle {
        let thread = std::thread::Builder::new()
            .name("netanvil-api".into())
            .spawn(move || self.run())
            .expect("spawn API server thread");
        ControlServerHandle { _thread: thread }
    }

    fn run(self) {
        let _responsive = netanvil_core::priority::stay_responsive();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio current_thread runtime for control API");

        rt.block_on(async move {
            let state = ControlState {
                shared_state: self.shared_state,
                command_tx: self.command_tx,
                stopping: Arc::default(),
            };

            let served = self.service.serve(routes().with_state(state)).await;
            served.expect("control API serve");
        });
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(
        get_status, get_metrics, get_metrics_prometheus,
        put_rate, put_hold, delete_hold,
        get_controller, put_controller,
        put_targets, put_headers, put_signal, post_stop,
    ),
    components(schemas(
        TestStatus, MetricsView, ApiResponse,
        UpdateRateRequest, UpdateTargetsRequest,
        UpdateMetadataRequest, PushSignalRequest,
    )),
    tags((name = "control", description = "Mid-test control endpoints"))
)]
pub struct ControlApiDoc;

/// What the control API answers to.
pub fn route_list() -> Vec<Route> {
    routes().list().to_vec()
}

fn routes() -> Routes<ControlState> {
    use Role::{Control, Metrics};
    Routes::default()
        .page("/docs", Scalar::new(ControlApiDoc::openapi()).to_html())
        .add(Metrics, Method::GET, "/metrics", get_metrics)
        .add(
            Metrics,
            Method::GET,
            "/metrics/prometheus",
            get_metrics_prometheus,
        )
        .add(Control, Method::GET, "/status", get_status)
        .add(Control, Method::PUT, "/rate", put_rate)
        .add(Control, Method::PUT, "/hold", put_hold)
        .add(Control, Method::DELETE, "/hold", delete_hold)
        .add(Control, Method::GET, "/controller", get_controller)
        .add(Control, Method::PUT, "/controller", put_controller)
        .add(Control, Method::PUT, "/targets", put_targets)
        .add(Control, Method::PUT, "/headers", put_headers)
        .add(Control, Method::PUT, "/signal", put_signal)
        .add(Control, Method::POST, "/stop", post_stop)
        .fallback(handle_not_found)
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

// --- Handlers ---------------------------------------------------------------

#[utoipa::path(get, path = "/status",
    responses((status = 200, body = TestStatus)),
    tag = "control")]
async fn get_status(State(state): State<ControlState>) -> Json<TestStatus> {
    Json(state.shared_state.get_status())
}

#[utoipa::path(get, path = "/metrics",
    responses(
        (status = 200, body = MetricsView),
        (status = 200, body = ApiResponse, description = "No metrics yet"),
    ),
    tag = "control")]
async fn get_metrics(State(state): State<ControlState>) -> impl IntoResponse {
    match state.shared_state.get_metrics() {
        Some(metrics) => Json(serde_json::to_value(metrics).unwrap()).into_response(),
        None => Json(ApiResponse::error("no metrics yet")).into_response(),
    }
}

#[utoipa::path(get, path = "/metrics/prometheus",
    responses((status = 200, description = "Prometheus text exposition format")),
    tag = "control")]
async fn get_metrics_prometheus(State(state): State<ControlState>) -> impl IntoResponse {
    let body = handlers::build_prometheus_body(&state.shared_state);
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
}

#[utoipa::path(put, path = "/rate",
    request_body = UpdateRateRequest,
    responses((status = 200, body = ApiResponse), (status = 400, body = ApiResponse)),
    tag = "control")]
async fn put_rate(
    State(state): State<ControlState>,
    body: Result<Json<UpdateRateRequest>, JsonRejection>,
) -> impl IntoResponse {
    let rps = handlers::accept_rate(&json_or_error(body)?)?;
    tracing::warn!(rps, "PUT /rate is deprecated, use PUT /hold instead");
    let _ = state
        .command_tx
        .send(WorkerCommand::Hold(HoldCommand::Hold(rps)));
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(ApiResponse::success()))
}

#[utoipa::path(put, path = "/hold",
    request_body = UpdateRateRequest,
    responses((status = 200, description = "Hold rate response"), (status = 400, body = ApiResponse)),
    tag = "control")]
async fn put_hold(
    State(state): State<ControlState>,
    body: Result<Json<UpdateRateRequest>, JsonRejection>,
) -> impl IntoResponse {
    let rps = handlers::accept_rate(&json_or_error(body)?)?;
    let _ = state
        .command_tx
        .send(WorkerCommand::Hold(HoldCommand::Hold(rps)));
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(serde_json::json!({
        "ok": true,
        "held_rps": rps,
        "controller_paused": true,
    })))
}

#[utoipa::path(delete, path = "/hold",
    responses((status = 200, description = "Release hold response")),
    tag = "control")]
async fn delete_hold(State(state): State<ControlState>) -> Json<serde_json::Value> {
    let _ = state
        .command_tx
        .send(WorkerCommand::Hold(HoldCommand::Release));
    Json(serde_json::json!({"ok": true, "resumed": true}))
}

#[utoipa::path(get, path = "/controller",
    responses(
        (status = 200, description = "Controller state"),
        (status = 500, body = ApiResponse),
    ),
    tag = "control")]
async fn get_controller(State(state): State<ControlState>) -> impl IntoResponse {
    let (response_tx, response_rx) = flume::bounded::<ControllerView>(1);
    let _ = state
        .command_tx
        .send(WorkerCommand::ControllerInfo { response_tx });
    match tokio::time::timeout(Duration::from_secs(10), response_rx.recv_async()).await {
        Ok(Ok(view)) => Json(serde_json::to_value(view).unwrap()).into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiResponse::error("timeout waiting for coordinator")),
        )
            .into_response(),
    }
}

#[utoipa::path(put, path = "/controller",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "Controller update response"),
        (status = 400, body = ApiResponse),
        (status = 500, body = ApiResponse),
    ),
    tag = "control")]
async fn put_controller(
    State(state): State<ControlState>,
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
                .into_response();
        }
    };
    let (response_tx, response_rx) = flume::bounded(1);
    let _ = state.command_tx.send(WorkerCommand::ControllerUpdate {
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

#[utoipa::path(put, path = "/targets",
    request_body = UpdateTargetsRequest,
    responses((status = 200, body = ApiResponse), (status = 400, body = ApiResponse)),
    tag = "control")]
async fn put_targets(
    State(state): State<ControlState>,
    body: Result<Json<UpdateTargetsRequest>, JsonRejection>,
) -> impl IntoResponse {
    let body = match json_or_error(body) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let targets = match handlers::accept_targets(state.shared_state.protocol(), body.targets).await
    {
        Ok(targets) => targets,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(ApiResponse::error(e))).into_response(),
    };
    let _ = state.command_tx.send(WorkerCommand::UpdateTargets(targets));
    Json(ApiResponse::success()).into_response()
}

#[utoipa::path(put, path = "/headers",
    request_body = UpdateMetadataRequest,
    responses((status = 200, body = ApiResponse), (status = 400, body = ApiResponse)),
    tag = "control")]
async fn put_headers(
    State(state): State<ControlState>,
    body: Result<Json<UpdateMetadataRequest>, JsonRejection>,
) -> impl IntoResponse {
    let body = json_or_error(body)?;
    let (protocol, length) = (
        state.shared_state.protocol(),
        state.shared_state.body_length(),
    );
    let headers = handlers::accept_headers(protocol, length, body.headers)?;
    let _ = state
        .command_tx
        .send(WorkerCommand::UpdateMetadata(headers));
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(ApiResponse::success()))
}

#[utoipa::path(put, path = "/signal",
    request_body = PushSignalRequest,
    responses((status = 200, body = ApiResponse)),
    tag = "control")]
async fn put_signal(
    State(state): State<ControlState>,
    body: Result<Json<PushSignalRequest>, JsonRejection>,
) -> impl IntoResponse {
    let body = json_or_error(body)?;
    tracing::debug!(name = %body.name, value = body.value, "received pushed signal");
    state.shared_state.push_signal(body.name, body.value);
    Ok::<_, (StatusCode, Json<ApiResponse>)>(Json(ApiResponse::success()))
}

#[utoipa::path(post, path = "/stop",
    responses((status = 200, body = ApiResponse)),
    tag = "control")]
async fn post_stop(State(state): State<ControlState>) -> Json<ApiResponse> {
    // The second time, whoever it is does not want to wait for the requests in
    // flight any longer.
    let command = match state.stopping.swap(true, Ordering::Relaxed) {
        false => WorkerCommand::Stop,
        true => WorkerCommand::StopNow,
    };
    let _ = state.command_tx.send(command);
    Json(ApiResponse::success())
}
