//! The leader's connections to its agents: mutual TLS, and peers that are not
//! usable agents.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_distributed::{DistributedCoordinator, DistributedTestResult, HttpNodeClient};
use netanvil_proto::cluster::TestRef;
use netanvil_serve::Access;
use netanvil_test_servers::recording;
use netanvil_types::{RateConfig, TestConfig, TlsConfig};

fn run(
    agent: &str,
    target: &str,
    tls: Option<&TlsConfig>,
) -> Result<DistributedTestResult, String> {
    let config = TestConfig {
        targets: vec![target.to_string()],
        duration: Duration::from_secs(2),
        rate: RateConfig::Static { rps: 50.0 },
        num_cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    };
    let test = TestRef {
        test_id: "test".into(),
        leader_id: "leader".into(),
    };
    let tls = tls.map(|files| netanvil_proto::build_client_config(files).unwrap());
    let client = HttpNodeClient::new(tls, None).unwrap();
    let mut coordinator = DistributedCoordinator::new(client, vec![agent.into()], config, test);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(coordinator.run()).map_err(|e| e.to_string())
}

/// Signs the certificates of the nodes.
struct Authority {
    cert: rcgen::Certificate,
    key: rcgen::KeyPair,
}

impl Authority {
    fn new() -> Self {
        let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        Self { cert, key }
    }

    /// The files of a node that trusts this authority and has a certificate of
    /// it.
    fn node(&self, dir: &Path, name: &str) -> TlsConfig {
        let key = rcgen::KeyPair::generate().unwrap();
        let names = vec![name.to_string(), "127.0.0.1".to_string()];
        let cert = rcgen::CertificateParams::new(names)
            .unwrap()
            .signed_by(&key, &self.cert, &self.key)
            .unwrap();
        let write = |what: &str, content: String| {
            let path = dir.join(format!("{name}-{what}.pem"));
            std::fs::write(&path, content).unwrap();
            path.to_str().unwrap().to_string()
        };
        TlsConfig {
            ca_cert: write("ca", self.cert.pem()),
            cert: write("cert", cert.pem()),
            key: write("key", key.serialize_pem()),
        }
    }
}

#[test]
fn a_test_runs_over_mutual_tls() {
    let dir = tempfile::tempdir().unwrap();
    let authority = Authority::new();
    let tls = authority.node(dir.path(), "agent");
    let access = Access {
        tls: Some(netanvil_proto::build_server_config(&tls).unwrap()),
        trusted_sans: vec!["leader".into()],
        ..Default::default()
    };
    let agent = AgentServer::new("127.0.0.1:0", 1, None, access).unwrap();
    let addr = agent.local_addr().unwrap().to_string();
    std::thread::spawn(move || agent.run());
    let server = recording::http();
    let target = format!("http://{}/", server.addr);

    let stranger = authority.node(dir.path(), "stranger");
    let error = run(&addr, &target, Some(&stranger)).unwrap_err();
    assert!(error.contains("403"), "{error}");
    let error = run(&addr, &target, None).unwrap_err();
    assert!(error.contains("1 of 1 agents"), "{error}");
    assert!(
        error.contains("only accepts TLS") && error.contains("--tls-ca"),
        "{error}"
    );
    assert!(server.requests().is_empty());

    let leader = authority.node(dir.path(), "leader");
    let result = run(&addr, &target, Some(&leader)).unwrap();
    assert_eq!(result.error, None);
    assert_eq!(result.counts.requests, server.requests().len() as u64);
    assert!(result.counts.requests > 50);
}

#[test]
fn a_leader_with_certificates_says_that_an_agent_has_none() {
    let dir = tempfile::tempdir().unwrap();
    let agent = AgentServer::new("127.0.0.1:0", 1, None, Access::default()).unwrap();
    let addr = agent.local_addr().unwrap().to_string();
    std::thread::spawn(move || agent.run());
    let leader = Authority::new().node(dir.path(), "leader");
    let error = run(&addr, "http://127.0.0.1:1/", Some(&leader)).unwrap_err();
    assert!(error.contains("does not seem to use TLS"), "{error}");
}

/// What else its description contains is not known.
#[test]
fn the_version_of_an_agent_comes_first() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.read(&mut [0; 4096]);
            let body = r#"{"protocol_version": 99, "release": "9.9.9", "cores": "many"}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let error = run(&addr, "http://127.0.0.1:1/", None).unwrap_err();
    assert!(error.contains("it runs 9.9.9 with version 99"), "{error}");
}

/// Neither the token nor a command goes where an agent says.
#[test]
fn a_redirect_is_not_followed() {
    let elsewhere = recording::http();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let location = elsewhere.addr;
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.read(&mut [0; 4096]);
            let _ = write!(
                stream,
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{location}/info\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    });
    let error = run(&addr, "http://127.0.0.1:1/", None).unwrap_err();
    assert!(error.contains("307"), "{error}");
    assert!(elsewhere.requests().is_empty());
}

/// It accepts connections, but never says anything.
#[test]
fn a_silent_peer_is_given_up() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || listener.incoming().collect::<Vec<_>>());
    let tls = Authority::new().node(dir.path(), "leader");
    for tls in [None, Some(&tls)] {
        let asked = Instant::now();
        let error = run(&addr, "http://127.0.0.1:1/", tls).unwrap_err();
        assert!(error.contains("no answer"), "{error}");
        assert!(asked.elapsed() < Duration::from_secs(20));
    }
}

#[test]
fn a_peer_that_is_not_an_agent_is_named() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for (i, connection) in listener.incoming().enumerate() {
            let mut connection = connection.unwrap();
            let _ = connection.read(&mut [0; 4096]);
            let status = ["200 OK", "404 Not Found"][i.min(1)];
            let head = format!("HTTP/1.1 {status}\r\nconnection: close\r\n");
            let _ = write!(connection, "{head}content-length: 5\r\n\r\nhello");
        }
    });
    for reason in ["cannot understand the answer", "HTTP status 404"] {
        let error = run(&addr, "http://127.0.0.1:1/", None).unwrap_err();
        assert!(error.contains(reason) && error.contains(&addr), "{error}");
    }
}

/// Whatever listens there must not use up the leader's memory and time.
#[test]
fn an_endless_answer_is_not_read_to_the_end() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (sent_tx, sent_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut connection = listener.accept().unwrap().0;
        let _ = connection.read(&mut [0; 4096]);
        let _ = write!(connection, "HTTP/1.1 200 OK\r\n\r\n[");
        let mut sent = 0;
        while sent < 1 << 30 && connection.write_all(&[b' '; 65536]).is_ok() {
            sent += 65536;
        }
        sent_tx.send(sent).unwrap();
    });
    let error = run(&addr, "http://127.0.0.1:1/", None).unwrap_err();
    assert!(error.contains("the answer is longer than"), "{error}");
    let sent = sent_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    // The rest was on its way.
    assert!(sent < 64 << 20, "{sent}");
}
