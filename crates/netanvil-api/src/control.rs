//! What a running test answers to, wherever it runs.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use netanvil_core::WorkerCommand;
use netanvil_proto::*;
use netanvil_serve::{
    route, About, ApiResponse, Caller, JsonBody, LargeAnswers, OwnCertificate, Permission, Refused,
    Routes,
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

/// The way to the coordinator of a test, for all who want something from it.
#[derive(Debug, Clone)]
pub struct Commands {
    sender: flume::Sender<WorkerCommand>,
    /// Whether the rate is held, or will be when the coordinator gets there.
    is_held: Arc<Mutex<bool>>,
}

impl Commands {
    pub fn new(sender: flume::Sender<WorkerCommand>) -> Self {
        Self {
            sender,
            is_held: Arc::default(),
        }
    }

    /// Returns whether that can change anything, which the release of a rate that nobody
    /// holds cannot. Fails if nobody listens any more.
    pub fn send(&self, command: WorkerCommand) -> Result<bool, flume::SendError<WorkerCommand>> {
        let WorkerCommand::Hold(hold) = &command else {
            return self.sender.send(command).map(|()| true);
        };
        let holds = matches!(hold, HoldCommand::Hold(_));
        // Until it is sent, so that others are in the same order here and there.
        let mut is_held = self.is_held.lock().unwrap();
        self.sender.send(command)?;
        Ok(std::mem::replace(&mut *is_held, holds) || holds)
    }

    /// How many the coordinator has not taken yet.
    fn waiting(&self) -> usize {
        self.sender.len()
    }

    /// Nobody listens any more.
    pub fn is_disconnected(&self) -> bool {
        self.sender.is_disconnected()
    }
}

/// The test that is sending requests.
#[derive(Clone)]
pub struct RunningTest {
    pub shown: SharedState,
    pub commands: Commands,
}

impl RunningTest {
    /// How many commands can wait for the coordinator. It takes them at once, unless its
    /// machine is overloaded, and each can have 64 KiB.
    const MOST_WAITING: usize = 100;

    /// The same for targets, which can have 64 MiB.
    const MOST_WAITING_TARGETS: usize = 4;

    /// The same for the wish to end the test. It has room when nothing else has any.
    const MOST_WAITING_STOPS: usize = 1000;

    /// Refused if nobody listens any more, or if too many others have not been heard yet.
    /// Returns the same as [`Commands::send`].
    pub(crate) fn send(&self, command: WorkerCommand) -> Result<bool, Refused> {
        let most = match command {
            WorkerCommand::UpdateTargets(_) => Self::MOST_WAITING_TARGETS,
            WorkerCommand::Stop | WorkerCommand::StopNow => Self::MOST_WAITING_STOPS,
            _ => Self::MOST_WAITING,
        };
        if self.commands.waiting() >= most {
            let why = "too many changes wait for the test to take them: try again later";
            return Err(Refused::new(StatusCode::TOO_MANY_REQUESTS, why));
        }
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
    ///
    /// Returns whether that has changed anything, which only the first two can.
    fn stop(&self) -> Result<bool, Refused>;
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
        .add_large(metrics, route!(get_metrics::<C>))
        .add_large(metrics, route!(get_metrics_prometheus::<C>))
        .add(look, route!(get_status::<C>))
        .add_large(look, route!(get_controller::<C>))
        .add(signal, route!(put_signal::<C>))
        .add(change, route!(put_rate::<C>))
        .add(change, route!(put_hold::<C>))
        .add_end(change, route!(delete_hold::<C>))
        .add(change, route!(put_controller::<C>))
        .add_large(change, route!(put_targets::<C>))
        .add(change, route!(put_headers::<C>))
        .add_end(change, route!(post_stop::<C>))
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
async fn get_metrics<C: Controls>(
    State(controls): State<C>,
    caller: Caller,
    answers: LargeAnswers,
) -> Result<Response, Refused> {
    let Some(mut metrics) = controls.shown().get_metrics() else {
        return Ok(Json(ApiResponse::error("no metrics yet")).into_response());
    };
    let view = move || {
        if !caller.may(C::NEEDED.change) {
            metrics.totals.hide_messages();
        }
        Ok(metrics)
    };
    answers.make(None, view).await
}

/// The same for Prometheus.
#[utoipa::path(get, path = "/metrics/prometheus",
    responses((status = 200, body = String, content_type = "text/plain")),
    tag = "control")]
async fn get_metrics_prometheus<C: Controls>(
    State(controls): State<C>,
    own: OwnCertificate,
    answers: LargeAnswers,
) -> Result<Response, Refused> {
    let text = move || controls.shown().prometheus() + &own.exposition(&[]);
    answers.make_text(prometheus::CONTENT_TYPE, text).await
}

/// The older name of `PUT /hold`.
#[utoipa::path(put, path = "/rate",
    request_body = UpdateRateRequest,
    responses(
        (status = 200, body = ApiResponse),
        (status = 400, body = ApiResponse),
        (status = 409, body = ApiResponse),
        (status = 429, body = ApiResponse, description = "Too many others wait for the test"),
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
        (status = 429, body = ApiResponse, description = "Too many others wait for the test"),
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
    responses(
        (status = 200, body = ReleaseResponse),
        (status = 409, body = ApiResponse),
        (status = 429, body = ApiResponse, description = "Too many others wait for the test"),
    ),
    tag = "control")]
async fn delete_hold<C: Controls>(State(controls): State<C>) -> Result<impl IntoResponse, Refused> {
    let test = controls.test(Purpose::Change)?;
    let was_held = test.send(WorkerCommand::Hold(HoldCommand::Release))?;
    let body = Json(ReleaseResponse::resumed());
    Ok((About::nothing_unless(was_held), body))
}

/// The rate controller, and what can be changed about it.
#[utoipa::path(get, path = "/controller",
    responses(
        (status = 200, body = ControllerView),
        (status = 409, body = ApiResponse),
        (status = 429, body = ApiResponse, description = "Too many others wait for the test"),
        (status = 500, body = ApiResponse),
    ),
    tag = "control")]
async fn get_controller<C: Controls>(
    State(controls): State<C>,
    answers: LargeAnswers,
) -> Result<Response, Refused> {
    let command = |response_tx| WorkerCommand::ControllerInfo { response_tx };
    // It can have any number of steps.
    let view = ask(&controls, Purpose::Look, command);
    answers.send::<ControllerView>(view).await
}

/// Change the rate controller. `GET /controller` has the actions and their fields.
#[utoipa::path(put, path = "/controller",
    request_body = UpdateControllerRequest,
    responses(
        (status = 200, body = Object, description = "What was changed, with the names of the action. For example that of a constant rate",
         example = json!({"ok": true, "previous_rps": 100.0, "new_rps": 200.0})),
        (status = 400, body = ApiResponse),
        (status = 409, body = ApiResponse),
        (status = 429, body = ApiResponse, description = "Too many others wait for the test"),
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
        (status = 429, body = ApiResponse, description = "Too many others wait for the test"),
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
        (status = 429, body = ApiResponse, description = "Too many others wait for the test"),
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
        (status = 429, body = ApiResponse, description = "There are too many signals with other names"),
    ),
    tag = "control")]
async fn put_signal<C: Controls>(
    State(controls): State<C>,
    JsonBody(PushSignalRequest { name, value }): JsonBody<PushSignalRequest>,
) -> Result<(Extension<About>, Json<ApiResponse>), Refused> {
    let test = controls.test(Purpose::Change)?;
    let about = Extension(About::Signal(name.as_str().into()));
    let pushed = test.shown.push_signal(name, value);
    pushed.map_err(|e| Refused::new(StatusCode::TOO_MANY_REQUESTS, e.to_string()))?;
    Ok((about, Json(ApiResponse::success())))
}

/// Ends the test, which then waits for its last requests. The second time, it
/// does not wait for them any longer.
#[utoipa::path(post, path = "/stop",
    responses((status = 200, body = ApiResponse), (status = 409, body = ApiResponse)),
    tag = "control")]
async fn post_stop<C: Controls>(State(controls): State<C>) -> Result<impl IntoResponse, Refused> {
    let has_changed = controls.stop()?;
    let body = Json(ApiResponse::success());
    Ok((About::nothing_unless(has_changed), body))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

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

        fn stop(&self) -> Result<bool, Refused> {
            unreachable!()
        }
    }

    /// Whoever has made too many other changes can still end a test and let go of its rate.
    #[test]
    fn only_an_end_works_after_too_many_changes() {
        let routes = routes::<EndsSoon>();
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
        assert_eq!(ends, ["DELETE /hold", "POST /stop"]);
    }

    /// Nobody takes them here, as on a machine that has too much to do.
    #[test]
    fn only_so_many_commands_wait() {
        let (commands, received) = flume::unbounded();
        let commands = Commands::new(commands);
        let shown = SharedState::new();
        let test = RunningTest { shown, commands };
        let targets = || test.send(WorkerCommand::UpdateTargets(Targets::default()));
        for _ in 0..RunningTest::MOST_WAITING_TARGETS {
            targets().unwrap();
        }
        assert!(targets().is_err());
        received.drain().for_each(drop);
        let send = || test.send(WorkerCommand::UpdateMetadata(Vec::new()));
        for _ in 0..RunningTest::MOST_WAITING {
            send().unwrap();
        }
        let refused = send().unwrap_err();
        assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
        test.send(WorkerCommand::Stop).unwrap();
        assert!(matches!(received.drain().last(), Some(WorkerCommand::Stop)));
        send().unwrap();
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
            fn stop(&self) -> Result<bool, Refused> {
                unreachable!()
            }
        }
        let (commands, received) = flume::unbounded();
        let commands = Commands::new(commands);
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

    #[tokio::test]
    async fn new_targets_are_not_for_a_test_that_ends_during_the_lookup() {
        let (commands, received) = flume::unbounded();
        let commands = Commands::new(commands);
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
