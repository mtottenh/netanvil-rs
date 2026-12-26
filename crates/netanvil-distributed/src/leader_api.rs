//! HTTP API server for the leader daemon.
//!
//! Provides CRUD endpoints for test lifecycle management, live metrics,
//! and agent status. Backed by `TestQueue` for execution and
//! `ResultStore` for persistence.

use std::net::IpAddr;
use std::sync::Arc;

use axum::extract::{FromRef, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use netanvil_proto::cluster::{RevocationList, TestRef, RELEASE};
use netanvil_proto::{
    HoldResponse, LiveView, PushSignalRequest, ReleaseResponse, ResultDocument,
    UpdateControllerRequest, UpdateRateRequest,
};
use netanvil_serve::{
    elsewhere, route, timestamp, About, ApiResponse, Caller, Explain, JsonBody, LargeAnswers, Look,
    Path, Permission, Query, Refused, Route, Routes, Service,
};
use netanvil_types::old_format::{explain_test, IF_LARGE};
use netanvil_types::{ControllerView, TestConfig, WithoutContent, HIDDEN};
use utoipa::{IntoParams, ToSchema};

use crate::agents::{AgentStatus, PastUse};
use crate::leader_server::{
    __path_get_metrics_prometheus, get_metrics_prometheus, LeaderMetricsState,
};
use crate::live::{self, Question};
use crate::test_info::{TestId, TestInfo, TestStatus};
use crate::test_queue::{CancelResult, NotSent, TestQueue};

/// Shared state for the leader API server.
pub struct LeaderApiState {
    pub queue: TestQueue,
    /// Prometheus metrics from the latest running test.
    pub leader_metrics: LeaderMetricsState,
}

impl FromRef<Arc<LeaderApiState>> for LeaderMetricsState {
    fn from_ref(state: &Arc<LeaderApiState>) -> Self {
        state.leader_metrics.clone()
    }
}

/// Serve the leader API. Async — call from a shared tokio runtime.
pub async fn serve(service: Service, state: Arc<LeaderApiState>) -> std::io::Result<()> {
    service.serve(routes().with_state(state)).await
}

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
    Routes::default()
        .health()
        .add_large(metrics, route!(get_metrics_prometheus))
        .add_large(look, route!(list_tests))
        .add_large(look, route!(get_test))
        .add_large(look, route!(get_result))
        .add_large(look, route!(get_metrics))
        .add_large(look, route!(get_live))
        .add_large(look, route!(get_controller))
        .add_large(look, route!(list_agents))
        .add_large(submit, route!(create_test))
        .add(signal, route!(put_signal))
        .add_end(change, route!(cancel_test))
        .add(change, route!(put_rate))
        .add(change, route!(put_hold))
        .add_end(change, route!(delete_hold))
        .add(change, route!(put_controller))
        .docs(look, "NetAnvil: leader")
}

type Answer<T> = Result<Json<T>, Refused>;

/// Why the queue has not passed something on to this test.
fn not_sent(state: &LeaderApiState, id: &TestId, why: NotSent) -> Refused {
    match why {
        NotSent::Refused(refused) => refused,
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
fn hide_errors(test: &mut TestInfo, result: Option<&mut ResultDocument>) {
    let has_plugin = test.plugin_sha256.is_some();
    if has_plugin {
        hide(&mut test.error);
    }
    let Some(result) = result else { return };
    if has_plugin {
        hide(&mut result.error);
    }
    result.figures.totals.hide_messages();
    for agent in result.agents.iter_mut().flatten() {
        if has_plugin {
            hide(&mut agent.error);
        }
        agent.figures.totals.hide_messages();
    }
}

fn hide(text: &mut Option<String>) {
    if text.is_some() {
        *text = Some(HIDDEN.into());
    }
}

// --- Query params -----------------------------------------------------------

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct ListTestsQuery {
    /// Only those with this status.
    status: Option<String>,
    /// At most so many.
    limit: Option<usize>,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct CancelQuery {
    /// `true` ends the wait for the requests in flight or does not begin it, and `false`
    /// never ends it. Without this, a second request does.
    now: Option<bool>,
}

// --- Answers ----------------------------------------------------------------

/// A test that was put into the queue.
#[derive(Serialize, ToSchema)]
struct Submitted {
    ok: bool,
    test: Option<TestInfo>,
    /// Why it would fail if it began now: agents that this leader could not use when it looked
    /// last, and certificates that would end before the test.
    warnings: Vec<String>,
}

/// Tests that this leader knows, also from before it was started.
#[derive(Serialize, ToSchema)]
struct Tests {
    tests: Vec<TestInfo>,
}

/// A test that has ended.
#[derive(Serialize, ToSchema)]
struct Finished {
    #[schema(value_type = String)]
    id: TestId,
    status: TestStatus,
    started_at: Option<String>,
    completed_at: Option<String>,
    /// Why it has no result, or not a complete one.
    error: Option<String>,
    /// Why it could not be stored, in which case it is lost when the leader ends.
    not_stored: Option<String>,
    result: Option<ResultDocument>,
}

/// The agents that this leader was given.
#[derive(Serialize, ToSchema)]
struct Agents {
    agents: Vec<Agent>,
}

/// What this leader knows about one of its agents.
#[derive(Serialize, ToSchema)]
struct Agent {
    /// The address if the agent has never answered.
    id: String,
    addr: String,
    /// The name in the certificate that it has shown.
    certificate: Option<String>,
    /// When that certificate ends.
    certificate_until: Option<String>,
    cores: usize,
    /// `Unreachable`, or what the agent says about itself.
    state: String,
    last_seen: Option<String>,
    /// Why this leader cannot use it at the moment.
    error: Option<String>,
    /// The last use of the agent by each name of a leader, as the agent tells it.
    last_uses: Vec<Use>,
    /// For each CA that the agent goes by, its list of revoked certificates.
    revocation_lists: Vec<RevocationList>,
    /// What people should know, such as a use by somebody else.
    warnings: Vec<String>,
}

/// A use of an agent by a leader.
#[derive(Serialize, ToSchema)]
struct Use {
    /// The name in the certificate of the leader.
    leader: String,
    /// The number of that certificate.
    serial: String,
    /// From where, as the agent saw it.
    #[schema(value_type = String)]
    address: IpAddr,
    /// `None` for a test that was started by hand.
    test: Option<TestRef>,
    /// When, by the clock of this leader.
    at: String,
}

// --- Handlers ---------------------------------------------------------------

/// Submit a test. It runs after those that were submitted before it.
#[utoipa::path(post, path = "/tests",
    request_body(content = Object, description = "`targets`, `duration` and `rate`, and more as described in netanvil-cli-leader-server(1)"),
    responses(
        (status = 200, body = Submitted),
        (status = 400, body = ApiResponse, description = "What is wrong with the request"),
        (status = 403, body = ApiResponse, description = "It has a plugin, for which the client needs another permission"),
        (status = 413, body = ApiResponse, description = "The test is too large"),
        (status = 429, body = ApiResponse, description = "The client has too many tests waiting"),
        (status = 500, body = ApiResponse, description = "It could not be stored"),
        (status = 503, body = ApiResponse, description = "There is no room for so large a test at the moment"),
    ),
    tag = "tests")]
async fn create_test(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    look: Look,
    request: Request,
) -> Result<(Extension<About>, Json<Submitted>), Refused> {
    let explain = Explain {
        explain: explain_test,
        if_large: IF_LARGE,
    };
    let queue = state.queue.clone();
    let store = move |config: TestConfig| Ok(queue.store_new(config, &caller)?);
    let stored = JsonBody::read(request, Some(explain), store).await;
    let stored = stored.map_err(|mut refused| {
        // It is an option of the command line.
        if refused.error.contains("unknown field `dashboard`") {
            refused.error = "a test cannot have a `dashboard` of its own here, where nobody \
                             sees a terminal. To see this test on yours: netanvil-cli watch \
                             --leader HOST:PORT"
                .into();
        }
        refused
    })?;
    // Whoever has removed the client from the list of users since then has also looked for
    // stored tests of theirs, and may have missed this one.
    let looked = look.again().await;
    // Both can take a while: to accept it, and to forget a large one.
    let accept = move || looked.and_then(|()| Ok(stored.enqueue()?));
    let id = elsewhere(accept).await?;
    let test = state.queue.get_info(&id);
    // It may wait for hours, and nobody might look at it when it fails.
    let time = state.queue.longest(&id);
    let obstacles = time.map(|time| state.leader_metrics.obstacles(time));
    let warning = |why| format!("if this test started now, it would fail: {why}");
    let warnings = obstacles.into_iter().flatten().map(warning).collect();
    let body = Json(Submitted {
        ok: true,
        test,
        warnings,
    });
    Ok((Extension(About::Test(id.0)), body))
}

/// All tests.
#[utoipa::path(get, path = "/tests",
    params(ListTestsQuery),
    responses(
        (status = 200, body = Tests),
        (status = 503, body = ApiResponse, description = "The list is long, and the client has not received another one yet"),
    ),
    tag = "tests")]
async fn list_tests(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    answers: LargeAnswers,
    Query(params): Query<ListTestsQuery>,
) -> Result<Response, Refused> {
    // There can be thousands, and each is read for the list, whatever it is to show.
    let size = state.queue.size_of_list();
    let list = move || Ok(tests(&state, &caller, &params));
    answers.make(Some(size), list).await
}

fn tests(state: &LeaderApiState, caller: &Caller, params: &ListTestsQuery) -> Tests {
    let mut tests = state.queue.list();

    if let Some(ref status_filter) = params.status {
        tests.retain(|t| t.status.to_string() == *status_filter);
    }
    if let Some(n) = params.limit {
        tests.truncate(n);
    }
    for test in &mut tests {
        // A list is for an overview.
        test.changes.clear();
        if !sees_all(caller, test) {
            hide_errors(test, None);
        }
    }
    Tests { tests }
}

/// A test, with its `config`, and while it runs with its `progress`.
///
/// What it sends is only shown to those who may control it.
#[utoipa::path(get, path = "/tests/{id}",
    responses(
        (status = 200, body = TestInfo, description = "With `config`, unless this release cannot read that of an older one, and `progress` as well"),
        (status = 404, body = ApiResponse, description = "There is no such test"),
        (status = 503, body = ApiResponse, description = "The test is large, and the client has not received another one yet"),
    ),
    tag = "tests")]
async fn get_test(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    answers: LargeAnswers,
    Path(id): Path<String>,
) -> Result<Response, Refused> {
    let id = TestId(id);
    let size = state.queue.size_of_entry(&id);
    let test = move || shown_test(&state, &caller, &id);
    answers.make(Some(size), test).await
}

/// `GET /tests/{id}`.
#[derive(Serialize)]
struct ShownTest {
    #[serde(flatten)]
    info: TestInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<LiveView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    config: Option<ShownConfig>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ShownConfig {
    All(Box<TestConfig>),
    WithoutContent(Box<WithoutContent>),
}

fn shown_test(state: &LeaderApiState, caller: &Caller, id: &TestId) -> Result<ShownTest, Refused> {
    let mut info = state.queue.get_info(id).ok_or_else(no_such_test)?;
    let mut progress = state.queue.get_progress(id);
    let sees_all = sees_all(caller, &info);
    if !sees_all {
        hide_errors(&mut info, None);
        if let Some(progress) = &mut progress {
            progress.totals.hide_messages();
        }
    }

    let config = state.queue.get_entry(id).map(|entry| match sees_all {
        true => ShownConfig::All(entry.config.into()),
        false => ShownConfig::WithoutContent(WithoutContent(entry.config).into()),
    });
    Ok(ShownTest {
        info,
        progress,
        config,
    })
}

/// The result of a test that has ended, also if it was cancelled or has failed.
#[utoipa::path(get, path = "/tests/{id}/result",
    responses(
        (status = 200, body = Finished),
        (status = 404, body = ApiResponse, description = "There is no such test, or it has not ended"),
        (status = 503, body = ApiResponse, description = "The result is large, and the client has not received another one yet"),
    ),
    tag = "tests")]
async fn get_result(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    answers: LargeAnswers,
    Path(id): Path<String>,
) -> Result<Response, Refused> {
    let id = TestId(id);
    // It has a verdict on every criterion of the test.
    let size = state.queue.size_of_entry(&id);
    let result = move || shown_result(&state, &caller, &id);
    answers.make(Some(size), result).await
}

fn shown_result(state: &LeaderApiState, caller: &Caller, id: &TestId) -> Result<Finished, Refused> {
    let finished = state.queue.get_finished(id);
    let Some((mut info, mut result)) = finished else {
        return Err(match state.queue.get_info(id) {
            Some(_) => Refused::not_found("test not yet complete"),
            None => no_such_test(),
        });
    };
    if !sees_all(caller, &info) {
        hide_errors(&mut info, result.as_mut());
    }
    Ok(Finished {
        id: info.id,
        status: info.status,
        started_at: info.started_at,
        completed_at: info.completed_at,
        error: info.error,
        not_stored: info.not_stored,
        result,
    })
}

/// The latest numbers of a running test.
#[utoipa::path(get, path = "/tests/{id}/metrics",
    responses(
        (status = 200, body = LiveView),
        (status = 404, body = ApiResponse, description = "The test is not running, or there are no numbers yet"),
    ),
    tag = "tests")]
async fn get_metrics(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    answers: LargeAnswers,
    Path(id): Path<String>,
) -> Result<Response, Refused> {
    let id = TestId(id);
    let Some(mut progress) = state.queue.get_progress(&id) else {
        return Err(Refused::not_found(
            "no live metrics (test not running or wrong id)",
        ));
    };
    let test = state.queue.get_info(&id);
    if !test.is_some_and(|test| sees_all(&caller, &test)) {
        progress.totals.hide_messages();
    }
    answers.make(None, || Ok(progress)).await
}

/// What `netanvil-cli watch` shows: how the test and each of its agents are.
///
/// The form of the answer can change with every release.
#[utoipa::path(get, path = "/tests/{id}/live",
    params(Question),
    responses(
        (status = 200, body = Object),
        (status = 404, body = ApiResponse, description = "There is no such test"),
        (status = 503, body = ApiResponse, description = "Much is new, and the client has not received another such answer yet"),
    ),
    tag = "tests")]
async fn get_live(
    State(state): State<Arc<LeaderApiState>>,
    Path(id): Path<String>,
    caller: Caller,
    answers: LargeAnswers,
    Query(question): Query<Question>,
) -> Result<Response, Refused> {
    let id = TestId(id);
    // What is new since the last second is small, and waits for nobody.
    let size = state.queue.bytes_of_news(&id, &question);
    let news = move || news(&state, &caller, &id, &question);
    answers.make(Some(size), news).await
}

fn news(
    state: &LeaderApiState,
    caller: &Caller,
    id: &TestId,
    question: &Question,
) -> Result<live::Answer, Refused> {
    let known = state.queue.look(id, question);
    let (mut info, mut news) = known.ok_or_else(no_such_test)?;
    let may_change = sees_all(caller, &info);
    if !may_change {
        news.hide_content(info.plugin_sha256.is_some());
        hide_errors(&mut info, None);
    }
    // They would come again with each answer.
    info.changes.clear();
    Ok(live::Answer {
        release: RELEASE.into(),
        info,
        may_change,
        news,
    })
}

/// The older name of `PUT /tests/{id}/hold`.
#[utoipa::path(put, path = "/tests/{id}/rate",
    request_body = UpdateRateRequest,
    responses(
        (status = 200, body = ApiResponse),
        (status = 400, body = ApiResponse, description = "What is wrong with the request"),
        (status = 404, body = ApiResponse, description = "There is no such test"),
        (status = 409, body = ApiResponse, description = "It is not running, or generates no more load"),
        (status = 429, body = ApiResponse, description = "Too many others wait for the test"),
    ),
    tag = "tests")]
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

/// Hold the rate, whatever the controller wants. 0 pauses the load.
#[utoipa::path(put, path = "/tests/{id}/hold",
    request_body = UpdateRateRequest,
    responses(
        (status = 200, body = HoldResponse),
        (status = 400, body = ApiResponse, description = "What is wrong with the request"),
        (status = 404, body = ApiResponse, description = "There is no such test"),
        (status = 409, body = ApiResponse, description = "It is not running, or generates no more load"),
        (status = 429, body = ApiResponse, description = "Too many others wait for the test"),
    ),
    tag = "tests")]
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

/// Leave the rate to the controller again.
#[utoipa::path(delete, path = "/tests/{id}/hold",
    responses(
        (status = 200, body = ReleaseResponse),
        (status = 404, body = ApiResponse, description = "There is no such test"),
        (status = 409, body = ApiResponse, description = "It is not running, or generates no more load"),
        (status = 429, body = ApiResponse, description = "Too many others wait for the test"),
    ),
    tag = "tests")]
async fn delete_hold(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, Refused> {
    let id = TestId(id);
    let sent = state.queue.send_release(&id, &caller);
    let was_held = sent.map_err(|e| not_sent(&state, &id, e))?;
    let body = Json(ReleaseResponse::resumed());
    Ok((About::nothing_unless(was_held), body))
}

/// The rate controller of a running test, and what can be changed about it.
#[utoipa::path(get, path = "/tests/{id}/controller",
    responses(
        (status = 200, body = ControllerView),
        (status = 404, body = ApiResponse, description = "There is no such test"),
        (status = 409, body = ApiResponse, description = "It is not running, or generates no more load"),
        (status = 429, body = ApiResponse, description = "Too many others wait for the test"),
    ),
    tag = "tests")]
async fn get_controller(
    State(state): State<Arc<LeaderApiState>>,
    answers: LargeAnswers,
    Path(id): Path<String>,
) -> Result<Response, Refused> {
    let id = TestId(id);
    // It can have any number of steps.
    let view = async {
        let answer = state.queue.get_controller_info(&id).await;
        let view: ControllerView = answer
            .map_err(|e| not_sent(&state, &id, e))?
            .map_err(Refused::conflict)?;
        Ok(view)
    };
    answers.send(view).await
}

/// Change the rate controller of a running test. `GET` on the same path has the actions
/// and their fields.
#[utoipa::path(put, path = "/tests/{id}/controller",
    request_body = UpdateControllerRequest,
    responses(
        (status = 200, body = Object, description = "What was changed, with the names of the action. For example that of a constant rate",
         example = json!({"ok": true, "previous_rps": 100.0, "new_rps": 200.0})),
        (status = 400, body = ApiResponse, description = "What is wrong with the request"),
        (status = 404, body = ApiResponse, description = "There is no such test"),
        (status = 409, body = ApiResponse, description = "It is not running, or generates no more load"),
        (status = 429, body = ApiResponse, description = "Too many others wait for the test"),
    ),
    tag = "tests")]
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

/// Give the rate controller of a running test the value of an external signal.
#[utoipa::path(put, path = "/tests/{id}/signal",
    request_body = PushSignalRequest,
    responses(
        (status = 200, body = ApiResponse),
        (status = 400, body = ApiResponse, description = "What is wrong with the request"),
        (status = 404, body = ApiResponse, description = "There is no such test"),
        (status = 409, body = ApiResponse, description = "It is not running, or generates no more load"),
        (status = 429, body = ApiResponse, description = "There are too many signals with other names"),
    ),
    tag = "tests")]
async fn put_signal(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    Path(id): Path<String>,
    JsonBody(PushSignalRequest { name, value }): JsonBody<PushSignalRequest>,
) -> Result<(Extension<About>, Json<ApiResponse>), Refused> {
    let (id, about) = (TestId(id), About::Signal(name.as_str().into()));
    let sent = state.queue.send_signal(&id, name, value, &caller);
    sent.map_err(|e| not_sent(&state, &id, e))?;
    Ok((Extension(about), Json(ApiResponse::success())))
}

/// Cancel a test that is queued, or end one that is running.
///
/// That one waits for its requests in flight. A second request ends the wait.
#[utoipa::path(delete, path = "/tests/{id}",
    params(CancelQuery),
    responses(
        (status = 200, body = Object, description = "`action` is `cancelled`, `stopping`, or `waiting` if the load had ended already"),
        (status = 404, body = ApiResponse, description = "There is no such test"),
        (status = 409, body = ApiResponse, description = "It has ended"),
        (status = 500, description = "Cancelled, but it may run when the daemon is started again"),
    ),
    tag = "tests")]
async fn cancel_test(
    State(state): State<Arc<LeaderApiState>>,
    caller: Caller,
    Path(id): Path<String>,
    Query(CancelQuery { now }): Query<CancelQuery>,
) -> Result<Response, Refused> {
    let action = |action| Json(json!({ "ok": true, "action": action })).into_response();
    let id = TestId(id);
    let queue = state.queue.clone();
    let end = move || queue.end(&id, now, &caller);
    let (result, has_changed) = elsewhere(end).await?;
    let answer = match result {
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
    };
    Ok((About::nothing_unless(has_changed), answer).into_response())
}

/// The agents as last seen.
#[utoipa::path(get, path = "/agents",
    responses(
        (status = 200, body = Agents),
    ),
    tag = "agents")]
async fn list_agents(
    State(state): State<Arc<LeaderApiState>>,
    answers: LargeAnswers,
) -> Result<Response, Refused> {
    let agents = move || {
        let agents = state.leader_metrics.agents().lock().unwrap();
        let agents = agents.iter().map(describe_agent).collect();
        Ok(Agents { agents })
    };
    answers.make(None, agents).await
}

fn describe_agent(agent: &AgentStatus) -> Agent {
    let certificate = agent.certificate.as_ref();
    let last_uses = agent.last_uses.iter().map(|PastUse { said, at, .. }| Use {
        leader: said.leader.clone(),
        serial: said.serial.clone(),
        address: said.address,
        test: said.test.clone(),
        at: timestamp(*at),
    });
    Agent {
        id: agent.id.0.clone(),
        addr: agent.addr.clone(),
        certificate: certificate
            .and_then(|c| c.name.as_ref())
            .map(ToString::to_string),
        certificate_until: certificate.map(|c| timestamp(c.until)),
        cores: agent.cores,
        state: match agent.state {
            Some(state) => format!("{state:?}"),
            None => "Unreachable".into(),
        },
        last_seen: agent.last_seen.map(timestamp),
        error: agent.error.clone(),
        last_uses: last_uses.collect(),
        revocation_lists: agent.revocation_lists.clone(),
        warnings: agent.warnings().map(String::from).collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use netanvil_proto::cluster::LastUse;
    use netanvil_types::{NodeId, NodeState};

    use super::*;
    use crate::client::AgentCertificate;

    /// Whoever has made too many other changes can still end a test and let go of its rate.
    #[test]
    fn only_an_end_works_after_too_many_changes() {
        let routes = routes();
        let documentation = serde_json::to_value(routes.documentation()).unwrap();
        let (ends, others): (Vec<_>, Vec<_>) = routes.list().into_iter().partition(|r| r.ends);
        for route in others {
            let method = route.method.as_str().to_lowercase();
            let responses = &documentation["paths"][&route.path][&method]["responses"];
            let is_signal = route.permission == Permission::PushSignal;
            let is_change = method != "get" && !is_signal;
            assert!(!is_change || responses["429"].is_object(), "{route:?}");
        }
        let ends: Vec<_> = ends
            .iter()
            .map(|r| format!("{} {}", r.method, r.path))
            .collect();
        assert_eq!(ends, ["DELETE /tests/{id}", "DELETE /tests/{id}/hold"]);
    }

    /// The manual has these names.
    #[test]
    fn an_agent_is_shown_with_all_that_is_known_about_it() {
        let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + secs);
        let said = LastUse {
            id: "1".into(),
            leader: "leader1".into(),
            serial: "4f2a".into(),
            address: "10.0.0.9".parse().unwrap(),
            test: Some(TestRef {
                test_id: "t".into(),
                leader_id: "l".into(),
            }),
            ago_ms: 5,
            your_address: "10.0.0.1".parse().unwrap(),
        };
        let agent = AgentStatus {
            id: NodeId("a".into()),
            addr: "a.example:9090".into(),
            certificate: Some(AgentCertificate {
                name: Some("a.example".parse().unwrap()),
                until: at(3),
                der: Vec::new(),
            }),
            cores: 2,
            state: Some(NodeState::Idle),
            last_seen: Some(at(2)),
            error: Some("another version".into()),
            last_uses: vec![PastUse {
                said,
                at: at(1),
                warning: Some("used by somebody else".into()),
            }],
            unknown_uses: 1,
            revocation_lists: vec![RevocationList {
                ca: "CA 1".into(),
                number: Some("7".into()),
                issued: None,
            }],
            about_lists: Some("has another list".into()),
        };
        let expected = json!({
            "id": "a",
            "addr": "a.example:9090",
            "certificate": "a.example",
            "certificate_until": "2027-01-15T08:00:03Z",
            "cores": 2,
            "state": "Idle",
            "last_seen": "2027-01-15T08:00:02Z",
            "error": "another version",
            "last_uses": [{
                "leader": "leader1",
                "serial": "4f2a",
                "address": "10.0.0.9",
                "test": { "test_id": "t", "leader_id": "l" },
                "at": "2027-01-15T08:00:01Z",
            }],
            "revocation_lists": [{ "ca": "CA 1", "number": "7", "issued": null }],
            "warnings": ["used by somebody else", "has another list"],
        });
        assert_eq!(
            serde_json::to_value(describe_agent(&agent)).unwrap(),
            expected
        );

        let unknown = json!({
            "id": "b:1",
            "addr": "b:1",
            "certificate": null,
            "certificate_until": null,
            "cores": 0,
            "state": "Unreachable",
            "last_seen": null,
            "error": null,
            "last_uses": [],
            "revocation_lists": [],
            "warnings": [],
        });
        let shown = serde_json::to_value(describe_agent(&AgentStatus::unknown("b:1")));
        assert_eq!(shown.unwrap(), unknown);

        // One that some other program has made for this address.
        let mut plain = agent;
        plain.certificate.as_mut().unwrap().name = None;
        let shown = serde_json::to_value(describe_agent(&plain)).unwrap();
        assert_eq!(shown["certificate"], json!(null));
        assert_eq!(shown["certificate_until"], expected["certificate_until"]);
        let warnings = shown["warnings"].as_array().unwrap();
        assert_eq!(
            &warnings[1..],
            ["used by somebody else", "has another list"]
        );
        let about_certificate = warnings[0].as_str().unwrap();
        assert!(
            about_certificate.contains("netanvil-cli certs"),
            "{about_certificate}"
        );
    }
}
