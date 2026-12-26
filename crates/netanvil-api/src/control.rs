//! What a running test answers to, wherever it runs.

use std::time::Duration;

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use netanvil_core::WorkerCommand;
use netanvil_proto::*;
use netanvil_serve::{
    route, About, ApiResponse, Caller, JsonBody, OwnCertificate, Permission, Refused, Routes,
};
use netanvil_types::target::Targets;
use netanvil_types::{check_headers, ControllerView, HoldCommand, Protocol};
use serde_json::Value;

use crate::state::SharedState;

/// The coordinator answers at once, unless its machine is overloaded.
const COORDINATOR_TIMEOUT: Duration = Duration::from_secs(10);

/// How often whoever waits for it looks whether there still is a coordinator.
const COORDINATOR_CHECK: Duration = Duration::from_millis(100);

/// What a client wants with the running test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Ask its coordinator something.
    Look,
    Change,
}

/// The test that is sending requests.
#[derive(Clone)]
pub struct RunningTest {
    pub shown: SharedState,
    pub commands: flume::Sender<WorkerCommand>,
}

impl RunningTest {
    /// Refused if nobody listens any more.
    pub(crate) fn send(&self, command: WorkerCommand) -> Result<(), Refused> {
        let sent = self.commands.send(command);
        sent.map_err(|_| Refused::conflict("the test has ended"))
    }
}

/// Where the control API finds its test. The state of the handlers.
pub trait Controls: Clone + Send + Sync + 'static {
    const NEEDED: Needed;

    /// The test, or why it is not available for that. One that sends no more
    /// requests, or was told to stop, never is: see [`is_ending`].
    fn test(&self, purpose: Purpose) -> Result<RunningTest, Refused>;

    /// The numbers to show, also before and after a test.
    fn shown(&self) -> SharedState;

    fn status(&self) -> TestStatus {
        self.shown().get_status()
    }

    /// End the test. If somebody has asked for that before, do not wait for its
    /// requests in flight any longer.
    ///
    /// That the test is waiting for them is not enough: a client cannot know
    /// whether its first request arrives just before the end or just after, and
    /// must not spoil the result in one of the cases.
    fn stop(&self) -> Result<(), Refused>;
}

/// Why a test in this state can neither be changed nor asked.
pub fn is_ending() -> Refused {
    Refused::conflict("the test is ending and sends no more requests")
}

/// What a client needs for the control API of a test. Metrics need
/// [`Permission::ReadMetrics`] everywhere.
#[derive(Debug, Clone, Copy)]
pub struct Needed {
    /// For everything else that only looks at the test.
    pub look: Permission,
    pub signal: Permission,
    /// For all other changes, to end the test, and to see what comes from its target or
    /// its plugin.
    pub change: Permission,
}

/// The routes of the control API.
#[allow(deprecated)] // `PUT /rate` still works.
pub fn routes<C: Controls>() -> Routes<C> {
    let metrics = Permission::ReadMetrics;
    let Needed {
        look,
        signal,
        change,
    } = C::NEEDED;
    Routes::default()
        .add(metrics, route!(get_metrics::<C>))
        .add(metrics, route!(get_metrics_prometheus::<C>))
        .add(look, route!(get_status::<C>))
        .add(look, route!(get_controller::<C>))
        .add(signal, route!(put_signal::<C>))
        .add(change, route!(put_rate::<C>))
        .add(change, route!(put_hold::<C>))
        .add(change, route!(delete_hold::<C>))
        .add(change, route!(put_controller::<C>))
        .add(change, route!(put_targets::<C>))
        .add(change, route!(put_headers::<C>))
        .add(change, route!(post_stop::<C>))
}

/// The handlers of [`routes`] at the same paths, with no service around them:
/// nobody is asked who they are or what they may do, what is not there is answered
/// by axum and not in the form of [`Refused`], and `GET /metrics/prometheus`
/// refuses everybody, because it tells about the certificate of the service.
///
/// For tests that call a control API in process.
#[cfg(any(test, feature = "testing"))]
#[allow(deprecated)] // `PUT /rate` still works.
pub fn handlers<C: Controls>() -> axum::Router<C> {
    use axum::routing::{get, post, put};
    axum::Router::new()
        .route("/metrics", get(get_metrics::<C>))
        .route("/metrics/prometheus", get(get_metrics_prometheus::<C>))
        .route("/status", get(get_status::<C>))
        .route(
            "/controller",
            get(get_controller::<C>).put(put_controller::<C>),
        )
        .route("/signal", put(put_signal::<C>))
        .route("/rate", put(put_rate::<C>))
        .route("/hold", put(put_hold::<C>).delete(delete_hold::<C>))
        .route("/targets", put(put_targets::<C>))
        .route("/headers", put(put_headers::<C>))
        .route("/stop", post(post_stop::<C>))
}

type Answer<T> = Result<Json<T>, Refused>;

fn success() -> Answer<ApiResponse> {
    Ok(Json(ApiResponse::success()))
}

/// The state of the test, and its most important numbers.
#[utoipa::path(get, path = "/status",
    responses((status = 200, body = TestStatus)),
    tag = "control")]
async fn get_status<C: Controls>(State(controls): State<C>) -> Json<TestStatus> {
    Json(controls.status())
}

/// All numbers, as of the latest control interval.
///
/// The messages in `first_errors` are only shown to those who may change the test.
#[utoipa::path(get, path = "/metrics",
    responses(
        (status = 200, body = LiveView,
         description = "Or, before there are any: `{\"ok\": false, \"error\": \"no metrics yet\"}`"),
    ),
    tag = "control")]
async fn get_metrics<C: Controls>(State(controls): State<C>, caller: Caller) -> Response {
    match controls.shown().get_metrics() {
        Some(mut metrics) => {
            if !caller.may(C::NEEDED.change) {
                metrics.totals.hide_messages();
            }
            Json(metrics).into_response()
        }
        None => Json(ApiResponse::error("no metrics yet")).into_response(),
    }
}

/// The same for Prometheus.
#[utoipa::path(get, path = "/metrics/prometheus",
    responses((status = 200, body = String, content_type = "text/plain")),
    tag = "control")]
async fn get_metrics_prometheus<C: Controls>(
    State(controls): State<C>,
    own: OwnCertificate,
) -> impl IntoResponse {
    let body = controls.shown().prometheus() + &own.exposition(&[]);
    ([(header::CONTENT_TYPE, prometheus::CONTENT_TYPE)], body)
}

/// The older name of `PUT /hold`.
#[utoipa::path(put, path = "/rate",
    request_body = UpdateRateRequest,
    responses(
        (status = 200, body = ApiResponse),
        (status = 400, body = ApiResponse),
        (status = 409, body = ApiResponse),
    ),
    tag = "control")]
#[deprecated]
async fn put_rate<C: Controls>(
    State(controls): State<C>,
    JsonBody(request): JsonBody<UpdateRateRequest>,
) -> Answer<ApiResponse> {
    let rps = request.checked().map_err(Refused::invalid)?;
    tracing::warn!(rps, "PUT /rate is deprecated, use PUT /hold instead");
    let test = controls.test(Purpose::Change)?;
    test.send(WorkerCommand::Hold(HoldCommand::Hold(rps)))?;
    success()
}

/// Hold the rate, whatever the controller wants. 0 pauses the load.
#[utoipa::path(put, path = "/hold",
    request_body = UpdateRateRequest,
    responses(
        (status = 200, body = HoldResponse),
        (status = 400, body = ApiResponse),
        (status = 409, body = ApiResponse),
    ),
    tag = "control")]
async fn put_hold<C: Controls>(
    State(controls): State<C>,
    JsonBody(request): JsonBody<UpdateRateRequest>,
) -> Answer<HoldResponse> {
    let rps = request.checked().map_err(Refused::invalid)?;
    let test = controls.test(Purpose::Change)?;
    test.send(WorkerCommand::Hold(HoldCommand::Hold(rps)))?;
    Ok(Json(HoldResponse::held_at(rps)))
}

/// Leave the rate to the controller again.
#[utoipa::path(delete, path = "/hold",
    responses((status = 200, body = ReleaseResponse), (status = 409, body = ApiResponse)),
    tag = "control")]
async fn delete_hold<C: Controls>(State(controls): State<C>) -> Answer<ReleaseResponse> {
    let test = controls.test(Purpose::Change)?;
    test.send(WorkerCommand::Hold(HoldCommand::Release))?;
    Ok(Json(ReleaseResponse::resumed()))
}

/// The rate controller, and what can be changed about it.
#[utoipa::path(get, path = "/controller",
    responses(
        (status = 200, body = ControllerView),
        (status = 409, body = ApiResponse),
        (status = 500, body = ApiResponse),
    ),
    tag = "control")]
async fn get_controller<C: Controls>(State(controls): State<C>) -> Answer<ControllerView> {
    let command = |response_tx| WorkerCommand::ControllerInfo { response_tx };
    ask(&controls, Purpose::Look, command).await.map(Json)
}

/// Change the rate controller. `GET /controller` has the actions and their fields.
#[utoipa::path(put, path = "/controller",
    request_body = UpdateControllerRequest,
    responses(
        (status = 200, body = Object, description = "What was changed, with the names of the action. For example that of a constant rate",
         example = json!({"ok": true, "previous_rps": 100.0, "new_rps": 200.0})),
        (status = 400, body = ApiResponse),
        (status = 409, body = ApiResponse),
        (status = 500, body = ApiResponse),
    ),
    tag = "control")]
async fn put_controller<C: Controls>(
    State(controls): State<C>,
    JsonBody(request): JsonBody<UpdateControllerRequest>,
) -> Answer<Value> {
    let command = |response_tx| WorkerCommand::ControllerUpdate {
        action: request.action,
        params: Value::Object(request.params),
        response_tx,
    };
    let answer = ask(&controls, Purpose::Change, command).await?;
    answer.map(Json).map_err(Refused::invalid)
}

fn not_started() -> Refused {
    Refused::conflict("the test has not started yet")
}

fn protocol_of(test: &RunningTest) -> Result<Protocol, Refused> {
    test.shown.protocol().ok_or_else(not_started)
}

/// Send the coordinator a command that it answers.
async fn ask<T>(
    controls: &impl Controls,
    purpose: Purpose,
    command: impl FnOnce(flume::Sender<T>) -> WorkerCommand,
) -> Result<T, Refused> {
    let (response_tx, response_rx) = flume::bounded(1);
    // Not kept: the question would stay in the queue of a test that is gone.
    controls.test(purpose)?.send(command(response_tx))?;
    // By the clock that the waits below are on.
    let deadline = tokio::time::Instant::now() + COORDINATOR_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        let answer = tokio::time::timeout(COORDINATOR_CHECK, response_rx.recv_async()).await;
        if let Ok(Ok(answer)) = answer {
            return Ok(answer);
        }
        // The most likely reason is that the test has ended in the meantime.
        // Then nobody may ever read the question.
        let test = controls.test(purpose);
        // It may have been answered just before that.
        if let Ok(answer) = response_rx.try_recv() {
            return Ok(answer);
        }
        test?;
        if answer.is_ok() {
            return Err(not_started());
        }
    }
    Err(Refused::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "timeout waiting for coordinator",
    ))
}

/// Replace all targets.
#[utoipa::path(put, path = "/targets",
    request_body = UpdateTargetsRequest,
    responses(
        (status = 200, body = ApiResponse),
        (status = 400, body = ApiResponse),
        (status = 409, body = ApiResponse),
    ),
    tag = "control")]
async fn put_targets<C: Controls>(
    State(controls): State<C>,
    JsonBody(request): JsonBody<UpdateTargetsRequest>,
) -> Answer<ApiResponse> {
    let test = controls.test(Purpose::Change)?;
    // Whoever executes the command could only ignore it.
    let changes = test.shown.target_changes().ok_or_else(not_started)?;
    changes.check().map_err(Refused::conflict)?;
    let targets = resolve(protocol_of(&test)?, request.targets).await?;
    // The lookup may have taken longer than the test.
    controls.test(Purpose::Change)?;
    test.send(WorkerCommand::UpdateTargets(targets))?;
    success()
}

/// Check new targets for the running protocol.
///
/// Host names of the socket protocols are resolved here, off the request
/// path, because a lookup would stall an I/O worker.
async fn resolve(protocol: Protocol, targets: Vec<String>) -> Result<Targets, Refused> {
    if targets.is_empty() {
        return Err(Refused::invalid("targets must not be empty"));
    }
    tokio::task::spawn_blocking(move || Targets::resolve(targets, protocol))
        .await
        .map_err(|e| Refused::invalid(format!("target lookup failed: {e}")))?
        .map_err(Refused::invalid)
}

/// Replace all headers of the requests.
#[utoipa::path(put, path = "/headers",
    request_body = UpdateMetadataRequest,
    responses(
        (status = 200, body = ApiResponse),
        (status = 400, body = ApiResponse),
        (status = 409, body = ApiResponse),
    ),
    tag = "control")]
async fn put_headers<C: Controls>(
    State(controls): State<C>,
    JsonBody(UpdateMetadataRequest { headers }): JsonBody<UpdateMetadataRequest>,
) -> Answer<ApiResponse> {
    let test = controls.test(Purpose::Change)?;
    let (protocol, body_length) = (protocol_of(&test)?, test.shown.body_length());
    check_headers(protocol, &headers, body_length).map_err(Refused::invalid)?;
    test.send(WorkerCommand::UpdateMetadata(headers))?;
    success()
}

/// Give the rate controller the value of an external signal.
#[utoipa::path(put, path = "/signal",
    request_body = PushSignalRequest,
    responses(
        (status = 200, body = ApiResponse),
        (status = 400, body = ApiResponse),
        (status = 409, body = ApiResponse),
    ),
    tag = "control")]
async fn put_signal<C: Controls>(
    State(controls): State<C>,
    JsonBody(PushSignalRequest { name, value }): JsonBody<PushSignalRequest>,
) -> Result<(Extension<About>, Json<ApiResponse>), Refused> {
    tracing::debug!(%name, value, "received pushed signal");
    let test = controls.test(Purpose::Change)?;
    let about = Extension(About::Signal(name.clone()));
    test.shown.push_signal(name, value);
    Ok((about, Json(ApiResponse::success())))
}

/// Ends the test, which then waits for its last requests. The second time, it
/// does not wait for them any longer.
#[utoipa::path(post, path = "/stop",
    responses((status = 200, body = ApiResponse), (status = 409, body = ApiResponse)),
    tag = "control")]
async fn post_stop<C: Controls>(State(controls): State<C>) -> Answer<ApiResponse> {
    controls.stop()?;
    success()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use netanvil_types::target::TargetChanges;

    use super::*;

    #[tokio::test]
    async fn targets_are_checked_for_the_running_protocol() {
        let accept = |protocol, target: &str| resolve(protocol, vec![target.into()]);

        let http = accept(Protocol::Http, "http://example.com/a").await;
        assert_eq!(http.unwrap().names(), ["http://example.com/a"]);
        let udp = accept(Protocol::Udp, "udp://localhost:80").await.unwrap();
        assert_eq!(udp.names(), ["udp://localhost:80"]);
        assert!(udp.addrs()[0].ip().is_loopback());

        assert!(accept(Protocol::Http, "tcp://127.0.0.1:80").await.is_err());
        assert!(accept(Protocol::Tcp, "127.0.0.1").await.is_err());
        assert!(resolve(Protocol::Http, vec![]).await.is_err());
    }

    const ANYTHING: Needed = Needed {
        look: Permission::ReadTests,
        signal: Permission::PushSignal,
        change: Permission::ControlAnyTest,
    };

    /// A test that ends after it was looked at for the first time.
    #[derive(Clone)]
    struct EndsSoon {
        test: RunningTest,
        was_looked_at: Arc<AtomicBool>,
    }

    impl Controls for EndsSoon {
        const NEEDED: Needed = ANYTHING;

        fn test(&self, _: Purpose) -> Result<RunningTest, Refused> {
            match self.was_looked_at.swap(true, Ordering::SeqCst) {
                false => Ok(self.test.clone()),
                true => Err(is_ending()),
            }
        }

        fn shown(&self) -> SharedState {
            self.test.shown.clone()
        }

        fn stop(&self) -> Result<(), Refused> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn new_targets_are_refused_unless_the_test_takes_them() {
        #[derive(Clone)]
        struct Runs(RunningTest);
        impl Controls for Runs {
            const NEEDED: Needed = ANYTHING;

            fn test(&self, _: Purpose) -> Result<RunningTest, Refused> {
                Ok(self.0.clone())
            }
            fn shown(&self) -> SharedState {
                self.0.shown.clone()
            }
            fn stop(&self) -> Result<(), Refused> {
                unreachable!()
            }
        }
        let (commands, received) = flume::unbounded();
        let shown = SharedState::new();
        shown.set_test(&Default::default());
        let put = || {
            let targets = vec!["http://localhost/".into()];
            let shown = shown.clone();
            let commands = commands.clone();
            let request = JsonBody(UpdateTargetsRequest { targets });
            put_targets(State(Runs(RunningTest { shown, commands })), request)
        };
        let refused = put().await.unwrap_err();
        assert_eq!(refused.status, StatusCode::CONFLICT, "still loading");
        shown.set_target_changes(TargetChanges::Refused("fixed"));
        let refused = put().await.unwrap_err();
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert!(received.is_empty());
        shown.set_target_changes(TargetChanges::Taken);
        assert!(put().await.is_ok());
        assert_eq!(received.len(), 1);
        // That was the answer of this test, and the next one is loading.
        shown.set_test(&Default::default());
        let refused = put().await.unwrap_err();
        assert_eq!(refused.status, StatusCode::CONFLICT);
    }

    /// A test that is gone. Nothing is asked of it, so no handler waits.
    #[derive(Clone)]
    struct Gone;

    impl Controls for Gone {
        const NEEDED: Needed = Needed {
            look: Permission::ReadTests,
            signal: Permission::PushSignal,
            change: Permission::ControlAnyTest,
        };

        fn test(&self, _: Purpose) -> Result<RunningTest, Refused> {
            Err(is_ending())
        }

        fn shown(&self) -> SharedState {
            SharedState::new()
        }

        fn stop(&self) -> Result<(), Refused> {
            Err(is_ending())
        }
    }

    /// A test that calls the handlers in process reaches what a service has, and
    /// nothing else.
    #[tokio::test]
    async fn the_handlers_without_a_service_are_those_of_the_routes() {
        use axum::body::Body;
        use axum::extract::Request;
        use netanvil_serve::Route;
        use tower::ServiceExt;

        let routes = routes::<Gone>().list();
        assert_eq!(routes.len(), 12);
        let router = handlers().with_state(Gone);
        let (mut served, mut answered) = (BTreeSet::new(), BTreeSet::new());
        for Route { method, path, .. } in &routes {
            served.insert((path, method.as_str()));
            // The other methods of each path, too.
            for method in ["GET", "PUT", "POST", "DELETE", "PATCH"] {
                let request = Request::builder().method(method).uri(path);
                let request = request.body(Body::empty()).unwrap();
                let status = router.clone().oneshot(request).await.unwrap().status();
                // No handler gives one of these two answers, only axum does.
                if status != StatusCode::NOT_FOUND && status != StatusCode::METHOD_NOT_ALLOWED {
                    answered.insert((path, method));
                }
            }
        }
        assert_eq!(answered, served);
    }

    #[tokio::test]
    async fn new_targets_are_not_for_a_test_that_ends_during_the_lookup() {
        let (commands, received) = flume::unbounded();
        let shown = SharedState::new();
        shown.set_test(&Default::default());
        shown.set_target_changes(TargetChanges::Taken);
        let controls = EndsSoon {
            test: RunningTest { shown, commands },
            was_looked_at: Arc::default(),
        };
        let targets = vec!["http://localhost/".into()];
        let request = JsonBody(UpdateTargetsRequest { targets });
        let refused = put_targets(State(controls), request).await.unwrap_err();
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert!(received.is_empty());
    }
}
