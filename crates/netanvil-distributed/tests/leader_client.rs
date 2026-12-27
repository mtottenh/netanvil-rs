//! Whoever reaches a leader from elsewhere, and others that are not such a leader.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_certs::testing::{self, Machine};
use netanvil_distributed::leader_api;
use netanvil_distributed::{
    LeaderApiState, LeaderClient, LeaderError, LeaderMetricsState, Question, QueueConfig,
    ResultStore, TestId, TestInfo, TestQueue, TestStatus,
};
use netanvil_proto::log::Log;
use netanvil_proto::watch::Phase;
use netanvil_serve::{Access, ClientTls, Kind, Port, Service};
use netanvil_test_servers::recording;
use netanvil_types::{RateConfig, TestConfig};
use rustls::{ServerConnection, StreamOwned};

/// A leader with one agent. Returns its address, and what somebody there sees.
fn start_leader() -> (String, TestQueue) {
    start_leader_with(testing::access(Kind::Server))
}

fn start_leader_with(access: Access) -> (String, TestQueue) {
    let agent = AgentServer::new("127.0.0.1:0", 1, None, testing::access(Kind::Agent)).unwrap();
    let agents = vec![agent.local_addr().unwrap().to_string()];
    std::thread::spawn(move || agent.run());
    let dir = tempfile::tempdir().unwrap().keep();
    let queue = TestQueue::new(ResultStore::open(&dir, 100).unwrap());
    let queue = queue.for_watchers(Arc::new(Log::new(100)));
    let state = LeaderApiState {
        queue: queue.clone(),
        leader_metrics: LeaderMetricsState::new(testing::client(Kind::Leader, Kind::Agent)),
    };
    let config = QueueConfig {
        workers: agents,
        tls: testing::client(Kind::Leader, Kind::Agent),
        external_metrics: None,
        leader_metrics: state.leader_metrics.clone(),
    };
    let service = Service::bind(Port::LeaderServer, "127.0.0.1:0", access).unwrap();
    let addr = service.local_addr().unwrap().to_string();
    let scheduler = queue.clone();
    std::thread::spawn(move || {
        runtime().block_on(async {
            tokio::select! {
                result = leader_api::serve(service, Arc::new(state)) => result.unwrap(),
                _ = scheduler.run_scheduler(config) => {}
            }
        })
    });
    (addr, queue)
}

fn runtime() -> tokio::runtime::Runtime {
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    runtime.enable_all().build().unwrap()
}

/// As whom somebody has logged in who uses this.
fn client(addr: &str, tls: Arc<dyn ClientTls>) -> LeaderClient {
    LeaderClient::new(addr, "LOG IN".into(), tls).unwrap()
}

fn operator(addr: &str) -> LeaderClient {
    client(addr, testing::client(Kind::Operator, Kind::Server))
}

fn config(target: &str) -> TestConfig {
    TestConfig {
        targets: vec![format!("http://{target}/")],
        duration: Duration::from_secs(300),
        rate: RateConfig::Static { rps: 20.0 },
        control_interval: Duration::from_secs(1),
        cores: 1,
        ..Default::default()
    }
}

/// Look until something is so.
async fn see(client: &LeaderClient, id: &TestId, is_it: impl Fn(&TestInfo, Option<f64>) -> bool) {
    let started = Instant::now();
    loop {
        let answer = client.look(id, &Question::default()).await.unwrap();
        let held = answer.news.snapshots.last().and_then(|last| last.held);
        if is_it(&answer.info, held) {
            return;
        }
        assert!(started.elapsed() < Duration::from_secs(30), "{answer:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[test]
fn a_test_can_be_watched_and_changed_from_elsewhere() {
    let (addr, queue) = start_leader();
    let server = recording::http();
    let client = operator(&addr);
    runtime().block_on(async {
        assert!(client.tests().await.unwrap().is_empty());
        let id = queue.enqueue_own(config(&server.addr.to_string()));
        let id = id.unwrap();
        let known: Vec<_> = client.tests().await.unwrap();
        assert_eq!(known.iter().map(|test| &test.id).collect::<Vec<_>>(), [&id]);
        assert_eq!(
            client.url(&id, "result"),
            format!("https://{addr}/tests/{id}/result")
        );

        see(&client, &id, |info, _| info.status == TestStatus::Running).await;
        let everything = Question {
            lines_after: Some(0),
            agent: Some("somebody else".into()),
            closely: true,
            ..Default::default()
        };
        let answer = client.look(&id, &everything).await.unwrap();
        assert!(answer.may_change);
        client.hold(&id, 0.5).await.unwrap();
        see(&client, &id, |_, held| held == Some(0.5)).await;
        client.release(&id).await.unwrap();
        see(&client, &id, |_, held| held.is_none()).await;
        for now in [false, false, true] {
            client.stop(&id, now).await.unwrap();
        }
        see(&client, &id, |info, _| info.status == TestStatus::Cancelled).await;
        let news = client.look(&id, &everything).await.unwrap().news;
        assert_eq!(news.snapshots.last().unwrap().phase, Phase::Finished);

        // It says itself why something has no effect.
        for refused in [
            client.hold(&id, 5.0).await,
            client.release(&id).await,
            client.stop(&id, true).await,
        ] {
            let Err(LeaderError::Refused(why)) = refused else {
                panic!("{refused:?}");
            };
            assert!(
                why.contains("cancelled") || why.contains("not running"),
                "{why}"
            );
        }
        // An ID that somebody has typed is no path to anything else.
        for id in ["t-1", "../agents", "..", "", "a/live?x", "%2e%2e"] {
            let answer = client.look(&TestId(id.into()), &everything).await;
            assert!(
                matches!(answer, Err(LeaderError::NotFound)),
                "{id}: {answer:?}"
            );
        }
    });
}

/// Somebody with this certificate, who gives this answer to everything, or closes the
/// connection if there is none. Returns the address.
fn peer(access: Access, answer: Option<String>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let connection = ServerConnection::new(access.tls.config()).unwrap();
            let mut stream = StreamOwned::new(connection, stream);
            let read = stream.read(&mut [0; 4096]);
            if let (Ok(1..), Some(answer)) = (read, &answer) {
                let _ = stream.write_all(answer.as_bytes());
                stream.conn.send_close_notify();
                let _ = stream.flush();
            }
        }
    });
    addr
}

/// What somebody is told who wants to watch a test there.
fn error_at(client: LeaderClient) -> LeaderError {
    let (id, question) = (TestId("t-1".into()), Question::default());
    runtime().block_on(client.look(&id, &question)).unwrap_err()
}

#[test]
fn whoever_is_no_such_leader_is_recognised() {
    let answer = |body: &str| {
        let length = body.len();
        let answer = format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n{body}");
        peer(testing::access(Kind::Server), Some(answer))
    };
    let status = |status: &str| {
        let answer = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n");
        peer(testing::access(Kind::Server), Some(answer))
    };
    let another_cluster = Machine::new();
    let access = |kind| peer(testing::access(kind), None);
    for (addr, is_sure, expected) in [
        (
            answer(r#"{"release": "9.8.7", "news": 1}"#),
            false,
            "it is of release 9.8.7, and this program of",
        ),
        (
            answer(&format!(
                r#"{{"release": "{}"}}"#,
                env!("CARGO_PKG_VERSION")
            )),
            false,
            "cannot understand the answer: missing field",
        ),
        (answer("\u{1b}[2J"), false, "cannot understand the answer"),
        (status("502 Bad Gateway"), false, "HTTP status 502"),
        (status("503 Service Unavailable"), true, "HTTP status 503"),
        (status("302 Found"), false, "HTTP status 302"),
        (access(Kind::Agent), true, "is of kind agent"),
        (
            peer(another_cluster.access(Kind::Server), None),
            true,
            "its certificate is from another CA than at your login",
        ),
        (
            access(Kind::Server),
            false,
            "it closed the connection before all of its answer was there",
        ),
        (
            peer(
                testing::access(Kind::Server),
                Some("HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\n{".into()),
            ),
            false,
            "did not move for 3 s, another request with your login may have taken its place",
        ),
        ("127.0.0.1:1".into(), true, "Connection refused"),
    ] {
        let error = error_at(operator(&addr));
        let said = error.to_string();
        assert!(said.contains(expected), "{expected}: {said}");
        assert!(!said.contains('\u{1b}'));
        assert_eq!(matches!(error, LeaderError::Refused(_)), is_sure, "{said}");
    }
}

/// Else, nobody would know that a view has stopped to say what happens.
#[tokio::test(start_paused = true)]
async fn a_leader_that_says_nothing_is_not_waited_for() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let leader = operator(&listener.local_addr().unwrap().to_string());
    let started = tokio::time::Instant::now();
    let error = leader.tests().await.unwrap_err();
    assert!(matches!(error, LeaderError::Refused(_)));
    assert_eq!(error.to_string(), "it says nothing for 10 s");
    assert_eq!(started.elapsed(), Duration::from_secs(10));
}

/// The same if it falls silent before its answer, or in the middle of it.
#[test]
fn a_leader_that_falls_silent_is_not_waited_for() {
    let silent = |begin: &'static str| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let access = testing::access(Kind::Server);
            let mut open = Vec::new();
            for stream in listener.incoming().flatten() {
                let connection = ServerConnection::new(access.tls.config()).unwrap();
                let mut stream = StreamOwned::new(connection, stream);
                let _ = stream.read(&mut [0; 4096]);
                let _ = stream.write_all(begin.as_bytes());
                let _ = stream.flush();
                open.push(stream);
            }
        });
        operator(&addr)
    };
    let before = silent("");
    let meanwhile = silent("HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\n{");
    let answers = async { tokio::join!(before.tests(), meanwhile.tests()) };
    let (before, meanwhile) = runtime().block_on(answers);
    for answer in [before, meanwhile] {
        let error = answer.unwrap_err();
        assert!(matches!(error, LeaderError::NoAnswer(_)));
        assert_eq!(error.to_string(), "it says nothing for 5 s");
    }
}

/// It is as with a leader to which more strangers connect than it has time for: it closes
/// the first connection and never looks at the second one, or any after the third.
#[tokio::test]
async fn a_view_begins_when_connections_are_closed_or_ignored() {
    use tokio::net::{TcpListener, TcpStream};

    let (leader, _) = start_leader();
    let way = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = operator(&way.local_addr().unwrap().to_string());
    let relay = async {
        drop(way.accept().await.unwrap());
        let _ignored = way.accept().await.unwrap();
        let (mut view, _) = way.accept().await.unwrap();
        let mut leader = TcpStream::connect(&leader).await.unwrap();
        tokio::io::copy_bidirectional(&mut view, &mut leader).await
    };
    let looks = async {
        for _ in 0..3 {
            assert!(client.tests().await.unwrap().is_empty());
        }
    };
    tokio::select! {
        () = looks => {}
        ended = relay => panic!("{ended:?}"),
    }
}

/// So nothing is done twice, however the connection ends.
#[test]
fn a_command_goes_out_once() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = operator(&listener.local_addr().unwrap().to_string());
    let (send, sent) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let access = testing::access(Kind::Server);
        // It hangs up as soon as it has read a request.
        for stream in listener.incoming().flatten() {
            let connection = ServerConnection::new(access.tls.config()).unwrap();
            let (mut stream, mut request) = (StreamOwned::new(connection, stream), [0; 4096]);
            if let Ok(read @ 1..) = stream.read(&mut request) {
                let request = String::from_utf8_lossy(&request[..read]);
                let request = request.split(" HTTP/").next().unwrap();
                send.send(request.to_string()).unwrap();
            }
        }
    });
    let check = |result: Result<(), LeaderError>, expected: &str| {
        let error = result.unwrap_err();
        assert!(matches!(error, LeaderError::NoAnswer(_)));
        let said = error.to_string();
        assert!(
            said.contains("before all of its answer was there"),
            "{said}"
        );
        assert_eq!(sent.try_iter().collect::<Vec<_>>(), [expected]);
    };
    let (runtime, id) = (runtime(), TestId("t-1".into()));
    let hold = runtime.block_on(client.hold(&id, 5.0));
    check(hold, "PUT /tests/t-1/hold");
    let release = runtime.block_on(client.release(&id));
    check(release, "DELETE /tests/t-1/hold");
    let stop = runtime.block_on(client.stop(&id, true));
    check(stop, "DELETE /tests/t-1?now=true");
}

#[test]
fn a_certificate_that_does_not_count_is_explained() {
    let (addr, _) = start_leader();
    let metrics = testing::client(Kind::Metrics, Kind::Server);
    let said = error_at(client(&addr, metrics));
    assert!(matches!(said, LeaderError::Refused(_)));
    let said = said.to_string();
    let expected = "to see all tests and their results you need a certificate of kind viewer";
    assert!(said.contains(expected), "{said}");

    let [cluster, other] = [Machine::new(), Machine::new()];
    let files = netanvil_certs::Files {
        trusted: cluster.dir().trusted(),
        ..other.dir().files(Kind::Operator)
    };
    let foreign = files.client(Kind::Operator, Kind::Server, other.clock());
    let leader = peer(cluster.access(Kind::Server), None);
    let said = error_at(client(&leader, foreign.unwrap()));
    let expected = "it does not accept your login any more, so log in again: LOG IN";
    assert_eq!(said.to_string(), expected);
}

/// Somebody can watch a test for days.
#[test]
fn a_certificate_can_be_replaced_while_somebody_watches() {
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    let revoke: fn(&Machine) = |machine| machine.revoke(Kind::Operator);
    let wait: fn(&Machine) = |machine| machine.wait(40 * DAY);
    const ENDED: &str = "your login has ended, so log in again: LOG IN. It was good until 20";
    for (change, expected) in [
        (
            revoke,
            [
                "your certificate has been revoked",
                "it does not accept your login any more, so log in again: LOG IN",
            ],
        ),
        (wait, [ENDED, ENDED]),
    ] {
        let machine = Machine::new();
        let server = machine.server(Kind::Server);
        let access = Access {
            tls: server.clone(),
            allowed_hosts: Vec::new(),
        };
        let (addr, _) = start_leader_with(access);
        let tls = machine.client(Kind::Operator, Kind::Server);
        let client = client(&addr, tls.clone());
        let runtime = runtime();
        let ask = || runtime.block_on(client.tests());
        ask().unwrap();
        change(&machine);
        server.refresh();
        // The leader says so on the connection that is there, and lets nobody open another.
        let errors = [(); 2].map(|()| ask().unwrap_err());
        for (error, expected) in errors.iter().zip(expected) {
            assert!(matches!(error, LeaderError::Refused(_)), "{error:?}");
            assert!(error.to_string().starts_with(expected), "{error}");
        }
        machine.renew(Kind::Operator, None);
        tls.refresh();
        ask().unwrap();
    }
}
