//! The leader's connections to its agents: certificates on both sides, and peers
//! that are not usable agents.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use netanvil_agent::AgentServer;
use netanvil_certs::testing::{self, Machine};
use netanvil_certs::{ClientFiles, Clock, Dir, Files, Notice, ServerFiles};
use netanvil_distributed::{
    DistributedCoordinator, DistributedTestResult, HttpNodeClient, NodeClient, NodeError,
};
use netanvil_proto::cluster::{
    NodeDescription, PrepareRequest, RateRequest, ReportRequest, RevokedRequest, StartRequest,
    StopRequest, TestRef, TestRequest, PROTOCOL_VERSION,
};
use netanvil_serve::{Access, ClientTls, Connector, Kind, Port, ServerTls, Usage};
use netanvil_test_servers::recording;
use netanvil_types::{NodeId, NodeInfo, NodeState, Placement, RateConfig, TestConfig};
use rustls::{ServerConnection, StreamOwned};
use serde_json::{json, Value};
use tracing::Level;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn run_as(
    leader: Arc<ClientFiles>,
    agent: &str,
    target: &str,
) -> Result<DistributedTestResult, String> {
    run(for_seconds(2, target), leader, agent)
}

fn for_seconds(seconds: u64, target: &str) -> TestConfig {
    TestConfig {
        targets: vec![target.to_string()],
        duration: Duration::from_secs(seconds),
        rate: RateConfig::Static { rps: 50.0 },
        cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

fn run(
    config: TestConfig,
    leader: Arc<ClientFiles>,
    agent: &str,
) -> Result<DistributedTestResult, String> {
    let test = TestRef {
        test_id: "test".into(),
        leader_id: "leader".into(),
    };
    let client = HttpNodeClient::new(leader);
    let mut coordinator = DistributedCoordinator::new(client, vec![agent.into()], config, test);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(coordinator.run()).map_err(|e| e.to_string())
}

/// What a leader says about somebody at the address of an agent.
fn error_about(peer: &str) -> String {
    let leader = testing::client(Kind::Leader, Kind::Agent);
    run_as(leader, peer, "http://127.0.0.1:1/").unwrap_err()
}

fn start_agent(access: Access) -> String {
    let agent = AgentServer::new("127.0.0.1:0", 1, None, access).unwrap();
    let addr = agent.local_addr().unwrap().to_string();
    std::thread::spawn(move || agent.run());
    addr
}

type Connection = StreamOwned<ServerConnection, TcpStream>;

/// Somebody with this certificate, who handles one connection after another like
/// this. Returns the address.
fn peer(access: Access, mut handle: impl FnMut(Connection) + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let connection = ServerConnection::new(access.tls.config()).unwrap();
            handle(StreamOwned::new(connection, stream));
        }
    });
    addr
}

/// One with the certificate of an agent.
fn agent_like(handle: impl FnMut(Connection) + Send + 'static) -> String {
    peer(testing::access(Kind::Agent), handle)
}

#[test]
fn a_test_runs_between_a_leader_and_an_agent() {
    let addr = start_agent(testing::access(Kind::Agent));
    let server = recording::http();
    let target = format!("http://{}/", server.addr);

    let operator = testing::client(Kind::Operator, Kind::Agent);
    let error = run_as(operator, &addr, &target).unwrap_err();
    assert!(error.contains("403"), "{error}");
    assert!(error.contains("of kind leader"), "{error}");
    assert!(server.requests().is_empty());

    let leader = testing::client(Kind::Leader, Kind::Agent);
    let result = run_as(leader, &addr, &target).unwrap();
    assert_eq!(result.error, None);
    assert_eq!(result.tally.counts.requests, server.requests().len() as u64);
    assert!(result.tally.counts.requests > 50);
}

/// Nothing of a test leaves the leader before the other side has proven that it is
/// an agent. There can be private keys and passwords in it.
#[test]
fn whoever_is_not_an_agent_gets_to_know_nothing() {
    let (heard_tx, heard) = std::sync::mpsc::channel();
    let ear = |access| {
        let heard = heard_tx.clone();
        peer(access, move |mut connection| {
            let mut received = Vec::new();
            let _ = connection.read_to_end(&mut received);
            heard.send(received).unwrap();
        })
    };
    let another_cluster = Machine::new();
    let not_trusted = "this leader does not trust the CA";
    for (access, reason) in [
        (testing::access(Kind::Server), "is of kind server"),
        (another_cluster.access(Kind::Agent), not_trusted),
    ] {
        let error = error_about(&ear(access));
        assert!(error.contains(reason), "{error}");
        let received = heard.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(received, b"", "{reason}");
    }
}

/// Each value takes many times the memory of its text, before anything can be left out.
#[tokio::test]
async fn an_answer_with_any_number_of_values_is_not_read() {
    for (values, expected) in [
        (240_000, "cannot understand the answer"),
        (260_000, "more than 250000 values"),
    ] {
        let agent = agent_like(move |mut connection| {
            let _ = connection.read(&mut [0; 4096]);
            let body = format!("[0{}]", ",0".repeat(values));
            let _ = write!(
                connection,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        });
        let client = HttpNodeClient::new(testing::client(Kind::Leader, Kind::Agent));
        let test = TestRef {
            test_id: "test".into(),
            leader_id: "leader".into(),
        };
        let request = ReportRequest {
            test,
            heard_ms: 0,
            details: None,
        };
        match client.report(&agent, &request).await {
            Err(NodeError::NoAnswer(why)) => assert!(why.contains(expected), "{why}"),
            other => panic!("{other:?}"),
        }
    }
}

/// The certificates of all of them are valid for the address, so only the name in
/// it says who that is.
#[tokio::test]
async fn another_agent_cannot_answer_in_the_middle_of_a_test() {
    let machine = testing::machine();
    let server = |file, marks: &[&str]| {
        let files = machine.odd(file, marks, Some(Usage::Server));
        let files = files.server(Kind::Agent, machine.clock());
        files.unwrap().config()
    };
    let a = &server("a", &["netanvil:agent:a"]);
    let b = &server("b", &["netanvil:agent:b"]);
    let old = &server("old", &[]);
    let instead = |other| {
        let what = "this answer comes from an agent with the certificate of";
        format!("{what} {other}, but the test has begun with the one of a")
    };
    for (turns, expected) in [
        (vec![a, a], vec![Ok(Some("a")), Ok(Some("a"))]),
        (
            vec![a, b, a],
            vec![Ok(Some("a")), Err(instead("b")), Ok(Some("a"))],
        ),
        (vec![a, old], vec![Ok(Some("a")), Err(instead("nobody"))]),
        // It gets a name with its next certificate.
        (
            vec![old, old, a, b],
            vec![Ok(None), Ok(None), Ok(Some("a")), Err(instead("b"))],
        ),
    ] {
        let mut answers = turns.into_iter().cloned().collect::<Vec<_>>().into_iter();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let description = serde_json::to_string(&NodeDescription {
                node: NodeInfo {
                    id: NodeId("x".into()),
                    addr: "0.0.0.0:1".into(),
                    cores: 1,
                    state: NodeState::Idle,
                },
                protocol_version: PROTOCOL_VERSION,
                release: "1.2.3".into(),
                instance: "x".into(),
                busy_with: None,
                last_uses: Vec::new(),
                revocation_lists: Vec::new(),
            });
            let body = description.unwrap();
            // Each gets one connection.
            for stream in listener.incoming().flatten() {
                let connection = ServerConnection::new(answers.next().unwrap()).unwrap();
                let mut stream = StreamOwned::new(connection, stream);
                let _ = stream.read(&mut [0; 4096]);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let leader = machine.client(Kind::Leader, Kind::Agent);
        let client = HttpNodeClient::new(leader);
        for (turn, expected) in expected.into_iter().enumerate() {
            let answer = client.describe(&addr).await;
            let known = client.certificate(&addr).and_then(|c| c.name);
            let seen = match answer {
                Ok(_) => Ok(known.as_ref().map(|name| name.as_str())),
                Err(NodeError::NoAnswer(why)) => Err(why),
                Err(e) => panic!("{e}"),
            };
            assert_eq!(seen, expected, "{turn}");
        }
    }
}

/// As those are that release 0.1.36 has made.
#[test]
fn an_agent_whose_certificate_has_no_name_can_take_part() {
    let machine = testing::machine();
    let files = machine.odd("old", &[], None);
    let tls = files.server(Kind::Agent, machine.clock()).unwrap();
    let agent = start_agent(Access {
        tls,
        allowed_hosts: Vec::new(),
    });
    let server = recording::http();
    let leader = machine.client(Kind::Leader, Kind::Agent);
    let result = run_as(leader, &agent, &format!("http://{}/", server.addr)).unwrap();
    assert_eq!(result.error, None);
    assert_eq!(result.nodes[0].certificate, None);
    assert!(result.tally.counts.requests > 50);
}

/// It trusts the agent, but not the other way round.
#[test]
fn a_leader_of_another_cluster_is_told_so() {
    let [cluster, other] = [Machine::new(), Machine::new()];
    let files = Files {
        trusted: cluster.dir().trusted(),
        ..other.dir().files(Kind::Leader)
    };
    let leader = files.client(Kind::Leader, Kind::Agent, other.clock());
    let agent = start_agent(cluster.access(Kind::Agent));
    let error = run_as(leader.unwrap(), &agent, "http://127.0.0.1:1/").unwrap_err();
    let expected = "it does not trust the CA of the certificate of this leader";
    assert!(error.contains(expected), "{error}");
}

/// A clock that stands still, and what it shows.
fn clock() -> (Clock, Arc<Mutex<SystemTime>>) {
    let shows = Arc::new(Mutex::new(SystemTime::now()));
    let hands = shows.clone();
    (Clock::new(move || *hands.lock().unwrap()), shows)
}

/// Each side looks at the dates of the other one, with its own clock.
#[test]
fn a_certificate_that_has_ended_and_a_wrong_clock_are_explained() {
    let machine = testing::machine();
    let now = SystemTime::now();
    let error = |leader, agent: &str| run_as(leader, agent, "http://127.0.0.1:1/").unwrap_err();
    let leader = |clock| {
        let files = machine.dir().files(Kind::Leader);
        files.client(Kind::Leader, Kind::Agent, clock).unwrap()
    };

    // The certificate of the leader has to last longer than that of the agent here.
    machine.renew(Kind::Agent, Some("10d".parse().unwrap()));
    let agent = start_agent(machine.access(Kind::Agent));
    for (time, expected) in [
        (now + 11 * DAY, "its certificate was valid until 20"),
        (now - DAY, "its certificate is not valid before 20"),
    ] {
        let (clock, shows) = clock();
        let leader = leader(clock);
        *shows.lock().unwrap() = time;
        let error = error(leader, &agent);
        assert!(error.contains(expected), "{error}");
    }

    for time in [now + 2 * 365 * DAY, now - DAY, UNIX_EPOCH] {
        let (clock, shows) = clock();
        let files = machine.dir().files(Kind::Agent);
        let tls = files.server(Kind::Agent, clock).unwrap();
        *shows.lock().unwrap() = time;
        let agent = start_agent(Access {
            tls,
            allowed_hosts: Vec::new(),
        });
        let said = error(machine.client(Kind::Leader, Kind::Agent), &agent);
        let expected = "by its clock, the certificate of this leader is not valid now";
        assert!(said.contains(expected), "{said}");
    }

    // These two last longer than their CA.
    let lasting_agent = machine.odd("lasting", &["netanvil:agent:a"], Some(Usage::Server));
    let (lasting_leader, _) = machine.somebody(Port::Agent, Kind::Leader, "lasting");
    let (clock, shows) = clock();
    let tls = lasting_agent.server(Kind::Agent, clock).unwrap();
    let agent = start_agent(Access {
        tls,
        allowed_hosts: Vec::new(),
    });
    *shows.lock().unwrap() = now + 6 * 365 * DAY;
    let said = error(lasting_leader.clone(), &agent);
    assert!(
        said.contains("this CA has ended by the ca.crt there"),
        "{said}"
    );
    *shows.lock().unwrap() = now;
    machine.wait(6 * 365 * DAY);
    let said = error(lasting_leader, &agent);
    let expected = "its certificate does not count here: the CA sha256:";
    assert!(said.contains(expected), "{said}");
}

/// An agent and a leader on the same machine, who both read its files.
struct Pair {
    machine: Machine,
    agent: Arc<ServerFiles>,
    leader: Arc<ClientFiles>,
}

impl Pair {
    fn new() -> Self {
        Self::on(Machine::new())
    }

    fn on(machine: Machine) -> Self {
        Self {
            agent: machine.server(Kind::Agent),
            leader: machine.client(Kind::Leader, Kind::Agent),
            machine,
        }
    }

    /// Let the agent serve. Returns the address.
    fn start_agent(&self) -> String {
        start_agent(Access {
            tls: self.agent.clone(),
            allowed_hosts: Vec::new(),
        })
    }

    /// Trust the CA of another cluster instead.
    fn change_ca(&self) {
        let other = Machine::new();
        for path in [Dir::trusted, Dir::revoked] {
            std::fs::copy(path(other.dir()), path(self.machine.dir())).unwrap();
        }
    }
}

/// Whoever has a connection does not keep what it has lost.
#[test]
fn an_open_connection_is_worth_no_more_than_the_certificates() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let agent = |pair: &Pair| drop(pair.agent.refresh());
    let leader = |pair: &Pair| drop(pair.leader.refresh());
    let nobody = |_: &Pair| {};
    type Step = fn(&Pair);
    // What changes, who looks at the files then, and what the leader gets to know at
    // the next request and at the one after that, which needs a new connection.
    let cases: [(Step, Step, [&str; 2]); 6] = [
        (
            |pair| pair.machine.revoke(Kind::Leader),
            agent,
            [
                "it says to this leader: your certificate has been revoked",
                "the certificate of this leader has been revoked: for the next one, on its \
                 machine: netanvil-cli certs renew leader",
            ],
        ),
        (
            |pair| pair.machine.revoke(Kind::Agent),
            leader,
            ["its certificate has been revoked"; 2],
        ),
        (
            |pair| pair.machine.wait(91 * DAY),
            nobody,
            [
                "your certificate was valid until",
                "the certificate of this leader was valid until",
            ],
        ),
        (
            |pair| pair.machine.wait(366 * DAY),
            // It has another one by then.
            |pair| {
                pair.machine.renew(Kind::Leader, None);
                pair.leader.refresh();
            },
            ["its certificate was valid until"; 2],
        ),
        (
            Pair::change_ca,
            agent,
            [
                "this service does not trust the CA of your certificate any more",
                "it does not trust the CA of the certificate of this leader",
            ],
        ),
        (
            Pair::change_ca,
            leader,
            ["this leader does not trust the CA of its certificate"; 2],
        ),
    ];
    for (change, look, expected) in cases {
        let pair = Pair::new();
        let addr = pair.start_agent();
        let client = HttpNodeClient::new(pair.leader.clone());
        let describe = || rt.block_on(client.describe(&addr));
        describe().unwrap();
        change(&pair);
        look(&pair);
        for expected in expected {
            let error = describe().unwrap_err().to_string();
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }
}

/// Nobody has to wait for a pause between tests.
#[test]
fn certificates_are_renewed_while_a_test_runs() {
    let pair = Pair::new();
    let addr = pair.start_agent();
    let server = recording::http();
    let (target, leader) = (format!("http://{}/", server.addr), pair.leader.clone());
    let test = std::thread::spawn(move || run(for_seconds(4, &target), leader, &addr));
    let wait_for = |requests| {
        // If the test fails, its result says why.
        while server.requests().len() < requests && !test.is_finished() {
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let (before, first) = (pair.leader.config(), pair.agent.config());
    wait_for(20);
    pair.machine.renew(Kind::Leader, None);
    assert_eq!(problems(&pair.leader.refresh()), Vec::<&str>::new());
    wait_for(60);
    pair.machine.renew(Kind::Agent, None);
    assert_eq!(problems(&pair.agent.refresh()), Vec::<&str>::new());
    // So that nobody goes on with an old connection.
    pair.machine.renew(Kind::Leader, None);
    assert_eq!(problems(&pair.leader.refresh()), Vec::<&str>::new());
    let result = test.join().unwrap().unwrap();
    assert_eq!(result.error, None);
    assert!(
        result.nodes[0].warnings.is_empty(),
        "{:?}",
        result.nodes[0].warnings
    );
    assert_eq!(result.tally.counts.requests, server.requests().len() as u64);
    assert!(
        result.tally.counts.requests > 100,
        "{}",
        result.tally.counts.requests
    );
    assert!(!Arc::ptr_eq(&before, &pair.leader.config()));
    assert!(!Arc::ptr_eq(&first, &pair.agent.config()));
}

fn problems(notices: &[Notice]) -> Vec<&str> {
    let problems = notices.iter().filter(|notice| notice.level < Level::INFO);
    problems.map(|notice| notice.text.as_str()).collect()
}

/// Nobody could end it, or get its result.
#[test]
fn a_test_that_outlasts_a_certificate_does_not_begin() {
    /// Its load takes this many days, and then it may wait for answers for so many.
    fn refused(pair: &Pair, agent: &str, (load, drain): (u32, u32)) -> String {
        let config = TestConfig {
            duration: load * DAY,
            drain_timeout: Some(drain * DAY),
            ..for_seconds(1, "http://127.0.0.1:1/")
        };
        let (leader, agent) = (pair.leader.clone(), agent.to_string());
        let (ended_tx, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || drop(ended_tx.send(run(config, leader, &agent))));
        let result = ended.recv_timeout(Duration::from_secs(60));
        result.expect("it has begun").unwrap_err()
    }

    let machine = Machine::new();
    machine.renew(Kind::Leader, Some("20d".parse().unwrap()));
    machine.renew(Kind::Agent, Some("10d".parse().unwrap()));
    let pair = Pair::on(machine);

    // The leader finds that out before it asks anybody.
    let (asked_tx, asked) = std::sync::mpsc::channel();
    let nobody = agent_like(move |_| asked_tx.send(()).unwrap());
    for days in [(20, 0), (15, 5)] {
        let error = refused(&pair, &nobody, days);
        for part in ["this leader: ", "only valid until", "certs renew leader"] {
            assert!(error.contains(part), "{error}");
        }
    }
    assert!(asked.try_recv().is_err());

    let agent = pair.start_agent();
    for days in [(10, 0), (5, 5)] {
        let error = refused(&pair, &agent, days);
        for part in [agent.as_str(), "only valid until", "certs renew agent"] {
            assert!(error.contains(part), "{error}");
        }
    }
    // Nor has the agent got anything.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let client = HttpNodeClient::new(pair.leader.clone());
    let agent = rt.block_on(client.describe(&agent)).unwrap();
    assert_eq!(agent.busy_with, None);
}

#[test]
fn a_leader_says_that_there_is_no_tls() {
    let plain = |answer: &'static [u8]| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let _ = stream.read(&mut [0; 4096]);
                let _ = stream.write_all(answer);
            }
        });
        addr
    };
    // As an agent did before there were certificates.
    let error = error_about(&plain(b"HTTP/1.1 400 Bad Request\r\n\r\n"));
    assert!(error.contains("does not use TLS"), "{error}");
    let error = error_about(&plain(b""));
    assert!(error.contains("something else than an agent"), "{error}");
}

/// An agent says why it refuses a leader. This is about everything else, such as its
/// end.
#[test]
fn a_connection_that_breaks_is_explained() {
    /// The other side only gets to know that the connection is of no use any more, if
    /// it is closed while something is unread.
    fn leave_unread(stream: &TcpStream) {
        assert_eq!(stream.peek(&mut [0]).unwrap(), 1);
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            leave_unread(&stream.unwrap());
        }
    });
    let error = error_about(&addr);
    assert!(error.contains("something else than an agent"), "{error}");

    let before_it_reads = agent_like(|stream| {
        let (mut agent, mut stream) = stream.into_parts();
        while agent.is_handshaking() {
            while agent.wants_write() {
                agent.write_tls(&mut stream).unwrap();
            }
            // The request may come with the end of the handshake.
            if agent.read_tls(&mut (&stream).take(1)).unwrap() == 0 {
                // A further connection, which a leader opens if the first takes long,
                // and closes again when it has one.
                return;
            }
            agent.process_new_packets().unwrap();
        }
        leave_unread(&stream);
    });
    let instead_of_an_answer = agent_like(|mut stream| {
        assert!(stream.read(&mut [0; 4096]).unwrap() > 0);
    });
    // As TLS wants it.
    let properly = agent_like(|mut stream| {
        assert!(stream.read(&mut [0; 4096]).unwrap() > 0);
        stream.conn.send_close_notify();
        stream.flush().unwrap();
    });
    let within_an_answer = agent_like(|mut stream| {
        let _ = stream.read(&mut [0; 4096]);
        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{{");
    });
    for (agent, addr) in [
        ("before it reads", before_it_reads),
        ("instead of an answer", instead_of_an_answer),
        ("properly", properly),
        ("within an answer", within_an_answer),
    ] {
        let error = error_about(&addr);
        assert!(error.contains("closed the connection"), "{agent}: {error}");
        assert!(error.contains("see its log"), "{agent}: {error}");
    }
}

/// What else its description contains is not known.
#[test]
fn the_version_of_an_agent_comes_first() {
    let addr = agent_like(|mut stream| {
        let _ = stream.read(&mut [0; 4096]);
        let body = r#"{"protocol_version": 99, "release": "9.9.9", "cores": "many"}"#;
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    });
    let error = error_about(&addr);
    assert!(error.contains("it runs 9.9.9 with version 99"), "{error}");
}

/// No command goes where an agent says.
#[test]
fn a_redirect_is_not_followed() {
    let elsewhere = recording::http();
    let location = elsewhere.addr;
    let addr = agent_like(move |mut stream| {
        let _ = stream.read(&mut [0; 4096]);
        let _ = write!(
            stream,
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{location}/info\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
    });
    let error = error_about(&addr);
    assert!(error.contains("307"), "{error}");
    assert!(elsewhere.requests().is_empty());
}

/// It accepts connections, but never says anything.
#[test]
fn a_silent_peer_is_given_up() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || listener.incoming().collect::<Vec<_>>());
    // The other one at least has the certificate of an agent.
    let mut asked = Vec::new();
    let speechless = agent_like(move |mut stream| {
        let _ = stream.read(&mut [0; 4096]);
        asked.push(stream);
    });
    for (addr, expected) in [
        (addr, "it says nothing for 4.75 s"),
        (speechless, "no answer within 5s"),
    ] {
        let asked = Instant::now();
        let error = error_about(&addr);
        assert!(error.contains(&format!("{addr}: {expected}")), "{error}");
        assert!(asked.elapsed() < Duration::from_secs(20));
    }
}

/// What an agent does with a connection if it has more of them than it has time for.
#[derive(Clone, Copy, PartialEq)]
enum Fate {
    Served,
    /// It never looks at it.
    Ignored,
    /// It makes room for another one.
    Closed,
}

/// Passes connections on to `agent`, except for those with another fate. There are never more
/// than these. Returns the address.
fn busy(agent: String, fates: &'static [Fate]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let mut waiting = Vec::new();
        let all = fates.iter().chain(std::iter::repeat(&Fate::Ignored));
        for (leader, &fate) in listener.incoming().map(Result::unwrap).zip(all) {
            if fate == Fate::Closed {
                // Something is unread, so the system resets it.
                assert_eq!(leader.peek(&mut [0]).unwrap(), 1);
                continue;
            }
            if fate == Fate::Ignored {
                waiting.push(leader);
                continue;
            }
            let agent = TcpStream::connect(&agent).unwrap();
            let both = [&leader, &agent].map(|stream| stream.try_clone().unwrap());
            for (mut from, mut to) in both.into_iter().zip([agent, leader]) {
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut from, &mut to);
                    let _ = to.shutdown(Shutdown::Write);
                });
            }
        }
    });
    addr
}

/// It is that for all of its requests.
#[test]
fn a_test_needs_one_connection_that_is_open() {
    use Fate::{Closed, Ignored, Served};
    for fates in [
        &[Closed, Ignored, Served][..],
        &[Ignored, Served],
        &[Ignored, Ignored, Closed, Closed, Ignored, Served],
    ] {
        let pair = Pair::new();
        let addr = busy(pair.start_agent(), fates);
        let test = for_seconds(1, "http://127.0.0.1:1/");
        run(test, pair.leader.clone(), &addr).unwrap();
    }
}

/// The agent can have done what it says. A connection that ends before one goes out only
/// gives way to the next one.
#[test]
fn a_command_goes_out_once() {
    let (send, begun) = std::sync::mpsc::channel();
    let agent = agent_like(move |mut stream| {
        let mut first = [0];
        if stream.read_exact(&mut first).is_ok() {
            send.send(first).unwrap();
        }
    });
    let addr = busy(
        agent,
        &[Fate::Closed, Fate::Served, Fate::Served, Fate::Served],
    );
    let client = HttpNodeClient::new(testing::client(Kind::Leader, Kind::Agent));
    let request = RateRequest {
        test: TestRef {
            test_id: "none".into(),
            leader_id: "leader".into(),
        },
        seq: 1,
        rps: 1.0,
        max_requests: None,
        heard_ms: 0,
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let error = runtime.block_on(client.set_rate(&addr, &request));
    let error = error.unwrap_err().to_string();
    let expected = "it closed the connection before all of its answer was there";
    assert!(error.starts_with(expected), "{error}");
    assert_eq!(begun.try_iter().collect::<Vec<_>>(), [*b"P"]);
}

/// Nobody in a large fleet answers. No connection is left of a request that was given up.
#[tokio::test(start_paused = true)]
async fn a_leader_opens_few_more_connections_to_a_silent_fleet() {
    const AGENTS: usize = 100;
    let fleet = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = fleet.local_addr().unwrap().port();
    let addrs: Vec<_> = (1..=AGENTS)
        .map(|i| format!("127.0.0.{i}:{port}"))
        .collect();
    let client = HttpNodeClient::new(Pair::new().leader);
    let second = Duration::from_secs(1);
    // The first two are like questions in the middle of a test, and the last one like that of
    // a leader that looks for its agents.
    for (patience, expected) in [
        (second, second),
        (second, second),
        (5 * second, Duration::from_millis(4750)),
    ] {
        let open = std::cell::RefCell::new(Vec::new());
        let accept = async {
            loop {
                let stream = fleet.accept().await.unwrap();
                open.borrow_mut().push(stream);
            }
        };
        let looks = addrs
            .iter()
            .map(|addr| tokio::time::timeout(patience, client.describe(addr)));
        let begun = tokio::time::Instant::now();
        let answers = tokio::select! {
            answers = futures::future::join_all(looks) => answers,
            () = accept => unreachable!(),
        };
        assert_eq!(begun.elapsed(), expected);
        for answer in answers {
            let error = answer.map(|answer| answer.unwrap_err().to_string());
            let expected = (patience > expected).then_some("it says nothing for 4.75 s");
            assert_eq!(error.ok().as_deref(), expected);
        }
        let open = open.into_inner();
        assert_eq!(open.len(), AGENTS + Connector::MORE);
        for (mut stream, _) in open {
            // It ends after the first message.
            tokio::io::copy(&mut stream, &mut tokio::io::sink())
                .await
                .unwrap();
        }
    }
}

#[test]
fn a_peer_that_is_not_an_agent_is_named() {
    let mut statuses = ["200 OK", "404 Not Found"].into_iter();
    let addr = agent_like(move |mut stream| {
        let _ = stream.read(&mut [0; 4096]);
        let status = statuses.next().unwrap();
        let head = format!("HTTP/1.1 {status}\r\nconnection: close\r\n");
        let _ = write!(stream, "{head}content-length: 5\r\n\r\nhello");
    });
    for reason in ["cannot understand the answer", "HTTP status 404"] {
        let error = error_about(&addr);
        assert!(error.contains(reason) && error.contains(&addr), "{error}");
    }
}

/// What an agent says about itself comes into the log of the leader, and to everybody who
/// asks that.
#[test]
fn an_agent_cannot_tell_a_leader_long_stories() {
    let story = "x".repeat(60_000);
    let info = json!({
        "id": "a", "addr": "a:1", "cores": 1, "state": "Idle",
        "protocol_version": PROTOCOL_VERSION, "release": "1.2.3", "instance": "i",
        "last_uses": [], "revocation_lists": [],
    });
    let with = |name: &str, value: Value| {
        let mut info = info.clone();
        info[name] = value;
        info.to_string()
    };
    let used = |leader: &str| {
        json!([{
            "id": "1", "leader": leader, "serial": "1", "address": "10.0.0.1", "ago_ms": 1,
            "your_address": "10.0.0.1",
        }])
    };
    let too_long = "the answer is longer than 65536 bytes";
    for (status, answer, expected) in [
        (
            "200 OK",
            with("id", json!(story)),
            "a node ID needs 1 to 128",
        ),
        (
            "200 OK",
            with("last_uses", used(&story)),
            "the name of a leader has 60000 bytes",
        ),
        (
            "200 OK",
            with("release", json!("x".repeat(70_000))),
            too_long,
        ),
        // Nobody knows what another version may say.
        (
            "200 OK",
            {
                let mut old: Value = with("last_uses", used(&story)).parse().unwrap();
                old["protocol_version"] = json!(9);
                old.to_string()
            },
            "it runs 1.2.3 with version 9",
        ),
        (
            "403 Forbidden",
            json!({ "error": "x".repeat(70_000) }).to_string(),
            too_long,
        ),
    ] {
        let addr = agent_like(move |mut stream| {
            let _ = stream.read(&mut [0; 4096]);
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
        });
        let error = error_about(&addr);
        assert!(error.contains(expected), "{expected}: {error:.500}");
        assert!(error.len() < 1000, "{} bytes", error.len());
    }
}

/// Of a refusal, a leader never reads more than what can be shown to somebody. Reports and
/// results have more room than all others.
#[tokio::test]
async fn a_leader_reads_no_more_of_an_answer_than_it_needs() {
    let agent_that_says = |status: &'static str| {
        agent_like(move |mut stream| {
            let mut request = Vec::new();
            let mut part = [0; 4096];
            let is_complete = |request: &[u8]| {
                let request = String::from_utf8_lossy(request).to_lowercase();
                let (head, body) = request.split_once("\r\n\r\n")?;
                let length = head.lines().find_map(|l| l.strip_prefix("content-length:"));
                let length = length.map_or(0, |length| length.trim().parse().unwrap());
                Some(body.len() == length)
            };
            while is_complete(&request) != Some(true) {
                let count = stream.read(&mut part).unwrap();
                assert!(count > 0);
                request.extend_from_slice(&part[..count]);
            }
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: 70000\r\nConnection: close\r\n\r\n{}",
                " ".repeat(70_000)
            );
        })
    };
    let test = TestRef {
        test_id: "t".into(),
        leader_id: "l".into(),
    };
    let config = TestConfig::default();
    let prepare = PrepareRequest {
        protocol_version: PROTOCOL_VERSION,
        release: "1.2.3".into(),
        test: test.clone(),
        lease_ms: 1000,
        planned_load: config.planned_load(),
        config,
    };
    let rate = RateRequest {
        test: test.clone(),
        seq: 1,
        rps: 1.0,
        max_requests: None,
        heard_ms: 0,
    };
    let start = StartRequest {
        rate: rate.clone(),
        placement: Placement::alone(1),
    };
    let stop = StopRequest {
        test: test.clone(),
        now: true,
        load_ended: false,
    };
    let revoked = RevokedRequest {
        test: None,
        lists: String::new(),
    };
    let report = ReportRequest {
        test: test.clone(),
        heard_ms: 0,
        details: None,
    };
    let result = TestRequest { test };

    let too_long = "the answer is longer than 65536 bytes";
    for (status, about_the_test) in [
        ("200 OK", "cannot understand the answer: EOF"),
        ("403 Forbidden", too_long),
    ] {
        let addr = &agent_that_says(status);
        let leader = testing::client(Kind::Leader, Kind::Agent);
        let client = HttpNodeClient::new(leader);
        for (command, answer, expected) in [
            ("info", client.describe(addr).await.map(drop), too_long),
            (
                "prepare",
                client.prepare(addr, &prepare).await.map(drop),
                too_long,
            ),
            ("start", client.start(addr, &start).await, too_long),
            ("rate", client.set_rate(addr, &rate).await, too_long),
            ("stop", client.stop(addr, &stop).await, too_long),
            (
                "revoked",
                client.revoke(addr, &revoked).await.map(drop),
                too_long,
            ),
            (
                "report",
                client.report(addr, &report).await.map(drop),
                about_the_test,
            ),
            (
                "result",
                client.result(addr, &result).await.map(drop),
                about_the_test,
            ),
        ] {
            let error = answer.unwrap_err().to_string();
            assert!(error.contains(expected), "{command}, {status}: {error}");
        }
    }
}

/// Whatever listens there must not use up the leader's memory and time.
#[test]
fn an_endless_answer_is_not_read_to_the_end() {
    let (sent_tx, sent_rx) = std::sync::mpsc::channel();
    let addr = agent_like(move |mut stream| {
        let _ = stream.read(&mut [0; 4096]);
        let _ = write!(stream, "HTTP/1.1 200 OK\r\n\r\n[");
        let mut sent = 0;
        while sent < 1 << 30 && stream.write_all(&[b' '; 65536]).is_ok() {
            sent += 65536;
        }
        sent_tx.send(sent).unwrap();
    });
    let error = error_about(&addr);
    assert!(error.contains("the answer is longer than"), "{error}");
    let sent = sent_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    // The rest was on its way.
    assert!(sent < 64 << 20, "{sent}");
}
