//! What an agent believes, tells and refuses if several machines control it, one of
//! which could have fallen into the wrong hands.

use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_certs::testing::Machine;
use netanvil_certs::{ClientFiles, ServerFiles};
use netanvil_proto::cluster::*;
use netanvil_serve::{Access, ClientTls, Kind, Port, Serial};
use netanvil_test_servers::recording;
use netanvil_types::{Placement, RateConfig, TestConfig};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

const SECOND: Duration = Duration::from_secs(1);

fn start_agent(tls: Arc<ServerFiles>) -> String {
    let access = Access {
        tls,
        allowed_hosts: Vec::new(),
    };
    let server = AgentServer::new("127.0.0.1:0", 1, None, access).unwrap();
    let url = format!("https://{}", server.local_addr().unwrap());
    std::thread::spawn(move || server.run());
    url
}

struct Leader {
    client: reqwest::blocking::Client,
    agent: String,
    serial: Serial,
}

impl Leader {
    fn new(machine: &Machine, name: &str, agent: &str) -> Self {
        let (files, caller) = machine.somebody(Port::Agent, Kind::Leader, name);
        Self {
            client: client(&files),
            agent: agent.into(),
            serial: caller.who().serial.clone(),
        }
    }

    fn send<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<T, String> {
        let request = self.client.post(format!("{}{path}", self.agent)).json(body);
        let answer = request.send().map_err(|e| format!("{e:?}"))?;
        let status = answer.status().as_u16();
        let body: Value = answer.json().unwrap();
        match status {
            200 => Ok(serde_json::from_value(body).unwrap()),
            _ => Err(format!("{status} {}", body["error"].as_str().unwrap())),
        }
    }

    fn info(&self) -> NodeDescription {
        let answer = self.client.get(format!("{}/info", self.agent)).send();
        answer.unwrap().json().unwrap()
    }

    fn prepare(&self, id: &str, config: &TestConfig) -> Result<(), String> {
        let request = PrepareRequest {
            protocol_version: PROTOCOL_VERSION,
            release: RELEASE.into(),
            test: test(id),
            lease_ms: 3000,
            config: config.clone(),
            planned_load: config.planned_load(),
        };
        self.send::<Value>("/cluster/prepare", &request).map(drop)
    }

    fn report(&self, id: &str, heard_ms: u64) -> Result<TestReport, String> {
        let test = test(id);
        self.send("/cluster/report", &ReportRequest { test, heard_ms })
    }

    fn start(&self, id: &str) {
        let start = || {
            let rate = RateRequest {
                test: test(id),
                seq: 1,
                rps: 20.0,
                max_requests: None,
                heard_ms: 0,
            };
            let placement = Placement::alone(1);
            self.send::<Value>("/cluster/start", &StartRequest { rate, placement })
        };
        until("the test is ready", || start().is_ok());
    }

    fn is_free(&self) -> bool {
        self.info().node.state == netanvil_types::NodeState::Idle
    }

    fn revoked(&self, lists: &str) -> Result<RevocationLists, String> {
        let lists = lists.into();
        let answer: RevokedAnswer = self.send("/cluster/revoked", &RevokedRequest { lists })?;
        Ok(answer.revocation_lists)
    }
}

fn client(files: &ClientFiles) -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .use_preconfigured_tls((*files.config()).clone())
        .no_proxy()
        .build()
        .unwrap()
}

fn until(what: &str, mut is_so: impl FnMut() -> bool) {
    let deadline = Instant::now() + 30 * SECOND;
    while !is_so() {
        assert!(Instant::now() < deadline, "not yet: {what}");
        std::thread::sleep(SECOND / 20);
    }
}

fn test(id: &str) -> TestRef {
    TestRef {
        test_id: id.into(),
        leader_id: "l".into(),
    }
}

fn config(target: &str) -> TestConfig {
    TestConfig {
        targets: vec![format!("http://{target}/")],
        duration: 60 * SECOND,
        rate: RateConfig::Static { rps: 1.0 },
        num_cores: 1,
        control_interval: SECOND,
        ..Default::default()
    }
}

/// The list comes from the other leader, while the test of the first one runs. Whose
/// certificate is on it cannot control anything any more, and so its test ends.
#[test]
fn a_revoked_leader_loses_the_agent() {
    let machine = Machine::new();
    let lists = machine.dir().revoked();
    let before = fs::read_to_string(&lists).unwrap();
    let agent = start_agent(machine.server(Kind::Agent));
    let [first, second] = ["first", "second"].map(|name| Leader::new(&machine, name, &agent));
    let numbers = |lists: RevocationLists| -> Vec<_> {
        lists.into_iter().map(|list| list.number.unwrap()).collect()
    };
    let known = numbers(second.info().revocation_lists);

    let ca = machine.dir().ca().unwrap();
    let revoked = [first.serial.clone()];
    machine.dir().revoke(&ca, &revoked, machine.now()).unwrap();
    let after = fs::read_to_string(&lists).unwrap();
    fs::write(&lists, &before).unwrap();

    let server = recording::http();
    let target = server.addr.to_string();
    first.prepare("t", &config(&target)).unwrap();
    first.start("t");
    until("load", || !server.requests().is_empty());

    // Whoever has the certificate of a leader could try that.
    let other = Machine::new();
    other.revoke(Kind::Leader);
    let of_another_ca = fs::read_to_string(other.dir().revoked()).unwrap();
    assert_eq!(numbers(second.revoked(&of_another_ca).unwrap()), known);
    let broken = after.replace("-----END", "AAAA\n-----END");
    let too_long = " ".repeat(1024 * 1024) + after.as_str();
    for (wrong, why) in [(broken, "400 "), (too_long, "1048576 bytes at most")] {
        let error = second.revoked(&wrong).unwrap_err();
        assert!(error.contains(why), "{error}");
        assert_eq!(numbers(second.info().revocation_lists), known);
    }
    let heard = first.report("t", 0).unwrap().at_ms;

    let new = numbers(second.revoked(&after).unwrap());
    assert_ne!(new, known);
    assert_eq!(numbers(second.info().revocation_lists), new);
    let error = first.report("t", heard).unwrap_err();
    assert!(
        error.contains("403") && error.contains("revoked"),
        "{error}"
    );
    assert_eq!(fs::read_to_string(&lists).unwrap(), after);

    // Nobody can control that test any more.
    until("the lease has ended", || second.is_free());
    let sent = server.requests().len();
    std::thread::sleep(SECOND);
    assert_eq!(server.requests().len(), sent);
    second.prepare("u", &config(&target)).unwrap();
    // An older one does not help the first one.
    assert_eq!(numbers(second.revoked(&before).unwrap()), new);
    let error = first.report("u", 0).unwrap_err();
    assert!(error.contains("CertificateRevoked"), "{error}");
}
