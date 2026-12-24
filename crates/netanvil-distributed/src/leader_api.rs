//! HTTP API server for the leader daemon.
//!
//! Provides CRUD endpoints for test lifecycle management, live metrics,
//! and agent status. Backed by `TestQueue` for execution and
//! `ResultStore` for persistence.

use std::sync::{Arc, Mutex};

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;

use netanvil_serve::{Role, Route, Routes, Service};
use netanvil_types::check_rps;
use utoipa::OpenApi;
use utoipa_scalar::Scalar;

use crate::coordinator::{AgentStatus, DistributedProgressUpdate};
use crate::leader_server;
use crate::test_info::{format_timestamp, TestId, TestInfo, TestSpec, TestStatus};
use crate::test_queue::{CancelResult, EnqueueError, TestQueue};

/// Shared state for the leader API server.
pub struct LeaderApiState {
    pub queue: TestQueue,
    /// The agents as last seen, for the /agents endpoint.
    pub agents: Arc<Mutex<Vec<AgentStatus>>>,
    /// Prometheus metrics from the latest running test.
    pub leader_metrics: crate::LeaderMetricsState,
}

/// Serve the leader API. Async — call from a shared tokio runtime.
pub async fn serve(service: Service, state: Arc<LeaderApiState>) -> std::io::Result<()> {
    service.serve(routes().with_state(state)).await
}

#[derive(OpenApi)]
#[openapi(
    components(schemas(TestId, TestStatus, TestInfo)),
    tags((name = "tests", description = "Test lifecycle management"),
         (name = "agents", description = "Agent discovery"),
         (name = "system", description = "Health and metrics"))
)]
pub struct LeaderApiDoc;

/// What the API of a leader daemon answers to.
pub fn route_list() -> Vec<Route> {
    routes().list().to_vec()
}

fn routes() -> Routes<Arc<LeaderApiState>> {
    use Role::{Control, Metrics, Nobody};
    Routes::default()
        .add(Nobody, Method::GET, "/health", health)
        .page("/docs", Scalar::new(LeaderApiDoc::openapi()).to_html())
        .add(
            Metrics,
            Method::GET,
            "/metrics/prometheus",
            prometheus_metrics,
        )
        .add(Control, Method::POST, "/tests", create_test)
        .add(Control, Method::GET, "/tests", list_tests)
        .add(Control, Method::GET, "/tests/{id}", get_test)
        .add(Control, Method::DELETE, "/tests/{id}", cancel_test)
        .add(Control, Method::GET, "/tests/{id}/result", get_result)
        .add(Control, Method::GET, "/tests/{id}/metrics", get_metrics)
        .add(Control, Method::PUT, "/tests/{id}/rate", put_rate)
        .add(Control, Method::PUT, "/tests/{id}/signal", put_signal)
        .add(Control, Method::PUT, "/tests/{id}/hold", put_hold)
        .add(Control, Method::DELETE, "/tests/{id}/hold", delete_hold)
        .add(
            Control,
            Method::GET,
            "/tests/{id}/controller",
            get_controller,
        )
        .add(
            Control,
            Method::PUT,
            "/tests/{id}/controller",
            put_controller,
        )
        .add(Control, Method::GET, "/agents", list_agents)
        .fallback(handle_not_found)
}

async fn handle_not_found() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({"ok": false, "error": "not found"})),
    )
}

/// Extract JSON body, returning error JSON on parse failure.
fn json_or_error<T: serde::de::DeserializeOwned>(
    result: Result<Json<T>, JsonRejection>,
) -> Result<T, (StatusCode, Json<serde_json::Value>)> {
    match result {
        Ok(Json(v)) => Ok(v),
        Err(rejection) => Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": format!("invalid JSON: {rejection}")})),
        )),
    }
}

// --- Query params -----------------------------------------------------------

#[derive(Deserialize)]
struct ListTestsQuery {
    status: Option<String>,
    limit: Option<usize>,
}

// --- Handlers ---------------------------------------------------------------

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({"ok": true}))
}

async fn prometheus_metrics(State(state): State<Arc<LeaderApiState>>) -> impl IntoResponse {
    leader_server::handle_prometheus(State(state.leader_metrics.clone())).await
}

async fn create_test(
    State(state): State<Arc<LeaderApiState>>,
    body: Result<Json<TestSpec>, JsonRejection>,
) -> impl IntoResponse {
    let spec = match json_or_error(body) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };

    let id = match state.queue.enqueue(spec) {
        Ok(id) => id,
        Err(e) => {
            let (status, error) = match e {
                EnqueueError::Invalid(e) => (StatusCode::BAD_REQUEST, format!("invalid spec: {e}")),
                EnqueueError::Storage(_) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            };
            return (
                status,
                Json(serde_json::json!({"ok": false, "error": error})),
            )
                .into_response();
        }
    };
    let info = state.queue.get_info(&id);

    Json(serde_json::json!({
        "ok": true,
        "test": info,
    }))
    .into_response()
}

async fn list_tests(
    State(state): State<Arc<LeaderApiState>>,
    Query(params): Query<ListTestsQuery>,
) -> Json<serde_json::Value> {
    let mut tests = state.queue.list();

    if let Some(ref status_filter) = params.status {
        tests.retain(|t| format!("{}", t.status) == *status_filter);
    }
    if let Some(n) = params.limit {
        tests.truncate(n);
    }

    Json(serde_json::json!({"tests": tests}))
}

async fn get_test(
    State(state): State<Arc<LeaderApiState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let id = TestId(id);
    let info = match state.queue.get_info(&id) {
        Some(i) => i,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"ok": false, "error": "test not found"})),
            )
                .into_response()
        }
    };

    let progress = state.queue.get_progress(&id);

    let mut resp = serde_json::to_value(&info).unwrap_or_default();
    if let Some(p) = progress {
        resp["progress"] = live_metrics(&p);
    }

    if let Some(entry) = state.queue.get_entry(&id) {
        resp["config"] = serde_json::to_value(&entry.spec).unwrap_or_default();
    }

    Json(resp).into_response()
}

async fn get_result(
    State(state): State<Arc<LeaderApiState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let id = TestId(id);
    let Some((info, result)) = state.queue.get_finished(&id) else {
        let error = match state.queue.get_info(&id) {
            Some(_) => "test not yet complete",
            None => "test not found",
        };
        let body = serde_json::json!({"ok": false, "error": error});
        return (StatusCode::NOT_FOUND, Json(body)).into_response();
    };
    Json(serde_json::json!({
        "id": info.id,
        "status": info.status,
        "started_at": info.started_at,
        "completed_at": info.completed_at,
        "result": result,
        "error": info.error,
        "not_stored": info.not_stored,
    }))
    .into_response()
}

/// Latencies are those of the latest window, `null` if nothing completed in it.
fn live_metrics(p: &DistributedProgressUpdate) -> serde_json::Value {
    let ms = |ns: Option<u64>| ns.map(|ns| ns as f64 / 1e6);
    let mbps = |bytes: Option<f64>| bytes.map(|bytes| bytes * 8.0 / 1e6);
    let w = &p.window;
    serde_json::json!({
        "elapsed_secs": p.elapsed.as_secs_f64(),
        "remaining_secs": p.remaining.as_secs_f64(),
        "target_rps": p.target_rps,
        "current_rps": w.request_rate,
        "total_requests": p.counts.requests,
        "total_errors": p.counts.errors,
        "timeouts": p.counts.timeouts,
        "rejected": p.counts.rejected,
        "not_connected": p.counts.not_connected,
        "broken": p.counts.broken(),
        "client_errors": p.counts.client_errors,
        "generator_errors": p.counts.generator_errors,
        "in_flight_drops": p.counts.in_flight_drops,
        "active_nodes": p.active_nodes,
        "latency_p50_ms": ms(w.latency_p50_ns),
        "latency_p90_ms": ms(w.latency_p90_ns),
        "latency_p99_ms": ms(w.latency_p99_ns),
        "service_time_p99_ms": ms(w.service_time_p99_ns),
        "throughput_send_mbps": mbps(w.throughput_send_bps),
        "throughput_recv_mbps": mbps(w.throughput_recv_bps),
    })
}

async fn get_metrics(
    State(state): State<Arc<LeaderApiState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let id = TestId(id);
    match state.queue.get_progress(&id) {
        Some(p) => Json(live_metrics(&p)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"ok": false, "error": "no live metrics (test not running or wrong id)"})),
        )
            .into_response(),
    }
}

/// The `rps` of a rate or hold request.
fn requested_rps(
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Result<f64, (StatusCode, Json<serde_json::Value>)> {
    let body = json_or_error(body)?;
    let rps = match body.get("rps").and_then(|v| v.as_f64()) {
        Some(rps) => check_rps("rps", rps)
            .map(|()| rps)
            .map_err(|e| e.to_string()),
        None => Err("missing 'rps' field".into()),
    };
    rps.map_err(|error| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": error})),
        )
    })
}

async fn put_rate(
    State(state): State<Arc<LeaderApiState>>,
    Path(id): Path<String>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> impl IntoResponse {
    let rps = match requested_rps(body) {
        Ok(rps) => rps,
        Err(e) => return e.into_response(),
    };

    let id = TestId(id);
    tracing::warn!(test_id = %id, rps, "PUT /rate is deprecated, use PUT /hold instead");
    if state.queue.send_hold(&id, rps) {
        Json(serde_json::json!({"ok": true})).into_response()
    } else {
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"ok": false, "error": "test not running"})),
        )
            .into_response()
    }
}

async fn put_hold(
    State(state): State<Arc<LeaderApiState>>,
    Path(id): Path<String>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> impl IntoResponse {
    let rps = match requested_rps(body) {
        Ok(rps) => rps,
        Err(e) => return e.into_response(),
    };

    let id = TestId(id);
    if state.queue.send_hold(&id, rps) {
        Json(serde_json::json!({
            "ok": true,
            "held_rps": rps,
            "controller_paused": true,
        }))
        .into_response()
    } else {
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"ok": false, "error": "test not running"})),
        )
            .into_response()
    }
}

async fn delete_hold(
    State(state): State<Arc<LeaderApiState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let id = TestId(id);
    if state.queue.send_release(&id) {
        Json(serde_json::json!({"ok": true, "resumed": true})).into_response()
    } else {
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"ok": false, "error": "test not running"})),
        )
            .into_response()
    }
}

async fn get_controller(
    State(state): State<Arc<LeaderApiState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let id = TestId(id);
    match state.queue.get_controller_info(&id).await {
        Some(Ok(view)) => Json(view).into_response(),
        Some(Err(e)) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"ok": false, "error": e})),
        )
            .into_response(),
        None => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"ok": false, "error": "test not running"})),
        )
            .into_response(),
    }
}

async fn put_controller(
    State(state): State<Arc<LeaderApiState>>,
    Path(id): Path<String>,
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

    let id = TestId(id);
    match state.queue.send_controller_update(&id, action, body).await {
        Some(Ok(response)) => Json(response).into_response(),
        Some(Err(e)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": e})),
        )
            .into_response(),
        None => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"ok": false, "error": "test not running"})),
        )
            .into_response(),
    }
}

async fn put_signal(
    State(state): State<Arc<LeaderApiState>>,
    Path(id): Path<String>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> impl IntoResponse {
    let body = match json_or_error(body) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let name = match body.get("name").and_then(|v| v.as_str()) {
        Some(n) => n.to_string(),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"ok": false, "error": "missing 'name' field"})),
            )
                .into_response()
        }
    };
    let value = match body.get("value").and_then(|v| v.as_f64()) {
        Some(v) => v,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"ok": false, "error": "missing 'value' field"})),
            )
                .into_response()
        }
    };

    let id = TestId(id);
    if state.queue.send_signal(&id, name, value) {
        Json(serde_json::json!({"ok": true})).into_response()
    } else {
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"ok": false, "error": "test not running"})),
        )
            .into_response()
    }
}

async fn cancel_test(
    State(state): State<Arc<LeaderApiState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let id = TestId(id);
    match state.queue.cancel(&id) {
        CancelResult::Cancelled => {
            Json(serde_json::json!({"ok": true, "action": "cancelled"})).into_response()
        }
        CancelResult::NotForGood(why) => {
            let error = format!("cancelled, but that could not be stored: {why}");
            let body = serde_json::json!({"ok": false, "action": "cancelled", "error": error});
            (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
        }
        CancelResult::Stopping => {
            Json(serde_json::json!({"ok": true, "action": "stopping"})).into_response()
        }
        CancelResult::AlreadyDone(status) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"ok": false, "error": format!("test already {status}")})),
        )
            .into_response(),
        CancelResult::NotFound => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"ok": false, "error": "test not found"})),
        )
            .into_response(),
    }
}

async fn list_agents(State(state): State<Arc<LeaderApiState>>) -> Json<serde_json::Value> {
    let agents = state.agents.lock().unwrap().clone();
    let enriched: Vec<serde_json::Value> = agents
        .iter()
        .map(|a| {
            serde_json::json!({
                "id": a.id.0,
                "addr": a.addr,
                "cores": a.cores,
                "state": match a.state {
                    Some(state) => format!("{state:?}"),
                    None => "Unreachable".into(),
                },
                "last_seen": a.last_seen.map(format_timestamp),
            })
        })
        .collect();
    Json(serde_json::json!({"agents": enriched}))
}
