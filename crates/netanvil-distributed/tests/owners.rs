//! Whose test it is: who may submit it, change it and see what it sends, and what a
//! leader keeps about that.

use std::future::Future;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use netanvil_agent::AgentServer;
use netanvil_certs::testing::{self, machine};
use netanvil_certs::ServerFiles;
use netanvil_distributed::leader_api::{self, LeaderApiState};
use netanvil_distributed::result_store::unfinished;
use netanvil_distributed::{
    Answer, CancelResult, EnqueueError, LeaderMetricsState, NotSent, QueueConfig, ResultStore,
    TestId, TestQueue, TestStatus,
};
use netanvil_proto::log::{Level, Log};
use netanvil_serve::{
    Access, Audit, Caller, ClientTls, Kind, Permission, Port, Refused, ServerTls, Service, Who,
};
use netanvil_test_servers::{json, recording};
use netanvil_types::{PluginConfig, PluginType, SignalName, TestConfig, HIDDEN};
use rustls::pki_types::CertificateDer;
use serde_json::{json, Value};
use tokio::task::{spawn_blocking, spawn_local, LocalSet};
use tokio::time::{sleep, timeout};

/// What the message of a request says that nobody accepted.
const REFUSED: &str = "onnection refused";

/// Runs until somebody stops it.
fn endless() -> TestConfig {
    let test = json!({
        "targets": ["http://127.0.0.1:1/"],
        "duration": "300s",
        "cores": 1,
        "rate": { "type": "Static", "rps": 1 },
    });
    serde_json::from_value(test).unwrap()
}

fn lua(source: &str) -> Option<PluginConfig> {
    Some(PluginConfig {
        plugin_type: PluginType::Lua,
        source: source.into(),
        limits: Default::default(),
    })
}

fn open(dir: &Path) -> TestQueue {
    TestQueue::new(ResultStore::open(dir, 100).unwrap())
}

fn signal(name: &str) -> SignalName {
    name.to_string().try_into().unwrap()
}

fn caller(kind: Kind, name: &str) -> Caller {
    machine().caller(Port::LeaderServer, kind, name)
}

/// Let the queue run its tests on this agent until the test ends.
fn run(queue: &TestQueue, agent: &str) {
    let tls = machine().client(Kind::Leader, Kind::Agent);
    let config = QueueConfig {
        workers: vec![agent.into()],
        tls: tls.clone(),
        external_metrics: None,
        leader_metrics: LeaderMetricsState::new(tls),
    };
    let queue = queue.clone();
    spawn_local(async move { queue.run_scheduler(config).await });
}

/// An agent of this machine.
fn agent() -> String {
    let access = machine().access(Kind::Agent);
    let agent = AgentServer::new("127.0.0.1:0", 1, None, access).unwrap();
    let addr = agent.local_addr().unwrap().to_string();
    std::thread::spawn(move || agent.run());
    addr
}

/// An agent that never answers. A test runs while the leader waits for it.
fn silent_agent() -> (String, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    (listener.local_addr().unwrap().to_string(), listener)
}

async fn until(queue: &TestQueue, id: &TestId, is_there: impl Fn(TestStatus) -> bool) {
    let waits = async {
        while !is_there(queue.get_info(id).unwrap().status) {
            sleep(Duration::from_millis(10)).await;
        }
    };
    let status = || queue.get_info(id).unwrap().status;
    let arrived = timeout(Duration::from_secs(60), waits).await;
    arrived.unwrap_or_else(|_| panic!("the test is still {}", status()));
}

/// A route could forget it.
#[test]
fn the_queue_itself_knows_who_may_submit_what() {
    let dir = tempfile::tempdir().unwrap();
    let queue = open(dir.path());
    let with_plugin = || TestConfig {
        plugin: lua("function generate(ctx) return { url = 'http://127.0.0.1:1/' } end"),
        ..endless()
    };
    for (kind, plain, plugin) in [
        (Kind::Metrics, false, false),
        (Kind::Viewer, false, false),
        (Kind::Signal, false, false),
        (Kind::Submitter, true, false),
        (Kind::Operator, true, true),
    ] {
        let somebody = caller(kind, "x");
        for (test, may) in [(endless(), plain), (with_plugin(), plugin)] {
            let what = format!("{kind}, plugin: {}", test.plugin.is_some());
            let before = (
                queue.list().len(),
                std::fs::read_dir(dir.path()).unwrap().count(),
            );
            match queue.enqueue(test, &somebody) {
                Ok(id) => {
                    assert!(may, "{what}");
                    let owner = queue.get_info(&id).unwrap().submitted_by;
                    assert_eq!(owner.as_ref(), Some(somebody.who()));
                }
                Err(EnqueueError::NotAllowed(refused)) => {
                    assert!(!may, "{what}");
                    assert_eq!(refused.status, 403);
                    assert!(
                        refused.error.contains("operator, and yours is"),
                        "{refused:?}"
                    );
                    let after = std::fs::read_dir(dir.path()).unwrap().count();
                    assert_eq!((queue.list().len(), after), before, "{what}");
                }
                Err(e) => panic!("{what}: {e}"),
            }
        }
    }
}

#[tokio::test]
async fn a_change_needs_the_owner_or_an_operator() {
    let test = async {
        let dir = tempfile::tempdir().unwrap();
        let queue = open(dir.path());
        let ann = caller(Kind::Submitter, "ann");
        let [running, waiting] = [(); 2].map(|()| queue.enqueue(endless(), &ann).unwrap());
        let (agent, _listener) = silent_agent();
        run(&queue, &agent);
        until(&queue, &running, |s| s == TestStatus::Running).await;

        let refused = |answer: Result<(), NotSent>| match answer {
            Err(NotSent::Refused(refused)) => refused.error,
            other => panic!("{other:?}"),
        };
        async fn update(queue: &TestQueue, id: &TestId, by: &Caller) -> Result<(), NotSent> {
            let answer = queue.send_controller_update(id, "x".into(), json!({}), by);
            answer.await.map(|_| ())
        }
        for id in [&running, &waiting] {
            let before = json!(queue.get_info(id));
            let (any, own) = ("change and stop all tests", "change and stop own tests");
            for (kind, name, needed) in [
                (Kind::Submitter, "bob", any),
                // The name alone is not enough.
                (Kind::Viewer, "ann", own),
                (Kind::Signal, "ann", own),
                (Kind::Metrics, "ann", own),
            ] {
                let other = caller(kind, name);
                let answers = [
                    refused(queue.send_hold(id, 5.0, &other)),
                    refused(queue.send_release(id, &other).map(drop)),
                    refused(update(&queue, id, &other).await),
                    queue.cancel(id, &other).unwrap_err().error,
                ];
                for error in answers {
                    let start = format!("ann has submitted this test: to {needed}");
                    assert!(error.starts_with(&start), "{error}");
                    assert!(error.contains(&format!("yours is of kind {kind} ({name})")));
                }
            }
            // This is only for tests without an owner, and asks nobody.
            assert_eq!(queue.cancel_own(id), CancelResult::NotFound);
            assert_eq!(json!(queue.get_info(id)), before);
        }

        // Ann has got a new certificate since then.
        let owner = caller(Kind::Submitter, "ann");
        assert_ne!(owner.who(), ann.who());
        for by in [&owner, &caller(Kind::Operator, "olga")] {
            assert_eq!(queue.send_hold(&running, 5.0, by), Ok(()));
            assert_eq!(queue.send_release(&running, by), Ok(true));
            assert_eq!(update(&queue, &running, by).await, Ok(()));
            assert_eq!(queue.send_hold(&waiting, 5.0, by), Err(NotSent::NotRunning));
        }
        assert_eq!(queue.cancel(&waiting, &owner), Ok(CancelResult::Cancelled));
        let stopped_by = queue.get_info(&waiting).unwrap().stopped_by;
        assert_eq!(stopped_by.as_ref(), Some(owner.who()));
        assert_eq!(queue.cancel(&running, &owner), Ok(CancelResult::Stopping));
    };
    LocalSet::new().run_until(test).await;
}

/// Whoever watches the target does not know whose test that is.
#[tokio::test]
async fn a_signal_is_for_any_test_but_not_from_anybody() {
    let test = async {
        let dir = tempfile::tempdir().unwrap();
        let queue = open(dir.path());
        let ann = caller(Kind::Submitter, "ann");
        let id = queue.enqueue(endless(), &ann).unwrap();
        let (agent, _listener) = silent_agent();
        run(&queue, &agent);
        until(&queue, &id, |s| s == TestStatus::Running).await;
        let push = |by: &Caller| queue.send_signal(&id, signal("load"), 1.0, by);
        for kind in [Kind::Signal, Kind::Operator] {
            assert_eq!(push(&caller(kind, "monitoring")), Ok(()));
        }
        for by in [ann, caller(Kind::Viewer, "v"), caller(Kind::Metrics, "m")] {
            assert!(matches!(push(&by), Err(NotSent::Refused(_))));
        }
    };
    LocalSet::new().run_until(test).await;
}

/// What the leader still knows after a restart.
#[tokio::test]
async fn a_test_remembers_who_has_done_what() {
    let test = async {
        let dir = tempfile::tempdir().unwrap();
        let queue = open(dir.path());
        let ann = caller(Kind::Submitter, "ann");
        let olga = caller(Kind::Operator, "olga");
        let program = caller(Kind::Signal, "monitoring");
        let id = queue.enqueue(endless(), &ann).unwrap();
        run(&queue, &agent());
        until(&queue, &id, |s| s == TestStatus::Running).await;

        queue.send_hold(&id, 5.0, &ann).unwrap();
        for value in 0..500 {
            // It never stops.
            queue
                .send_signal(&id, signal("load"), value.into(), &program)
                .unwrap();
        }
        queue
            .send_signal(&id, signal("memory"), 1.0, &program)
            .unwrap();
        queue.send_release(&id, &olga).unwrap();
        for by in [&olga, &ann] {
            assert_eq!(queue.cancel(&id, by), Ok(CancelResult::Stopping));
        }
        until(&queue, &id, TestStatus::is_final).await;

        let info = queue.get_info(&id).unwrap();
        assert_eq!(info.status, TestStatus::Cancelled, "{:?}", info.error);
        assert_eq!(info.submitted_by.as_ref(), Some(ann.who()));
        assert_eq!(info.stopped_by.as_ref(), Some(olga.who()));
        let changes = info.changes.iter().map(|c| (&c.by, c.what.as_str()));
        let changes: Vec<_> = changes.collect();
        let expected = [
            (ann.who(), "hold at 5 requests/s"),
            (program.who(), "signal load"),
            (program.who(), "signal memory"),
            (olga.who(), "release"),
        ];
        assert_eq!(changes, expected);
        assert_eq!(json!(open(dir.path()).get_info(&id)), json!(info));
    };
    LocalSet::new().run_until(test).await;
}

/// A leader keeps only so many tests.
#[test]
fn nobody_loses_a_result_to_the_many_tests_of_somebody_else() {
    let dir = tempfile::tempdir().unwrap();
    let open = || TestQueue::new(ResultStore::open(dir.path(), 5).unwrap());
    let queue = open();
    let cancelled = |by: &Caller| {
        let id = queue.enqueue(endless(), by).unwrap();
        assert_eq!(queue.cancel(&id, by), Ok(CancelResult::Cancelled));
        id
    };
    let of_olga = cancelled(&caller(Kind::Operator, "olga"));
    let ci = caller(Kind::Submitter, "ci");
    let of_ci: Vec<_> = (0..20).map(|_| cancelled(&ci)).collect();
    let expected = [&[of_olga], &of_ci[16..]].concat();
    for queue in [&queue, &open()] {
        let left: Vec<_> = queue.list().into_iter().map(|info| info.id).collect();
        assert_eq!(left, expected);
    }
}

/// Neither its file nor the answers grow for as long as it runs.
#[tokio::test]
async fn a_test_remembers_only_so_many_changes() {
    let test = async {
        let dir = tempfile::tempdir().unwrap();
        let queue = open(dir.path());
        let ann = caller(Kind::Submitter, "ann");
        let id = queue.enqueue(endless(), &ann).unwrap();
        let (agent, _listener) = silent_agent();
        run(&queue, &agent);
        until(&queue, &id, |s| s == TestStatus::Running).await;
        let program = caller(Kind::Signal, "s");
        let push = |name: &str| queue.send_signal(&id, signal(name), 1.0, &program);
        let changes = || {
            let info = queue.get_info(&id).unwrap();
            let last = info.changes.last().unwrap();
            let last = format!("{}: {}", last.by.name, last.what);
            (info.changes.len(), info.changes_left_out, last)
        };
        for rps in 1..=5 {
            queue.send_hold(&id, rps.into(), &ann).unwrap();
        }
        // Of a program with that many, only some are kept, so that people are seen.
        for i in 0..100 {
            push(&format!("load{i}")).unwrap();
        }
        let refused = push("load100").unwrap_err();
        let NotSent::Refused(refused) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!(refused.status.as_u16(), 429);
        assert_eq!(changes(), (25, 80, "s: signal load19".into()));
        push("load0").unwrap();
        let olga = caller(Kind::Operator, "olga");
        queue.send_hold(&id, 1.0, &olga).unwrap();
        assert_eq!(changes(), (26, 80, "olga: hold at 1 requests/s".into()));
        for rps in 6..=130 {
            queue.send_hold(&id, rps.into(), &ann).unwrap();
        }
        assert_eq!(changes(), (100, 131, "ann: hold at 79 requests/s".into()));
        for name in ["load0", "load99"] {
            push(name).unwrap();
        }
        assert_eq!(changes().1, 132);
        let another = queue.enqueue(endless(), &ann).unwrap();
        queue.cancel(&id, &ann).unwrap();
        until(&queue, &another, |s| s == TestStatus::Running).await;
        let long = "x".repeat(SignalName::MAX_BYTES);
        queue
            .send_signal(&another, signal(&long), 1.0, &program)
            .unwrap();
        let what = queue.get_info(&another).unwrap().changes.remove(0).what;
        assert_eq!(what.len(), 200);
    };
    LocalSet::new().run_until(test).await;
}

/// They come from releases that did not know who their clients were.
#[test]
fn a_test_without_an_owner_is_for_operators() {
    let dir = tempfile::tempdir().unwrap();
    let id = |n: u32| TestId(format!("t-20250102-030405-000{n}"));
    let source = "error('correct-horse')";
    for (n, status, plugin) in [
        (1, "completed", json!(null)),
        (
            2,
            "failed",
            json!({ "plugin_type": "Lua", "source": source.as_bytes() }),
        ),
        (3, "queued", json!(null)),
    ] {
        let entry = json!({
            "info": {
                "id": id(n),
                "status": status,
                "created_at": "2025-01-02T03:04:05Z",
                "started_at": null,
                "completed_at": null,
                "config_summary": "Static 1 RPS, 300s, 1 target(s)",
            },
            "spec": {
                "targets": ["http://127.0.0.1:1/"],
                "duration": "300s",
                "rate": { "type": "Static", "rps": 1.0 },
                "plugin": plugin,
            },
            "result": null,
        });
        let file = dir.path().join(format!("{}.json", id(n)));
        std::fs::write(file, entry.to_string()).unwrap();
    }
    let queue = open(dir.path());
    assert_eq!(queue.list().len(), 3);
    // What `sha256sum` says about the source.
    let hash = "087f9bd1d4c716dd0ed37fe820739406c1acbef307c78b09e699b182b4a79abd";
    for (n, plugin) in [(1, None), (2, Some(hash)), (3, None)] {
        let info = queue.get_info(&id(n)).unwrap();
        assert_eq!((info.submitted_by.as_ref(), info.changes.len()), (None, 0));
        assert_eq!(info.plugin_sha256.as_deref(), plugin);
        for (kind, may) in [(Kind::Submitter, false), (Kind::Operator, true)] {
            let somebody = caller(kind, "x");
            let needed = info.needs(somebody.who());
            assert_eq!(needed, Permission::ControlAnyTest);
            assert_eq!(somebody.may(needed), may);
        }
    }
    let error = queue.cancel(&id(3), &caller(Kind::Submitter, "x"));
    let error = error.unwrap_err().error;
    assert!(
        error.starts_with("this test belongs to nobody: to change and stop all tests"),
        "{error}"
    );
    let cancelled = queue.cancel(&id(3), &caller(Kind::Operator, "x"));
    assert_eq!(cancelled, Ok(CancelResult::Cancelled));
}

/// Once there is a list of users, a name can be free again and belong to somebody else.
#[test]
fn the_id_of_a_user_says_whose_test_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let ann = |user: Option<&str>| {
        let ann = caller(Kind::Submitter, "ann");
        match user {
            Some(id) => ann.of_user(id),
            None => ann,
        }
    };
    for owner in [None, Some("1"), Some("2")] {
        let id = open(dir.path()).enqueue(endless(), &ann(owner)).unwrap();
        // The same after a restart.
        let queue = open(dir.path());
        for other in [None, Some("1"), Some("2")] {
            let other = ann(other);
            let is_owner = other.who().user.as_deref() == owner;
            let needed = queue.get_info(&id).unwrap().needs(other.who());
            assert_eq!(needed == Permission::ControlOwnTests, is_owner);
            if !is_owner {
                let error = queue.cancel(&id, &other).unwrap_err().error;
                let start = "an earlier user called ann has submitted this test: to change and \
                             stop all tests";
                assert!(error.starts_with(start), "{error}");
            }
        }
        assert_eq!(queue.cancel(&id, &ann(owner)), Ok(CancelResult::Cancelled));
    }
}

#[test]
fn a_restarted_leader_knows_whose_tests_are_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let id = open(dir.path())
        .enqueue(endless(), &caller(Kind::Submitter, "ann"))
        .unwrap();
    let queue = open(dir.path());
    assert!(queue.cancel(&id, &caller(Kind::Submitter, "bob")).is_err());
    let cancelled = queue.cancel(&id, &caller(Kind::Submitter, "ann"));
    assert_eq!(cancelled, Ok(CancelResult::Cancelled));
}

/// Somebody who uses the API.
struct Client {
    http: reqwest::Client,
    who: Who,
}

impl Client {
    fn new(kind: Kind, name: &str) -> Self {
        let (tls, caller) = machine().somebody(Port::LeaderServer, kind, name);
        let http = reqwest::Client::builder()
            .use_preconfigured_tls((*tls.config()).clone())
            .no_proxy();
        Self {
            http: http.build().unwrap(),
            who: caller.who().clone(),
        }
    }

    async fn ask(&self, addr: &str, method: &str, path: &str, body: Value) -> (u16, String) {
        let url = format!("https://{addr}{path}");
        let request = self.http.request(method.parse().unwrap(), url);
        let request = match body.is_null() {
            true => request,
            false => request.json(&body),
        };
        let answer = request.send().await.unwrap();
        (answer.status().as_u16(), answer.text().await.unwrap())
    }

    async fn submit(&self, addr: &str, spec: Value) -> TestId {
        let (status, answer) = self.ask(addr, "POST", "/tests", spec).await;
        assert_eq!(status, 200, "{answer}");
        let answer: Value = json::read(&answer).unwrap();
        serde_json::from_value(answer["test"]["id"].clone()).unwrap()
    }
}

/// The API of a leader until the test ends.
fn serve(queue: &TestQueue, audit: Audit) -> String {
    serve_with(queue, audit, machine().server(Kind::Server))
}

fn serve_with(queue: &TestQueue, audit: Audit, tls: Arc<dyn ServerTls>) -> String {
    let access = Access {
        tls,
        allowed_hosts: Vec::new(),
    };
    let mut service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
    service.set_audit(audit);
    let addr = service.local_addr().unwrap().to_string();
    let state = Arc::new(LeaderApiState {
        queue: queue.clone(),
        leader_metrics: LeaderMetricsState::new(machine().client(Kind::Leader, Kind::Agent)),
    });
    spawn_local(async move { leader_api::serve(service, state).await });
    addr
}

/// Whatever is asked for: the routes are those that there are.
#[tokio::test]
async fn only_the_owner_and_operators_see_what_a_test_sends() {
    let test = async {
        let dir = tempfile::tempdir().unwrap();
        let queue = open(dir.path());
        run(&queue, &agent());
        let addr = serve(&queue, Audit::default());

        let [ann, bob] = ["ann", "bob"].map(|name| Client::new(Kind::Submitter, name));
        let viewer = Client::new(Kind::Viewer, "ann");
        let operator = Client::new(Kind::Operator, "olga");
        let target = recording::http_with_headers();
        let plain = json!({
            // Nobody listens at the second one.
            "targets": [
                format!("http://{}/page?key=word-in-url", target.addr),
                "http://127.0.0.1:1/",
            ],
            "protocol": {
                "type": "Http",
                "method": "POST",
                "headers": [["x-key", "word-in-header"]],
                "body": "word-in-body",
            },
            "duration": "300s",
            "cores": 1,
            "rate": { "type": "Static", "rps": 20 },
        });
        let running = ann.submit(&addr, plain).await;
        let numbers = format!("/tests/{running}/metrics");
        let scripted = TestConfig {
            // Lua quotes what it does not understand.
            plugin: lua("x = 'word-in-plugin' y word_in_error"),
            ..endless()
        };
        let failing = operator.submit(&addr, json!(&scripted)).await;
        let waits = async {
            while target.requests().is_empty() {
                sleep(Duration::from_millis(20)).await;
            }
            // The message of an error may quote the target.
            loop {
                let (_, live) = ann.ask(&addr, "GET", &numbers, json!(null)).await;
                if live.contains(REFUSED) {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
        };
        timeout(Duration::from_secs(60), waits).await.unwrap();
        let sent = String::from_utf8(target.requests().remove(0)).unwrap();

        let of_ann = ["word-in-url", "word-in-header", "word-in-body"];
        for word in of_ann {
            assert!(sent.contains(word), "{sent}");
        }
        // As it is stored, and as Lua quotes it.
        let source = json!(scripted.plugin)["source"].to_string();
        let of_operator = [source.trim_matches('"'), "word_in_error"];
        let routes = leader_api::route_list().into_iter();
        let reads: Vec<_> = routes.filter(|r| r.method == "GET").collect();
        assert!(reads.len() > 5);
        // While a test runs, and when all have ended.
        for is_running in [true, false] {
            if !is_running {
                queue
                    .cancel(&running, &caller(Kind::Operator, "olga"))
                    .unwrap();
                until(&queue, &running, TestStatus::is_final).await;
                until(&queue, &failing, TestStatus::is_final).await;
                let error = queue.get_info(&failing).unwrap().error.unwrap();
                assert!(error.contains("word_in_error"), "{error}");
            }
            for (client, who, sees_running, sees_failing) in [
                (&viewer, "a viewer", false, false),
                (&bob, "another submitter", false, false),
                (&ann, "the owner", true, false),
                (&operator, "an operator", true, true),
            ] {
                let mut answers = String::new();
                for route in &reads {
                    for id in [&running, &failing] {
                        let path = route.path.replace("{id}", &id.0);
                        let (status, answer) = client.ask(&addr, "GET", &path, json!(null)).await;
                        assert!(matches!(status, 200 | 404 | 409), "{path}: {status}");
                        answers += &answer;
                    }
                }
                for word in of_ann {
                    assert_eq!(answers.contains(word), sees_running, "{who}: {word}");
                }
                let messages = answers.matches(REFUSED).count();
                let expected = match (sees_running, is_running) {
                    (false, _) => 0..=0,
                    // Of the running test and its numbers by themselves.
                    (true, true) => 2..=2,
                    // Now also in its result: of all and of the agent.
                    (true, false) => 2..=4,
                };
                assert!(expected.contains(&messages), "{who}: {messages}");
                let [plugin, error] = of_operator.map(|word| answers.contains(word));
                assert_eq!(plugin, sees_failing, "{who}");
                // It is only known when the test has failed.
                assert_eq!(error, sees_failing && !is_running, "{who}");
                // What there is can be known, and who has done it.
                for word in ["x-key", "/page?", "ann", "olga"] {
                    assert!(answers.contains(word), "{who}: {word}");
                }
            }
        }
    };
    LocalSet::new().run_until(test).await;
}

/// Whoever may look at a test can watch it as well, but does not learn more that way.
#[tokio::test]
async fn whoever_watches_a_test_sees_only_what_they_may() {
    let test = async {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(Log::new(100));
        let queue = open(dir.path()).for_watchers(log.clone());
        run(&queue, &agent());
        let addr = serve(&queue, Audit::default());
        let clients = [
            ("a viewer", Client::new(Kind::Viewer, "ann")),
            ("another submitter", Client::new(Kind::Submitter, "bob")),
            ("a submitter", Client::new(Kind::Submitter, "ann")),
            ("an operator", Client::new(Kind::Operator, "olga")),
        ];
        let [.., (_, ann), (_, olga)] = &clients;
        let look = async |client: &Client, id: &TestId| {
            let path = format!("/tests/{id}/live?lines_after=0");
            let (status, answer) = client.ask(&addr, "GET", &path, json!(null)).await;
            assert_eq!(status, 200, "{answer}");
            serde_json::from_str::<Answer>(&answer).unwrap()
        };

        let id = ann.submit(&addr, json!(endless())).await;
        until(&queue, &id, |s| s == TestStatus::Running).await;
        let hold = json!({ "rps": 5 });
        ann.ask(&addr, "PUT", &format!("/tests/{id}/hold"), hold)
            .await;
        assert_eq!(queue.get_info(&id).unwrap().changes.len(), 1);
        log.write(Level::Info, None, "about the test".into());
        log.write(Level::Debug, None, "word-in-request".into());
        for ((who, client), may_change) in clients.iter().zip([false, false, true, true]) {
            let answer = look(client, &id).await;
            assert_eq!(answer.may_change, may_change, "{who}");
            let texts: Vec<_> = answer.news.lines.iter().map(|l| l.text.as_str()).collect();
            assert_eq!(texts.len(), 2, "{who}: {texts:?}");
            assert_eq!(texts[0], "about the test", "{who}");
            assert_eq!(
                texts[1] == "word-in-request",
                may_change,
                "{who}: {texts:?}"
            );
            // They would come again with every answer.
            assert!(answer.info.changes.is_empty(), "{who}");
        }
        queue.cancel(&id, &caller(Kind::Operator, "olga")).unwrap();
        until(&queue, &id, TestStatus::is_final).await;

        // Lua quotes what it does not understand, and the agent says that.
        let scripted = TestConfig {
            plugin: lua("x = 'word-in-plugin' y word_in_error"),
            ..endless()
        };
        let id = olga.submit(&addr, json!(scripted)).await;
        until(&queue, &id, TestStatus::is_final).await;
        log.write(Level::Error, None, "printed by the plugin".into());
        for ((who, client), may_change) in clients.iter().zip([false, false, false, true]) {
            let answer = look(client, &id).await;
            assert_eq!(answer.may_change, may_change, "{who}");
            let line = &answer.news.lines[0].text;
            assert_eq!(line == "printed by the plugin", may_change, "{who}: {line}");
            let end = answer.news.snapshots.last().unwrap();
            for error in [&answer.info.error, &end.nodes[0].error] {
                let error = error.as_ref().unwrap();
                assert_eq!(
                    error.contains("word_in_error"),
                    may_change,
                    "{who}: {error}"
                );
                assert_eq!(error.contains("[hidden"), !may_change, "{who}: {error}");
            }
        }
    };
    LocalSet::new().run_until(test).await;
}

/// `watch` offers to change a test to those who can do that, and to nobody else.
#[tokio::test]
async fn whoever_watches_a_test_knows_whether_they_may_change_it() {
    let test = async {
        let dir = tempfile::tempdir().unwrap();
        let queue = open(dir.path()).for_watchers(Arc::new(Log::new(100)));
        run(&queue, &agent());
        let addr = serve(&queue, Audit::default());
        let ann = caller(Kind::Submitter, "ann");
        let earlier = caller(Kind::Submitter, "ann").of_user("somebody else");
        for (owner, is_of_ann) in [(&ann, true), (&earlier, false)] {
            for (kind, name, may_change) in [
                (Kind::Viewer, "ann", false),
                (Kind::Submitter, "bob", false),
                (Kind::Submitter, "ann", is_of_ann),
                (Kind::Operator, "olga", true),
            ] {
                let id = queue.enqueue(endless(), owner).unwrap();
                until(&queue, &id, |s| s == TestStatus::Running).await;
                let client = Client::new(kind, name);
                let ask = async |method: &str, path: &str, body: Value| {
                    let path = format!("/tests/{id}{path}");
                    client.ask(&addr, method, &path, body).await
                };
                let (status, answer) = ask("GET", "/live", json!(null)).await;
                assert_eq!(status, 200, "{answer}");
                let answer: Answer = serde_json::from_value(json::read(&answer).unwrap()).unwrap();
                assert_eq!(answer.may_change, may_change, "{kind} {name}");
                let expected = if may_change { 200 } else { 403 };
                for (method, path, body) in [
                    ("PUT", "/hold", json!({ "rps": 5 })),
                    ("DELETE", "/hold", json!(null)),
                    ("DELETE", "", json!(null)),
                ] {
                    let (status, answer) = ask(method, path, body).await;
                    assert_eq!(status, expected, "{kind} {name} {method} {path}: {answer}");
                }
                if !may_change {
                    queue.cancel(&id, owner).unwrap();
                }
                until(&queue, &id, TestStatus::is_final).await;
            }
        }
    };
    LocalSet::new().run_until(test).await;
}

/// An agent can quote the plugin in what it says about its part of the test.
#[tokio::test]
async fn an_error_in_a_result_is_only_for_whoever_sees_the_plugin() {
    let test = async {
        let dir = tempfile::tempdir().unwrap();
        let queue = open(dir.path());
        run(&queue, &agent());
        let test = TestConfig {
            plugin: lua("function generate(ctx) return { url = 'http://127.0.0.1:1/' } end"),
            duration: Duration::from_secs(1),
            ..endless()
        };
        let olga = caller(Kind::Operator, "olga");
        let id = queue.enqueue(test, &olga).unwrap();
        until(&queue, &id, TestStatus::is_final).await;
        let file = dir.path().join(format!("{id}.json"));
        let mut entry: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let error = &mut entry["result"]["agents"][0]["error"];
        assert_eq!(*error, json!(null));
        *error = json!("word-in-plugin");
        // The error of all repeats that of each agent.
        entry["result"]["error"] = json!("1 of 1 agents failed: other-word");
        std::fs::write(&file, entry.to_string()).unwrap();

        let addr = serve(&open(dir.path()), Audit::default());
        let path = format!("/tests/{id}/result");
        for (kind, sees_it) in [
            (Kind::Viewer, false),
            (Kind::Submitter, false),
            (Kind::Operator, true),
        ] {
            let client = Client::new(kind, "x");
            let (status, answer) = client.ask(&addr, "GET", &path, json!(null)).await;
            assert_eq!(status, 200, "{answer}");
            for word in ["word-in-plugin", "other-word"] {
                assert_eq!(answer.contains(word), sees_it, "{kind}: {word}");
            }
            // That there was one can be known.
            assert_eq!(answer.contains(HIDDEN), !sees_it, "{kind}: {answer}");
        }
    };
    LocalSet::new().run_until(test).await;
}

/// Whoever submits it can have begun with that before.
#[tokio::test]
async fn no_test_comes_from_a_certificate_that_has_been_revoked() {
    let test = async {
        let dir = tempfile::tempdir().unwrap();
        let queue = open(&dir.path().join("results"));
        let machine = machine();
        let tls = machine.server(Kind::Server);
        let audit = Audit::to(dir.path().join("audit")).unwrap();
        let addr = serve_with(&queue, audit, tls.clone());
        let ann = machine.somebody(Port::LeaderServer, Kind::Submitter, "ann");
        let (files, revoked) = (ann.0, ann.1.who().serial.clone());
        let submit = move || {
            let mut stream = testing::connect(&addr, &*files, Duration::from_secs(20));
            let body = json!(endless()).to_string();
            testing::begin(&mut stream, "POST /tests", body.len());
            (stream, body)
        };
        // The leader runs on this thread.
        let begun = spawn_blocking(move || [(); 2].map(|()| submit()));
        let [good, bad] = begun.await.unwrap();
        let send = |(mut stream, body): (_, String)| {
            let answer = spawn_blocking(move || testing::ask(&mut stream, &body));
            async { answer.await.unwrap() }
        };
        let answer = send(good).await;
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");

        let ca = machine.dir().ca().unwrap();
        machine
            .dir()
            .revoke(&ca, &[revoked], machine.now())
            .unwrap();
        tls.refresh();
        let answer = send(bad).await;
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        assert!(answer.contains("has been revoked"), "{answer}");
        assert_eq!(queue.list().len(), 1);
    };
    LocalSet::new().run_until(test).await;
}

/// How many tests are stored in this directory.
fn stored_in(dir: &Path) -> usize {
    let files = std::fs::read_dir(dir).unwrap();
    let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
    names.filter(|name| name.starts_with("t-")).count()
}

/// The access to a daemon from whose list of users somebody is removed while they submit a test.
struct Changed {
    files: Arc<ServerFiles>,
    /// Just before the look at the list with this number.
    before_look: usize,
    looks: AtomicUsize,
    is_removed: AtomicBool,
    queue: TestQueue,
    results: PathBuf,
}

impl ServerTls for Changed {
    fn kind(&self) -> Kind {
        self.files.kind()
    }

    fn config(&self) -> Arc<rustls::ServerConfig> {
        self.files.config()
    }

    fn needs_restart(&self) -> bool {
        false
    }

    fn check(&self, _: &[CertificateDer<'static>]) -> Result<(), Refused> {
        match self.is_removed.load(Ordering::Relaxed) {
            true => Err(Refused::forbidden("ann was removed")),
            false => Ok(()),
        }
    }

    fn look(&self) -> Pin<Box<dyn Future<Output = Result<(), Refused>> + Send + '_>> {
        Box::pin(async {
            let look = self.looks.fetch_add(1, Ordering::Relaxed) + 1;
            // From the second look on, whoever removes somebody finds the test in its file. It
            // is nowhere else, so nothing can happen to it yet.
            assert_eq!(unfinished(&self.results).unwrap().len(), look - 1);
            assert!(self.queue.list().is_empty());
            // Nor would the next leader run it if this one was killed now.
            let copy = tempfile::tempdir().unwrap();
            for file in std::fs::read_dir(&self.results).unwrap() {
                let file = file.unwrap();
                std::fs::copy(file.path(), copy.path().join(file.file_name())).unwrap();
            }
            assert!(open(copy.path()).list().is_empty());
            if look == self.before_look {
                self.is_removed.store(true, Ordering::Relaxed);
            }
            Ok(())
        })
    }

    fn user(&self, _: &CertificateDer<'static>) -> Option<String> {
        None
    }

    fn until(&self) -> SystemTime {
        self.files.until()
    }
}

/// Each test of somebody who is removed was there before that, or never runs. So whoever has
/// removed them and looks then finds all.
#[tokio::test]
async fn no_test_appears_after_its_owner_was_removed() {
    for (before_look, status) in [(1, 403), (2, 403), (3, 200)] {
        let test = async {
            let dir = tempfile::tempdir().unwrap();
            let results = dir.path().join("results");
            let queue = open(&results);
            let log = dir.path().join("audit");
            let tls = Arc::new(Changed {
                files: machine().server(Kind::Server),
                before_look,
                looks: AtomicUsize::new(0),
                is_removed: AtomicBool::new(false),
                queue: queue.clone(),
                results: results.clone(),
            });
            let addr = serve_with(&queue, Audit::to(log.clone()).unwrap(), tls);
            let ann = Client::new(Kind::Submitter, "ann");
            let (answer, text) = ann.ask(&addr, "POST", "/tests", json!(endless())).await;
            assert_eq!(answer, status, "{before_look}: {text}");
            let is_there = usize::from(status == 200);
            assert_eq!(text.contains("ann was removed"), is_there == 0, "{text}");
            assert_eq!(queue.list().len(), is_there);
            assert_eq!(stored_in(&results), is_there);
            // Nor does the next leader find it.
            assert_eq!(open(&results).list().len(), is_there);
            let log = std::fs::read_to_string(log).unwrap();
            let line: Value = serde_json::from_str(&log).unwrap();
            assert_eq!(line["status"], status, "{line}");
            assert_eq!(line["test"].is_string(), is_there == 1, "{line}");
        };
        LocalSet::new().run_until(test).await;
    }
}

/// They run in the order in which they were stored, whichever is the first one there.
#[tokio::test]
async fn stored_tests_are_not_in_the_queue_yet() {
    let test = async {
        let dir = tempfile::tempdir().unwrap();
        let queue = open(dir.path());
        let ann = caller(Kind::Submitter, "ann");
        let [first, second, third] = [(); 3].map(|()| queue.store_new(endless(), &ann).unwrap());
        assert_eq!((stored_in(dir.path()), queue.list().len()), (3, 0));
        drop(second);
        assert_eq!((stored_in(dir.path()), queue.list().len()), (2, 0));
        let third = third.enqueue().unwrap();
        let first = first.enqueue().unwrap();
        assert_eq!((stored_in(dir.path()), queue.list().len()), (2, 2));
        let (agent, _listener) = silent_agent();
        run(&queue, &agent);
        until(&queue, &first, |s| s == TestStatus::Running).await;
        assert_eq!(queue.get_info(&third).unwrap().status, TestStatus::Queued);
    };
    LocalSet::new().run_until(test).await;
}

/// Whatever somebody has sent before, and however he has written it.
#[tokio::test]
async fn nobody_can_hide_a_change_from_the_audit_log() {
    /// The same with every character escaped for which there is a bit in `which`.
    fn escaped(id: &TestId, which: usize) -> String {
        let escape = |(i, c): (usize, char)| match which >> i & 1 {
            1 => format!("%{:02X}", c as u32),
            _ => c.to_string(),
        };
        id.0.chars().enumerate().map(escape).collect()
    }
    let test = async {
        let dir = tempfile::tempdir().unwrap();
        let queue = open(&dir.path().join("results"));
        let log = dir.path().join("audit");
        let addr = serve(&queue, Audit::to(log.clone()).unwrap());
        run(&queue, &agent());
        let lines = || -> Vec<Value> {
            let text = std::fs::read_to_string(&log).unwrap();
            let lines = text.lines().map(serde_json::from_str);
            lines.map(Result::unwrap).collect()
        };
        let [ann, olga] = [(Kind::Submitter, "ann"), (Kind::Operator, "olga")]
            .map(|(kind, name)| Client::new(kind, name));
        let running = ann.submit(&addr, json!(endless())).await;
        let waiting = ann.submit(&addr, json!(endless())).await;
        until(&queue, &running, |s| s == TestStatus::Running).await;
        let mut routes = leader_api::route_list();
        routes.retain(|route| route.method != "GET");

        // More different ones of each kind than there can be lines, none of which changes
        // anything.
        let nobody = TestId("t-00000000-000000-0000".into());
        for i in 0..Service::MAX_CHANGES + 100 {
            let path = format!("/tests/{}/hold", escaped(&running, i));
            let (status, answer) = olga.ask(&addr, "DELETE", &path, json!(null)).await;
            assert_eq!(status, 200, "{answer}");
            if i > Audit::DIFFERENT + 10 {
                continue;
            }
            for route in &routes {
                let path = route.path.replace("{id}", &escaped(&nobody, i));
                let (status, answer) = olga
                    .ask(&addr, route.method.as_str(), &path, json!({}))
                    .await;
                assert!((400..500).contains(&status), "{route:?}: {status} {answer}");
            }
            let path = format!("/tests/{}/signal", escaped(&running, i));
            let signal = json!({ "name": "load", "value": 1 });
            assert_eq!(olga.ask(&addr, "PUT", &path, signal).await.0, 200);
        }

        let ends = lines()
            .into_iter()
            .filter(|line| line["method"] == "DELETE");
        assert_eq!(ends.collect::<Vec<_>>(), Vec::<Value>::new());

        routes.retain(|route| route.permission != Permission::PushSignal);
        assert!(routes.len() > 5, "{routes:?}");
        for (i, route) in routes.iter().enumerate() {
            let method = route.method.as_str();
            let request = format!("{method} {}", route.path);
            let rate = json!({ "rps": 5 });
            let (test, body) = match request.as_str() {
                "POST /tests" => (None, json!(endless())),
                "DELETE /tests/{id}" => (Some(&waiting), json!(null)),
                "PUT /tests/{id}/rate" | "PUT /tests/{id}/hold" => (Some(&running), rate),
                "PUT /tests/{id}/controller" => {
                    (Some(&running), json!({ "action": "set_rate", "rps": 5 }))
                }
                "DELETE /tests/{id}/hold" => {
                    let path = format!("/tests/{running}/hold");
                    assert_eq!(olga.ask(&addr, "PUT", &path, rate).await.0, 200);
                    (Some(&running), json!(null))
                }
                _ => panic!("what does {request} change?"),
            };
            // Like one of those before.
            let id = test.map_or(String::new(), |id| escaped(id, i));
            let path = route.path.replace("{id}", &id);
            let before = lines().len();
            let (status, answer) = olga.ask(&addr, method, &path, body).await;
            assert_eq!(status, 200, "{request}: {answer}");
            let lines = lines();
            let [line] = &lines[before..] else {
                panic!("{request} has {} lines", lines.len() - before);
            };
            let answer: Value = serde_json::from_str(&answer).unwrap();
            let test = test.map_or(answer["test"]["id"].clone(), |id| json!(id));
            let expected = json!([olga.who.name, olga.who.serial, method, path, test, 200, 0]);
            let names = [
                "name", "serial", "method", "path", "test", "status", "left_out",
            ];
            assert_eq!(json!(names.map(|name| &line[name])), expected);
            assert!(line["time"].is_string(), "{line}");
        }
        // The running test, twice. After that, nothing is left to be ended.
        let before = lines().len();
        for path in ["?now=false", "?now=true", "?now=true"] {
            let path = format!("/tests/{running}{path}");
            let (status, _) = olga.ask(&addr, "DELETE", &path, json!(null)).await;
            assert!(status == 200 || status == 409, "{status}");
        }
        let ended = &lines()[before..];
        assert!((1..=2).contains(&ended.len()), "{ended:?}");
        assert!(ended.iter().all(|line| line["test"] == json!(running)));
    };
    LocalSet::new().run_until(test).await;
}

/// With the name of whoever makes it and the number of their certificate.
#[tokio::test]
async fn each_change_is_in_the_audit_log_once() {
    let test = async {
        let dir = tempfile::tempdir().unwrap();
        let queue = open(&dir.path().join("results"));
        let log = dir.path().join("audit");
        let addr = serve(&queue, Audit::to(log.clone()).unwrap());
        let (agent, _listener) = silent_agent();
        run(&queue, &agent);

        let ann = Client::new(Kind::Submitter, "ann");
        let bob = Client::new(Kind::Submitter, "bob");
        let olga = Client::new(Kind::Operator, "olga");
        let program = Client::new(Kind::Signal, "monitoring");
        let viewer = Client::new(Kind::Viewer, "v");
        let id = ann.submit(&addr, json!(endless())).await;
        until(&queue, &id, |s| s == TestStatus::Running).await;
        let of_test = |what: &str| format!("/tests/{id}{what}");
        let own = "control_own_tests";
        let any = "control_any_test";
        let mut expected = vec![(&ann, "submit_test", "POST", "/tests".to_string(), 200)];
        let rate = json!({ "rps": 5 });
        let update = json!({ "action": "x" });
        let signal = json!({ "name": "load", "value": 1 });
        for (client, method, path, body, status, permission) in [
            (&ann, "PUT", of_test("/hold"), rate.clone(), 200, Some(own)),
            (&olga, "PUT", of_test("/hold"), rate.clone(), 200, Some(any)),
            (
                &olga,
                "DELETE",
                of_test("/hold"),
                json!(null),
                200,
                Some(any),
            ),
            (&ann, "PUT", of_test("/rate"), rate.clone(), 200, Some(own)),
            (
                &program,
                "PUT",
                of_test("/signal"),
                signal.clone(),
                200,
                Some("push_signal"),
            ),
            // Another line about the same comes only after a while.
            (&program, "PUT", of_test("/signal"), signal, 200, None),
            (
                &program,
                "PUT",
                of_test("/signal"),
                json!({ "name": "memory", "value": 1 }),
                200,
                Some("push_signal"),
            ),
            // Nothing changes.
            (&ann, "PUT", of_test("/controller"), update, 400, None),
            (&ann, "PUT", of_test("/hold"), json!({}), 400, None),
            (&ann, "GET", of_test(""), json!(null), 200, None),
            (&viewer, "GET", "/tests".into(), json!(null), 200, None),
            // Refused: by the queue, and by the route.
            (&bob, "DELETE", of_test(""), json!(null), 403, Some(any)),
            (&bob, "DELETE", of_test(""), json!(null), 403, None),
            (&viewer, "DELETE", of_test(""), json!(null), 403, Some(own)),
            (&ann, "DELETE", of_test(""), json!(null), 200, Some(own)),
        ] {
            let (answer, text) = client.ask(&addr, method, &path, body).await;
            assert_eq!(answer, status, "{method} {path}: {text}");
            expected.extend(permission.map(|p| (client, p, method, path, status)));
        }
        let text = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let seen = lines.iter().map(|line| {
            json!([
                line["name"],
                line["serial"],
                line["permission"],
                line["method"],
                line["path"],
                line["status"],
                line["test"],
            ])
        });
        let expected = expected
            .iter()
            .map(|(client, permission, method, path, status)| {
                json!([
                    client.who.name,
                    client.who.serial,
                    permission,
                    method,
                    path,
                    status,
                    id
                ])
            });
        assert_eq!(seen.collect::<Vec<_>>(), expected.collect::<Vec<_>>());
        for line in &lines {
            assert_eq!(line["error"].is_null(), line["status"] == 200, "{line}");
        }
        let signals = lines.iter().map(|line| &line["signal"]);
        let signals: Vec<_> = signals.filter(|name| !name.is_null()).collect();
        assert_eq!(signals, ["load", "memory"]);
    };
    LocalSet::new().run_until(test).await;
}
