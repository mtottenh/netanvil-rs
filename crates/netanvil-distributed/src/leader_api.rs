//! HTTP API server for the leader daemon.
//!
//! Provides CRUD endpoints for test lifecycle management, live metrics,
//! and agent status. Backed by `TestQueue` for execution and
//! `ResultStore` for persistence.

use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::{json, Value};

use netanvil_proto::cluster::RELEASE;
use netanvil_proto::{
    HoldResponse, PushSignalRequest, ReleaseResponse, UpdateControllerRequest, UpdateRateRequest,
};
use netanvil_serve::{
    timestamp, About, ApiResponse, Caller, JsonBody, Permission, Refused, Route, Routes, Service,
    Who,
};
use netanvil_types::old_format::explain_test;
use netanvil_types::{ControllerView, TestConfig, HIDDEN};
use utoipa::OpenApi;
use utoipa_scalar::Scalar;

use crate::coordinator::{AgentStatus, DistributedProgressUpdate};
use crate::leader_server;
use crate::live::{self, Question};
use crate::result_store::StoredTestResult;
use crate::test_info::{Change, TestId, TestInfo, TestStatus};
use crate::test_queue::{CancelResult, EnqueueError, NotSent, TestQueue};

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
    components(schemas(TestId, TestStatus, TestInfo, Change, Who)),
    tags((name = "tests", description = "Test lifecycle management"),
         (name = "agents", description = "Agent discovery"),
         (name = "system", description = "Health and metrics"))
)]
pub struct LeaderApiDoc;

/// What the API of a leader daemon answers to.
pub fn route_list() -> Vec<Route> {
    routes().list()
}

fn routes() -> Routes<Arc<LeaderApiState>> {
    let metrics = Permission::ReadMetrics;
    let look = Permission::ReadTests;
    let submit = Permission::SubmitTest;
    let signal = Permission::PushSignal;
    // At least this one. The queue knows whose test it is.
    let change = Permission::ControlOwnTests;
    let (prometheus, controller) = ("/metrics/prometheus", "/tests/{id}/controller");
    Routes::default()
        .health()
        .docs(Scalar::new(LeaderApiDoc::openapi()).to_html())
        .add(metrics, Method::GET, prometheus, prometheus_metrics)
        .add(look, Method::GET, "/tests", list_tests)
        .add(look, Method::GET, "/tests/{id}", get_test)
        .add(look, Method::GET, "/tests/{id}/result", get_result)
        .add(look, Method::GET, "/tests/{id}/metrics", get_metrics)
        .add(look, Method::GET, "/tests/{id}/live", get_live)
        .add(look, Method::GET, controller, get_controller)
        .add(look, Method::GET, "/agents", list_agents)
        .add(submit, Method::POST, "/tests", create_test)
        .add(signal, Method::PUT, "/tests/{id}/signal", put_signal)
        .add(change, Method::DELETE, "/tests/{id}", cancel_test)
        .add(change, Method::PUT, "/tests/{id}/rate", put_rate)
        .add(change, Method::PUT, "/tests/{id}/hold", put_hold)
        .add(change, Method::DELETE, "/tests/{id}/hold", delete_hold)
        .add(change, Method::PUT, controller, put_controller)
}

type Answer<T> = Result<Json<T>, Refused>;

/// Why the queue has not passed something on to this test.
fn not_sent(state: &LeaderApiState, id: &TestId, why: NotSent) -> Refused {
    match why {
        NotSent::NotAllowed(refused) => refused,
        _ if state.queue.get_info(id).is_none() => no_such_test(),
        NotSent::NotRunning => Refused::conflict("test not running"),
        NotSent::Ending => Refused::conflict(why.to_string()),
    }
}

fn no_such_test() -> Refused {
    Refused::not_found("test not found")
}

/// Whether somebody may see what a test sends, and what comes from its plugin. All
/// others only learn that it is there and how it goes.
fn sees_all(caller: &Caller, test: &TestInfo) -> bool {
    caller.may(test.needs(caller.who()))
}

/// The errors of a plugin can quote its code.
fn hide_errors(test: &mut TestInfo, result: Option<&mut StoredTestResult>) {
    if test.plugin_sha256.is_none() {
        return;
    }
    let of_nodes = result.into_iter().flat_map(|r| &mut r.nodes);
    let errors = of_nodes.map(|node| &mut node.error);
    for error in errors.chain([&mut test.error]).flatten() {
        *error = HIDDEN.into();
    }
}

// --- Query params -----------------------------------------------------------

#[derive(Deserialize)]
struct ListTestsQuery {
    status: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct CancelQuery {
    /// Whether to wait for the requests in flight, for somebody who knows whether the
    /// test still sends any.
    now: Option<bool>,
}

// --- Handlers ---------------------------------------------------------------

async fn prometheus_metrics(State(state): State<Arc<LeaderApiState>>) -> impl IntoResponse {
    leader_server::handle_prometheus(State(state.leader_metrics.clone())).await
}

async fn create_test(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    request: Request,
) -> Result<(Extension<About>, Json<Value>), Refused> {
    let config = JsonBody::read(request, explain_test).await;
    let config: TestConfig = config.map_err(|mut refused| {
        // It is an option of the command line.
        if refused.error.contains("unknown field `dashboard`") {
            refused.error = "a test cannot have a `dashboard` of its own here, where nobody \
                             sees a terminal. To see this test on yours: netanvil-cli watch \
                             --leader HOST:PORT"
                .into();
        }
        refused
    })?;
    let id = state.queue.enqueue(config, &caller).map_err(|e| match e {
        EnqueueError::NotAllowed(refused) => refused,
        EnqueueError::Invalid(e) => Refused::invalid(format!("invalid test: {e}")),
        EnqueueError::Storage(_) => Refused::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    })?;
    let info = state.queue.get_info(&id);
    let body = Json(json!({ "ok": true, "test": info }));
    Ok((Extension(About::Test(id.0)), body))
}

async fn list_tests(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    Query(params): Query<ListTestsQuery>,
) -> Json<Value> {
    let mut tests = state.queue.list();

    if let Some(ref status_filter) = params.status {
        tests.retain(|t| format!("{}", t.status) == *status_filter);
    }
    if let Some(n) = params.limit {
        tests.truncate(n);
    }
    for test in &mut tests {
        // A list is for an overview.
        test.changes.clear();
        if !sees_all(&caller, test) {
            hide_errors(test, None);
        }
    }

    Json(json!({"tests": tests}))
}

async fn get_test(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    Path(id): Path<String>,
) -> Answer<Value> {
    let id = TestId(id);
    let mut info = state.queue.get_info(&id).ok_or_else(no_such_test)?;
    let progress = state.queue.get_progress(&id);
    let sees_all = sees_all(&caller, &info);
    if !sees_all {
        hide_errors(&mut info, None);
    }

    let mut resp = serde_json::to_value(&info).unwrap_or_default();
    if let Some(p) = progress {
        resp["progress"] = live_metrics(&p);
    }

    if let Some(entry) = state.queue.get_entry(&id) {
        resp["config"] = match sees_all {
            true => serde_json::to_value(&entry.config).unwrap_or_default(),
            false => entry.config.without_content(),
        };
    }

    Ok(Json(resp))
}

async fn get_result(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    Path(id): Path<String>,
) -> Answer<Value> {
    let id = TestId(id);
    let Some((mut info, mut result)) = state.queue.get_finished(&id) else {
        return Err(match state.queue.get_info(&id) {
            Some(_) => Refused::not_found("test not yet complete"),
            None => no_such_test(),
        });
    };
    if !sees_all(&caller, &info) {
        hide_errors(&mut info, result.as_mut());
    }
    Ok(Json(json!({
        "id": info.id,
        "status": info.status,
        "started_at": info.started_at,
        "completed_at": info.completed_at,
        "result": result,
        "error": info.error,
        "not_stored": info.not_stored,
    })))
}

/// Latencies are those of the latest window, `null` if nothing completed in it.
fn live_metrics(p: &DistributedProgressUpdate) -> Value {
    let ms = |ns: Option<u64>| ns.map(|ns| ns as f64 / 1e6);
    let mbps = |bytes: Option<f64>| bytes.map(|bytes| bytes * 8.0 / 1e6);
    let w = &p.window;
    json!({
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
) -> Answer<Value> {
    match state.queue.get_progress(&TestId(id)) {
        Some(p) => Ok(Json(live_metrics(&p))),
        None => Err(Refused::not_found(
            "no live metrics (test not running or wrong id)",
        )),
    }
}

/// What is new for somebody who watches the test.
async fn get_live(
    State(state): State<Arc<LeaderApiState>>,
    Path(id): Path<String>,
    caller: Caller,
    Query(question): Query<Question>,
) -> Answer<live::Answer> {
    let known = state.queue.look(&TestId(id), &question);
    let (mut info, mut news) = known.ok_or_else(no_such_test)?;
    let may_change = sees_all(&caller, &info);
    if !may_change {
        news.hide_content(info.plugin_sha256.is_some());
        hide_errors(&mut info, None);
    }
    // They would come again with each answer.
    info.changes.clear();
    Ok(Json(live::Answer {
        release: RELEASE.into(),
        info,
        may_change,
        news,
    }))
}

async fn put_rate(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    Path(id): Path<String>,
    JsonBody(request): JsonBody<UpdateRateRequest>,
) -> Answer<ApiResponse> {
    let rps = request.checked().map_err(Refused::invalid)?;
    let id = TestId(id);
    tracing::warn!(test_id = %id, rps, "PUT /rate is deprecated, use PUT /hold instead");
    let sent = state.queue.send_hold(&id, rps, &caller);
    sent.map_err(|e| not_sent(&state, &id, e))?;
    Ok(Json(ApiResponse::success()))
}

async fn put_hold(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    Path(id): Path<String>,
    JsonBody(request): JsonBody<UpdateRateRequest>,
) -> Answer<HoldResponse> {
    let rps = request.checked().map_err(Refused::invalid)?;
    let id = TestId(id);
    let sent = state.queue.send_hold(&id, rps, &caller);
    sent.map_err(|e| not_sent(&state, &id, e))?;
    Ok(Json(HoldResponse::held_at(rps)))
}

async fn delete_hold(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    Path(id): Path<String>,
) -> Answer<ReleaseResponse> {
    let id = TestId(id);
    let sent = state.queue.send_release(&id, &caller);
    sent.map_err(|e| not_sent(&state, &id, e))?;
    Ok(Json(ReleaseResponse::resumed()))
}

async fn get_controller(
    State(state): State<Arc<LeaderApiState>>,
    Path(id): Path<String>,
) -> Answer<ControllerView> {
    let id = TestId(id);
    let answer = state.queue.get_controller_info(&id).await;
    let view = answer.map_err(|e| not_sent(&state, &id, e))?;
    view.map(Json).map_err(Refused::conflict)
}

async fn put_controller(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    Path(id): Path<String>,
    JsonBody(request): JsonBody<UpdateControllerRequest>,
) -> Answer<Value> {
    let (id, params) = (TestId(id), Value::Object(request.params));
    let update = state
        .queue
        .send_controller_update(&id, request.action, params, &caller);
    let answer = update.await.map_err(|e| not_sent(&state, &id, e))?;
    answer.map(Json).map_err(Refused::invalid)
}

async fn put_signal(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    Path(id): Path<String>,
    JsonBody(PushSignalRequest { name, value }): JsonBody<PushSignalRequest>,
) -> Result<(Extension<About>, Json<ApiResponse>), Refused> {
    let (id, about) = (TestId(id), About::Signal(name.clone()));
    let sent = state.queue.send_signal(&id, name, value, &caller);
    sent.map_err(|e| not_sent(&state, &id, e))?;
    Ok((Extension(about), Json(ApiResponse::success())))
}

async fn cancel_test(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    Path(id): Path<String>,
    Query(CancelQuery { now }): Query<CancelQuery>,
) -> Result<Response, Refused> {
    let action = |action| Json(json!({ "ok": true, "action": action })).into_response();
    let id = TestId(id);
    let cancelled = match now {
        Some(now) => state.queue.stop(&id, now, &caller),
        None => state.queue.cancel(&id, &caller),
    };
    Ok(match cancelled? {
        CancelResult::Cancelled => action("cancelled"),
        CancelResult::NotForGood(why) => {
            let error = format!("cancelled, but that could not be stored: {why}");
            let body = json!({ "ok": false, "action": "cancelled", "error": error });
            (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
        }
        CancelResult::Stopping => action("stopping"),
        CancelResult::OnlyWaiting => {
            let to_end = match now {
                Some(_) => "add ?now=true to this request",
                None => "send this request again",
            };
            let message = format!(
                "the test is over and only waits for its last requests; to end that, {to_end}"
            );
            Json(json!({ "ok": true, "action": "waiting", "message": message })).into_response()
        }
        CancelResult::AlreadyDone(status) => {
            return Err(Refused::conflict(format!("test already {status}")))
        }
        CancelResult::NotFound => return Err(no_such_test()),
    })
}

async fn list_agents(State(state): State<Arc<LeaderApiState>>) -> Json<Value> {
    let agents = state.agents.lock().unwrap().clone();
    let enriched: Vec<Value> = agents
        .iter()
        .map(|a| {
            json!({
                "id": a.id.0,
                "addr": a.addr,
                "certificate": a.certificate,
                "cores": a.cores,
                "state": match a.state {
                    Some(state) => format!("{state:?}"),
                    None => "Unreachable".into(),
                },
                "last_seen": a.last_seen.map(timestamp),
            })
        })
        .collect();
    Json(json!({"agents": enriched}))
}
