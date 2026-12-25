//! The leader's connections to its agents: certificates on both sides, and peers
//! that are not usable agents.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use netanvil_agent::AgentServer;
use netanvil_certs::testing::{self, Machine};
use netanvil_certs::Files;
use netanvil_distributed::{
    DistributedCoordinator, DistributedTestResult, HttpNodeClient, NodeClient, NodeError,
};
use netanvil_proto::cluster::{NodeDescription, TestRef, PROTOCOL_VERSION};
use netanvil_serve::{Access, Credentials, Kind, Usage};
use netanvil_test_servers::recording;
use netanvil_types::{NodeId, NodeInfo, NodeState, RateConfig, TestConfig};
use rustls::pki_types::UnixTime;
use rustls::time_provider::TimeProvider;
use rustls::{ServerConnection, StreamOwned};

fn run_as(leader: Credentials, agent: &str, target: &str) -> Result<DistributedTestResult, String> {
    let config = TestConfig {
        targets: vec![target.to_string()],
        duration: Duration::from_secs(2),
        rate: RateConfig::Static { rps: 50.0 },
        cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };
    let test = TestRef {
        test_id: "test".into(),
        leader_id: "leader".into(),
    };
    let client = HttpNodeClient::new(leader).unwrap();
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
            let connection = ServerConnection::new(access.tls.clone()).unwrap();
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

/// The certificates of all of them are valid for the address, so only the name in
/// it says who that is.
#[tokio::test]
async fn another_agent_cannot_answer_in_the_middle_of_a_test() {
    let machine = testing::machine();
    let server = |file, marks: &[&str]| {
        let files = machine.odd(file, marks, Some(Usage::Server));
        files.server(Kind::Agent, SystemTime::now()).unwrap()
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
        let client = HttpNodeClient::new(leader).unwrap();
        for (turn, expected) in expected.into_iter().enumerate() {
            let answer = client.describe(&addr).await;
            let known = client.certificate(&addr);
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
    let tls = files.server(Kind::Agent, SystemTime::now()).unwrap();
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
    let leader = files.client(Kind::Leader, Kind::Agent, SystemTime::now());
    let agent = start_agent(cluster.access(Kind::Agent));
    let error = run_as(leader.unwrap(), &agent, "http://127.0.0.1:1/").unwrap_err();
    let expected = "it does not trust the CA of the certificate of this leader";
    assert!(error.contains(expected), "{error}");
}

/// What a clock says that stands still.
#[derive(Debug)]
struct Clock(SystemTime);

impl TimeProvider for Clock {
    fn current_time(&self) -> Option<UnixTime> {
        let since = self.0.duration_since(UNIX_EPOCH).unwrap();
        Some(UnixTime::since_unix_epoch(since))
    }
}

/// Each side looks at the dates of the other one, with its own clock.
#[test]
fn a_certificate_that_has_ended_and_a_wrong_clock_are_explained() {
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    let now = SystemTime::now();
    let leader = || testing::client(Kind::Leader, Kind::Agent);
    let error = |leader, agent: &str| run_as(leader, agent, "http://127.0.0.1:1/").unwrap_err();

    let agent = start_agent(testing::access(Kind::Agent));
    for (time, expected) in [
        (now + 2 * 365 * DAY, "its certificate was valid until 20"),
        (now - DAY, "its certificate is not valid before 20"),
    ] {
        let mut leader = leader();
        Arc::make_mut(&mut leader.tls).time_provider = Arc::new(Clock(time));
        let error = error(leader, &agent);
        assert!(error.contains(expected), "{error}");
    }

    for time in [now + 2 * 365 * DAY, now - DAY, UNIX_EPOCH] {
        let mut access = testing::access(Kind::Agent);
        Arc::make_mut(&mut access.tls).time_provider = Arc::new(Clock(time));
        let agent = start_agent(access);
        let said = error(leader(), &agent);
        let expected = "by its clock, the certificate of this leader is not valid now";
        assert!(said.contains(expected), "{said}");
        // Unless it is the leader that has not noticed anything.
        let until = now;
        let said = error(Credentials { until, ..leader() }, &agent);
        let expected = "the certificate of this leader was valid until 20";
        assert!(said.contains(expected), "{said}");
    }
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
            agent.read_tls(&mut (&stream).take(1)).unwrap();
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
    for addr in [
        before_it_reads,
        instead_of_an_answer,
        properly,
        within_an_answer,
    ] {
        let error = error_about(&addr);
        assert!(error.contains("closed the connection"), "{error}");
        assert!(error.contains("see its log"), "{error}");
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
    for addr in [addr, speechless] {
        let asked = Instant::now();
        let error = error_about(&addr);
        assert!(error.contains("no answer"), "{error}");
        assert!(asked.elapsed() < Duration::from_secs(20));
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
