//! The commands of a leader. See `netanvil_proto::cluster`.

use std::net::IpAddr;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use netanvil_api::node_result;
use netanvil_core::WorkerCommand;
use netanvil_proto::cluster::*;
use netanvil_serve::{
    self as serve, route, without_values, work_on, Caller, ClientAddress, Permission, Routes,
};
use netanvil_types::text::printable;
use netanvil_types::{check_rps, HoldCommand};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use crate::clock::now;
use crate::lifecycle::{Agent, By, Node, StartError, Test};

/// Longest lease that is granted. Far beyond three control intervals.
const MAX_LEASE: Duration = Duration::from_secs(3600);

pub(crate) fn add_to(routes: Routes<Agent>) -> Routes<Agent> {
    let drive = Permission::DriveAgent;
    routes
        .add_large(drive, route!(prepare))
        .add(drive, route!(start))
        .add(drive, route!(rate))
        .add(drive, route!(report))
        .add(drive, route!(stop))
        .add(drive, route!(result))
        .add_large(drive, route!(revoked))
}

#[derive(Debug)]
pub(crate) struct Refused(RefusalCode, String);

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let Self(code, error) = self;
        let error = serve::shortened_to(MAX_AGENT_ERROR_BYTES, error);
        tracing::warn!(?code, "refusing a command: {}", printable(&error));
        let status = match code {
            RefusalCode::Invalid | RefusalCode::Other => StatusCode::BAD_REQUEST,
            RefusalCode::WrongTest => StatusCode::NOT_FOUND,
            RefusalCode::VersionMismatch
            | RefusalCode::Busy
            | RefusalCode::WrongPhase
            | RefusalCode::OutOfOrder => StatusCode::CONFLICT,
        };
        let ok = false;
        (status, Json(Refusal { ok, code, error })).into_response()
    }
}

type Answer<T> = Result<Json<T>, Refused>;

fn done() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": true }))
}

fn parse<T: DeserializeOwned>(body: &Bytes) -> Result<T, Refused> {
    serde_json::from_slice(body)
        .map_err(|e| without_values(&format!("invalid JSON: {e}")))
        .map_err(|e| Refused(RefusalCode::Invalid, e))
}

/// The test that a command is about.
fn addressed<'a>(node: &'a mut Node, test: &TestRef) -> Result<&'a mut Test, Refused> {
    let doing = match node.active_test() {
        Some(active) => format!("busy with {}", active.describe()),
        None => "idle".into(),
    };
    match &mut node.test {
        Some(current) if current.owner.as_ref().is_some_and(|o| o.test == *test) => Ok(current),
        _ => Err(Refused(
            RefusalCode::WrongTest,
            format!("not running {test}; this agent is {doing}"),
        )),
    }
}

/// What is in a `prepare` command, if this agent can carry it out.
fn read_prepare(body: &Bytes) -> Result<PrepareRequest, Refused> {
    // Another version may not have the same fields, so this comes first.
    #[derive(Deserialize)]
    struct Version {
        protocol_version: u32,
        release: String,
    }
    let version: Version = parse(body)?;
    if version.protocol_version != PROTOCOL_VERSION {
        return Err(Refused(
            RefusalCode::VersionMismatch,
            format!(
                "the leader (release {}) uses version {} of the cluster protocol, \
                 this agent (release {RELEASE}) version {PROTOCOL_VERSION}",
                version.release, version.protocol_version
            ),
        ));
    }
    let request: PrepareRequest = parse(body)?;
    let checked = request.test.check();
    checked.map_err(|e| Refused(RefusalCode::Invalid, e))?;
    Ok(request)
}

/// Why something was not done that had to be checked again after a while.
enum Failed {
    Command(Refused),
    /// In the form that every service has for it.
    Request(serve::Refused),
}

impl From<Refused> for Failed {
    fn from(refused: Refused) -> Self {
        Self::Command(refused)
    }
}

impl From<serve::Refused> for Failed {
    fn from(refused: serve::Refused) -> Self {
        Self::Request(refused)
    }
}

impl From<StartError> for Failed {
    fn from(error: StartError) -> Self {
        let (code, why) = match error {
            StartError::Busy(with) => (RefusalCode::Busy, format!("busy with {with}")),
            StartError::Blocked(e) => (RefusalCode::Busy, e),
            StartError::Rejected(e) => (RefusalCode::Invalid, e),
            StartError::Failed(e) => (RefusalCode::Other, e),
            StartError::NotAllowed(refused) => return refused.into(),
        };
        Refused(code, why).into()
    }
}

impl IntoResponse for Failed {
    fn into_response(self) -> Response {
        match self {
            Self::Command(refused) => refused.into_response(),
            Self::Request(refused) => refused.into_response(),
        }
    }
}

/// `prepare` was carried out, now or before.
fn prepared(test: &Test, your_address: IpAddr) -> Json<PrepareAnswer> {
    let last_use = test.used_before.as_ref();
    Json(PrepareAnswer {
        use_id: test.use_id.clone(),
        last_use: last_use.map(|last| last.describe(your_address)),
    })
}

/// Load a test and get ready to start it.
#[utoipa::path(post, path = "/cluster/prepare",
    request_body(content = Object, description = "For a leader of the same version"),
    responses(
        (status = 200),
        (status = 400, body = Object, description = "What is wrong with the command"),
        (status = 409, body = Object, description = "It does not fit what the agent is doing, or comes from another version"),
    ),
    tag = "cluster")]
async fn prepare(
    State(agent): State<Agent>,
    caller: Caller,
    ClientAddress(address): ClientAddress,
    request: Request,
) -> Result<Json<PrepareAnswer>, Failed> {
    let reader = agent.clone();
    let read = work_on(request, move |body, _| -> Result<_, Failed> {
        let request = read_prepare(&body)?;
        reader.check(&request.config)?;
        Ok(request)
    });
    let request = read.await??;
    agent.wait_until_free().await;
    agent.check_client(&caller)?;
    {
        // The leader may repeat a request to which it got no answer.
        let mut node = agent.lock();
        if let Ok(test) = addressed(&mut node, &request.test) {
            if test.is_finished() {
                let message = format!("{} has already finished", request.test);
                return Err(Refused(RefusalCode::WrongPhase, message).into());
            }
            test.continue_for(&caller);
            return Ok(prepared(test, address));
        }
    }
    // Who has submitted it is in the records of that leader.
    let leader = caller.who();
    tracing::info!(
        test = %request.test,
        leader = %leader.name,
        serial = %leader.serial,
        %address,
        "preparing a test for a leader"
    );
    let lease = Duration::from_millis(request.lease_ms).min(MAX_LEASE);
    let (load, test) = (request.planned_load, request.test);
    let by = By {
        leader: caller,
        address,
    };
    agent.prepare(request.config, load, test.clone(), lease, &by)?;
    let mut node = agent.lock();
    let test = addressed(&mut node, &test)?;
    Ok(prepared(test, address))
}

/// What this agent goes by, as far as it is about the CAs of whoever asks.
pub(crate) fn revocation_lists(agent: &Agent, caller: &Caller) -> RevocationLists {
    let lists = agent
        .tls
        .revocation_lists(caller.certificates())
        .into_iter();
    lists
        .map(|list| RevocationList {
            ca: list.ca,
            number: list.number,
            issued: list.issued,
        })
        .collect()
}

/// Go by these lists of revoked certificates where they are genuine and newer, also while
/// another leader uses the agent. The answer says which ones it goes by now.
#[utoipa::path(post, path = "/cluster/revoked",
    request_body(content = Object, description = "For a leader of the same version"),
    responses(
        (status = 200),
        (status = 400, body = Object, description = "What is wrong with the command or the lists"),
    ),
    tag = "cluster")]
async fn revoked(
    State(agent): State<Agent>,
    caller: Caller,
    request: Request,
) -> Result<Json<RevokedAnswer>, Failed> {
    let (taker, leader) = (agent.clone(), caller.clone());
    // The lists can be long, and it writes files.
    let taken = work_on(request, move |body, still| -> Result<(), Failed> {
        let RevokedRequest { test, lists } = parse(&body)?;
        still.check()?;
        if let Some(test) = test {
            // It is not there any more if it has just ended.
            if let Ok(test) = addressed(&mut taker.lock(), &test) {
                test.continue_for(&leader);
            }
        }
        let taken = taker.tls.take_lists(&lists, leader.certificates());
        Ok(taken.map_err(|e| Refused(RefusalCode::Invalid, e))?)
    });
    taken.await??;
    agent.check_certificates();
    Ok(Json(RevokedAnswer {
        revocation_lists: revocation_lists(&agent, &caller),
    }))
}

/// Check a `start` or `rate` command and pass its rate on.
fn accept_rate<'a>(
    node: &'a mut Node,
    leader: &Caller,
    request: &RateRequest,
) -> Result<&'a mut Test, Refused> {
    let test = addressed(node, &request.test)?;
    test.continue_for(leader);
    test.renew_lease(Duration::from_millis(request.heard_ms));
    check_rps("rps", request.rps).map_err(|e| Refused(RefusalCode::Invalid, e.to_string()))?;
    if request.seq <= test.last_seq {
        let message = format!(
            "command {} came after command {}",
            request.seq, test.last_seq
        );
        return Err(Refused(RefusalCode::OutOfOrder, message));
    }
    Ok(test)
}

fn wrong_phase(command: &str, test: &Test) -> Refused {
    let message = format!("cannot {command}: the test is {:?}", test.phase).to_lowercase();
    Refused(RefusalCode::WrongPhase, message)
}

/// Start sending requests.
#[utoipa::path(post, path = "/cluster/start",
    request_body(content = Object, description = "For a leader of the same version"),
    responses(
        (status = 200),
        (status = 400, body = Object, description = "What is wrong with the command"),
        (status = 404, body = Object, description = "The agent does not run this test"),
        (status = 409, body = Object, description = "It does not fit what the agent is doing, or comes from another version"),
    ),
    tag = "cluster")]
async fn start(
    State(agent): State<Agent>,
    caller: Caller,
    body: Bytes,
) -> Answer<serde_json::Value> {
    let StartRequest {
        rate: request,
        placement,
    } = parse(&body)?;
    let mut node = agent.lock();
    let test = accept_rate(&mut node, &caller, &request)?;
    if test.phase != TestPhase::Ready {
        return Err(wrong_phase("start", test));
    }
    if !placement.has_room_for(test.workers) {
        let message = format!("{placement:?} has no room for {} workers", test.workers);
        return Err(Refused(RefusalCode::Invalid, message));
    }
    // Before the go-ahead, so that the first request already has this rate.
    test.allow_requests(request.max_requests);
    let rate = WorkerCommand::Hold(HoldCommand::Hold(request.rps));
    if test.commands.send(rate).is_err() || !test.begin(placement) {
        return Err(wrong_phase("start", test));
    }
    test.last_seq = request.seq;
    Ok(done())
}

/// Change the rate.
#[utoipa::path(post, path = "/cluster/rate",
    request_body(content = Object, description = "For a leader of the same version"),
    responses(
        (status = 200),
        (status = 400, body = Object, description = "What is wrong with the command"),
        (status = 404, body = Object, description = "The agent does not run this test"),
        (status = 409, body = Object, description = "It does not fit what the agent is doing, or comes from another version"),
    ),
    tag = "cluster")]
async fn rate(
    State(agent): State<Agent>,
    caller: Caller,
    body: Bytes,
) -> Answer<serde_json::Value> {
    let request: RateRequest = parse(&body)?;
    let mut node = agent.lock();
    let test = accept_rate(&mut node, &caller, &request)?;
    let rate = WorkerCommand::Hold(HoldCommand::Hold(request.rps));
    let running = test.phase == TestPhase::Running && !test.is_abandoned();
    if !running || test.commands.send(rate).is_err() {
        return Err(wrong_phase("change the rate", test));
    }
    test.allow_requests(request.max_requests);
    test.last_seq = request.seq;
    Ok(done())
}

/// How the test is going. Also says that the leader still wants it.
#[utoipa::path(post, path = "/cluster/report",
    request_body(content = Object, description = "For a leader of the same version"),
    responses(
        (status = 200),
        (status = 400, body = Object, description = "What is wrong with the command"),
        (status = 404, body = Object, description = "The agent does not run this test"),
        (status = 409, body = Object, description = "It does not fit what the agent is doing, or comes from another version"),
    ),
    tag = "cluster")]
pub(crate) async fn report(
    State(agent): State<Agent>,
    caller: Caller,
    body: Bytes,
) -> Answer<TestReport> {
    let request: ReportRequest = parse(&body)?;
    let insight = {
        let mut node = agent.lock();
        let test = addressed(&mut node, &request.test)?;
        test.continue_for(&caller);
        test.renew_lease(Duration::from_millis(request.heard_ms));
        test.insight.clone()
    };
    let details = match &request.details {
        Some(details) => Some(insight.answer(details).await),
        None => None,
    };
    write_report(&agent, request.test, details).map(Json)
}

/// All but the `details` is from now.
fn write_report(
    agent: &Agent,
    test_ref: TestRef,
    details: Option<Details>,
) -> Result<TestReport, Refused> {
    let mut node = agent.lock();
    let test = addressed(&mut node, &test_ref)?;
    let accepted = test.owner.as_ref().map(|o| o.accepted);
    Ok(TestReport {
        test: test_ref,
        at_ms: accepted.map_or(0, |t| now().saturating_duration_since(t).as_millis() as u64),
        phase: match test.lease_has_ended() {
            // The engine has yet to notice.
            true => test.phase.max(TestPhase::Draining),
            false => test.phase,
        },
        error: test.outcome.as_ref().and_then(|o| o.error.clone()),
        invalid: test.outcome.as_ref().is_some_and(|o| o.invalid),
        warnings: test.warnings.clone(),
        workers: test.workers,
        window: test.progress.latest(),
        details,
    })
}

/// End the test.
#[utoipa::path(post, path = "/cluster/stop",
    request_body(content = Object, description = "For a leader of the same version"),
    responses(
        (status = 200),
        (status = 400, body = Object, description = "What is wrong with the command"),
        (status = 404, body = Object, description = "The agent does not run this test"),
        (status = 409, body = Object, description = "It does not fit what the agent is doing, or comes from another version"),
    ),
    tag = "cluster")]
async fn stop(State(agent): State<Agent>, body: Bytes) -> Answer<serde_json::Value> {
    let request: StopRequest = parse(&body)?;
    let mut node = agent.lock();
    let test = addressed(&mut node, &request.test)?;
    match (request.now, request.load_ended) {
        (true, _) => test.stop_now(),
        (false, true) => test.end_load(),
        (false, false) => test.stop(),
    }
    Ok(done())
}

/// The result of a test that has ended.
#[utoipa::path(post, path = "/cluster/result",
    request_body(content = Object, description = "For a leader of the same version"),
    responses(
        (status = 200),
        (status = 400, body = Object, description = "What is wrong with the command"),
        (status = 404, body = Object, description = "The agent does not run this test"),
        (status = 409, body = Object, description = "It does not fit what the agent is doing, or comes from another version"),
    ),
    tag = "cluster")]
async fn result(State(agent): State<Agent>, body: Bytes) -> Answer<TestOutcome> {
    let request: TestRequest = parse(&body)?;
    let mut node = agent.lock();
    let test = addressed(&mut node, &request.test)?;
    let Some(outcome) = &test.outcome else {
        return Err(wrong_phase("fetch the result", test));
    };
    Ok(Json(TestOutcome {
        error: outcome.error.clone(),
        result: outcome.result.as_ref().map(node_result),
    }))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::sync::mpsc;

    use axum::body::HttpBody;
    use netanvil_certs::testing::{self, Machine};
    use netanvil_serve::{Access, Kind, Port, Service};
    use netanvil_types::TestConfig;

    use super::*;
    use crate::lifecycle::tests::{agent_with, with_a_revoked_client};

    /// A leader reads 64 KiB of an answer. Characters like these take six bytes in JSON.
    #[test]
    fn a_refusal_that_repeats_the_test_is_not_too_long_for_a_leader() {
        let refused = Refused(RefusalCode::Invalid, "\u{1}".repeat(1 << 20));
        let length = refused.into_response().body().size_hint().exact();
        assert!(length.unwrap() < 64 * 1024, "{length:?}");
    }

    /// It may wait for its turn behind the lists of others.
    #[test]
    fn a_leader_is_checked_again_when_its_lists_are_read() {
        let machine = Machine::new();
        let tls = machine.server(Kind::Agent);
        let agent = agent_with(tls.clone());
        let access = Access {
            tls: tls.clone(),
            allowed_hosts: Vec::new(),
        };
        let service = Service::bind(Port::Agent, "127.0.0.1:0", access).unwrap();
        let addr = service.local_addr().unwrap().to_string();
        let (go_on, waits) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            // Large bodies are read on this thread, which is busy.
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            runtime.block_on(async {
                tokio::task::spawn_blocking(move || waits.recv());
                let routes = add_to(Routes::default()).with_state(agent);
                service.serve(routes).await.unwrap();
            });
        });

        let (files, leader) = machine.somebody(Port::Agent, Kind::Leader, "leader1");
        let mut stream = testing::connect(&addr, &*files, Duration::from_secs(60));
        let lists = std::fs::read_to_string(machine.dir().revoked()).unwrap();
        let request = RevokedRequest { test: None, lists };
        let body = format!(
            "{}{}",
            serde_json::to_string(&request).unwrap(),
            " ".repeat(100_000)
        );
        let request = format!(
            "POST /cluster/revoked HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).unwrap();
        // The service has received it all, and has checked the certificate for the last time
        // before that.
        std::thread::sleep(Duration::from_millis(500));
        let ca = machine.dir().ca().unwrap();
        let revoked = [leader.who().serial.clone()];
        machine.dir().revoke(&ca, &revoked, machine.now()).unwrap();
        tls.refresh();
        go_on.send(()).unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        assert!(answer.contains("has been revoked"), "{answer}");
    }

    /// It takes a while until a large test was read, and until there is room for it.
    #[tokio::test]
    async fn a_leader_is_checked_again_when_its_test_is_prepared() {
        let (agent, by) = with_a_revoked_client();
        let config = TestConfig {
            targets: vec!["http://127.0.0.1:9".into()],
            ..Default::default()
        };
        let request = PrepareRequest {
            protocol_version: PROTOCOL_VERSION,
            release: RELEASE.into(),
            test: TestRef {
                test_id: "t".into(),
                leader_id: "l".into(),
            },
            lease_ms: 1000,
            planned_load: config.planned_load(),
            config,
        };
        let request = serde_json::to_vec(&request).unwrap();
        let request = Request::new(request.into());
        let address = ClientAddress(by.address);
        let answer = prepare(State(agent.clone()), by.leader, address, request).await;
        let answer = answer.into_response();
        assert_eq!(answer.status(), StatusCode::FORBIDDEN);
        // For the record.
        let refused: &serve::Refused = answer.extensions().get().unwrap();
        assert!(refused.error.contains("revoked"), "{}", refused.error);
        assert!(agent.lock().active_test().is_none());
    }
}
