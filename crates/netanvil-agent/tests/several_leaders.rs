//! What an agent believes, tells and refuses if several machines control it, one of
//! which could have fallen into the wrong hands.

use std::collections::BTreeSet;
use std::fs;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_certs::testing::{self, Machine, OpenCa};
use netanvil_certs::{Ca, ClientFiles, Dir, Places, Scope, ServerFiles};
use netanvil_proto::cluster::*;
use netanvil_serve::{Access, Caller, ClientTls, Kind, Port, Serial, ServerTls};
use netanvil_test_servers::{json, recording};
use netanvil_types::{Placement, PluginConfig, PluginType, RateConfig, TestConfig};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

const SECOND: Duration = Duration::from_secs(1);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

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
        Self::with(machine.somebody(Port::Agent, Kind::Leader, name), agent)
    }

    fn of(ca: &OpenCa, machine: &Machine, name: &str, agent: &str) -> Self {
        Self::with(
            machine.somebody_of(ca, Port::Agent, Kind::Leader, name),
            agent,
        )
    }

    fn with((files, caller): (Arc<ClientFiles>, Caller), agent: &str) -> Self {
        Self {
            client: client(&files).build().unwrap(),
            agent: agent.into(),
            serial: caller.who().serial.clone(),
        }
    }

    /// Take back its certificate. Returns the list that says so, and leaves the one that
    /// the machine has as it is.
    fn list_with_it(&self, machine: &Machine) -> String {
        let lists = machine.dir().revoked();
        let before = fs::read_to_string(&lists).unwrap();
        let ca = machine.dir().ca().unwrap();
        let revoked = [self.serial.clone()];
        machine.dir().revoke(&ca, &revoked, machine.now()).unwrap();
        let after = fs::read_to_string(&lists).unwrap();
        fs::write(&lists, before).unwrap();
        after
    }

    fn send<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<T, String> {
        let request = self.client.post(format!("{}{path}", self.agent)).json(body);
        let answer = request.send().map_err(|e| format!("{e:?}"))?;
        let status = answer.status().as_u16();
        let body: Value = json::read(answer.text().unwrap()).unwrap();
        match status {
            200 => Ok(serde_json::from_value(body).unwrap()),
            _ => Err(format!("{status} {}", body["error"].as_str().unwrap())),
        }
    }

    fn info(&self) -> NodeDescription {
        let answer = self.client.get(format!("{}/info", self.agent)).send();
        let info = NodeDescription::read(&answer.unwrap().bytes().unwrap()).unwrap();
        // Leaders have no use for an agent that says more.
        assert_eq!(info.check(), Ok(()));
        info
    }

    /// The IDs of the last uses, the latest first.
    fn uses(&self) -> Vec<String> {
        let uses = self.info().last_uses.into_iter();
        uses.map(|used| used.id).collect()
    }

    fn prepare(&self, id: &str, config: &TestConfig) -> Result<Option<LastUse>, String> {
        Ok(self.use_agent(id, config)?.last_use)
    }

    fn use_agent(&self, id: &str, config: &TestConfig) -> Result<PrepareAnswer, String> {
        let request = PrepareRequest {
            protocol_version: PROTOCOL_VERSION,
            release: RELEASE.into(),
            test: test(id),
            // So long that no test here ends because of it.
            lease_ms: 3_600_000,
            config: config.clone(),
            planned_load: config.planned_load(),
        };
        self.send("/cluster/prepare", &request)
    }

    fn report(&self, id: &str, heard_ms: u64) -> Result<TestReport, String> {
        let request = ReportRequest {
            test: test(id),
            heard_ms,
            details: None,
        };
        self.send("/cluster/report", &request)
    }

    fn start(&self, id: &str) {
        let start = || {
            let (rate, placement) = (rate(id, 1), Placement::alone(1));
            self.send::<Value>("/cluster/start", &StartRequest { rate, placement })
        };
        until("the test is ready", || start().is_ok());
    }

    /// End a test, and wait until the agent is free.
    fn stop(&self, id: &str) {
        let request = ReportRequest {
            test: test(id),
            heard_ms: 0,
            details: None,
        };
        self.send::<Value>("/cluster/stop", &request).unwrap();
        until("the agent is free", || self.is_free());
    }

    fn is_free(&self) -> bool {
        self.info().node.state == netanvil_types::NodeState::Idle
    }

    fn revoked(&self, lists: &str) -> Result<RevocationLists, String> {
        self.revoked_during(None, lists)
    }

    /// The same from a leader that is running a test there.
    fn revoked_during(&self, id: Option<&str>, lists: &str) -> Result<RevocationLists, String> {
        let (test, lists) = (id.map(test), lists.into());
        let answer: RevokedAnswer =
            self.send("/cluster/revoked", &RevokedRequest { test, lists })?;
        Ok(answer.revocation_lists)
    }

    /// Why the agent has ended the latest test.
    fn why_it_ended(&self) -> String {
        let answer = self
            .client
            .get(format!("{}/test/result", self.agent))
            .send();
        let answer = answer.unwrap();
        assert_eq!(answer.status(), 404);
        let body: Value = json::read(answer.text().unwrap()).unwrap();
        body["error"].as_str().unwrap().into()
    }
}

fn client(files: &ClientFiles) -> reqwest::blocking::ClientBuilder {
    reqwest::blocking::Client::builder()
        .use_preconfigured_tls((*files.config()).clone())
        .no_proxy()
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

fn rate(id: &str, seq: u64) -> RateRequest {
    RateRequest {
        test: test(id),
        seq,
        rps: 20.0,
        max_requests: None,
        heard_ms: 0,
    }
}

fn config(target: &str) -> TestConfig {
    TestConfig {
        targets: vec![format!("http://{target}/")],
        duration: 60 * SECOND,
        rate: RateConfig::Static { rps: 1.0 },
        cores: 1,
        control_interval: SECOND,
        ..Default::default()
    }
}

fn with_plugin(target: &str) -> TestConfig {
    let source = "function generate() return { method = 'GET', url = 'http://127.0.0.1:1/' } end";
    TestConfig {
        plugin: Some(PluginConfig {
            plugin_type: PluginType::Lua,
            source: source.into(),
            limits: Default::default(),
        }),
        ..config(target)
    }
}

/// The list comes from the other leader, while the test of the first one runs.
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
    let after = first.list_with_it(&machine);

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

    // Nobody can control that test any more, so the next leader gets the agent.
    second.prepare("u", &config(&target)).unwrap();
    let sent = server.requests().len();
    std::thread::sleep(SECOND);
    assert_eq!(server.requests().len(), sent);
    // An older one does not help the first one.
    assert_eq!(numbers(second.revoked(&before).unwrap()), new);
    let error = first.report("u", 0).unwrap_err();
    assert!(error.contains("CertificateRevoked"), "{error}");
}

/// In a company, there often is another CA between the one that everybody trusts and the
/// certificates. An agent gets to know it when somebody shows it.
#[test]
fn a_leader_brings_the_list_of_the_ca_between_too() {
    let machine = Machine::new();
    let agent = start_agent(machine.server(Kind::Agent));
    let ca = machine.ca_between("operations");
    let [first, second] = ["first", "second"].map(|name| Leader::of(&ca, &machine, name, &agent));
    let numbers = |lists: RevocationLists| -> Vec<_> {
        let lists = lists.into_iter();
        lists.map(|list| (list.ca, list.number)).collect()
    };
    let known = numbers(second.info().revocation_lists);
    let of_between = |number: Option<&str>| ("CN=operations".into(), number.map(String::from));
    assert_eq!((known.len(), &known[1]), (2, &of_between(None)));

    // That the other one has revoked something says nothing about these.
    let of_root = Leader::new(&machine, "third", &agent).list_with_it(&machine);
    let new = numbers(second.revoked(&of_root).unwrap());
    assert_ne!(new[0], known[0]);
    assert_eq!(new[1], of_between(None));
    first.prepare("t", &config("127.0.0.1:1")).unwrap();

    let list = ca.list(7, std::slice::from_ref(&first.serial));
    let newest = numbers(second.revoked(&list).unwrap());
    assert_eq!(newest, [new[0].clone(), of_between(Some("7"))]);
    let error = first.report("t", 0).unwrap_err();
    assert!(
        error.contains("403") && error.contains("revoked"),
        "{error}"
    );
    second.prepare("u", &config("127.0.0.1:1")).unwrap();
    // It is nobody else's business.
    let another = Leader::new(&machine, "another", &agent);
    assert_eq!(numbers(another.info().revocation_lists), newest[..1]);
}

/// A leader can have begun with a command before that.
#[test]
fn a_revoked_leader_cannot_even_end_a_command() {
    let machine = Machine::new();
    let agent = start_agent(machine.server(Kind::Agent));
    let other = Leader::new(&machine, "other", &agent);
    let (files, caller) = machine.somebody(Port::Agent, Kind::Leader, "revoked");
    let config = config("127.0.0.1:1");
    let prepare = PrepareRequest {
        protocol_version: PROTOCOL_VERSION,
        release: RELEASE.into(),
        test: test("t"),
        lease_ms: 3000,
        config: config.clone(),
        planned_load: config.planned_load(),
    };
    let commands = [
        ("/test/start", serde_json::to_string(&config).unwrap()),
        ("/cluster/prepare", serde_json::to_string(&prepare).unwrap()),
    ];
    let addr = agent.strip_prefix("https://").unwrap();
    let begun = commands.map(|(path, body)| {
        let mut stream = testing::connect(addr, &*files, 20 * SECOND);
        testing::begin(&mut stream, &format!("POST {path}"), body.len());
        (stream, body)
    });

    let ca = machine.dir().ca().unwrap();
    let revoked = [caller.who().serial.clone()];
    machine.dir().revoke(&ca, &revoked, machine.now()).unwrap();
    let list = fs::read_to_string(machine.dir().revoked()).unwrap();
    // A real one can be as long, unlike other commands.
    let list = format!("{list}{}", "\n".repeat(100_000));
    other.revoked(&list).unwrap();
    for (mut stream, body) in begun {
        let answer = testing::ask(&mut stream, &body);
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        assert!(
            answer.contains("your certificate has been revoked"),
            "{answer}"
        );
    }
    assert_eq!(other.info().last_uses, []);
}

/// How a test can go on without its leader.
#[derive(Debug, Clone, Copy)]
enum Test {
    /// Its lease is long.
    OfLeader,
    /// Nobody has to confirm anything.
    ByHand,
    /// It waits for the answer to a request, for as long as its leader wants.
    Draining,
}

/// Whoever has the key of a leader chooses all of that, so nothing of it counts any more
/// when somebody has taken the certificate back.
#[test]
fn no_test_outlasts_the_certificate_of_its_leader() {
    let revoke = |machine: &Machine, thief: &Leader, other: &Leader| {
        other.revoked(&thief.list_with_it(machine)).unwrap();
    };
    let put_there = |machine: &Machine, thief: &Leader, _: &Leader| {
        let list = thief.list_with_it(machine);
        fs::write(machine.dir().revoked(), list).unwrap();
    };
    type TakenBack = fn(&Machine, &Leader, &Leader);
    for (kind, taken_back) in [
        (Test::OfLeader, revoke as TakenBack),
        (Test::ByHand, revoke),
        (Test::Draining, revoke),
        (Test::OfLeader, put_there),
        (Test::ByHand, put_there),
    ] {
        let machine = Machine::new();
        let tls = machine.server(Kind::Agent);
        let agent = start_agent(tls.clone());
        let [thief, other] = ["leader1", "leader2"].map(|name| Leader::new(&machine, name, &agent));
        let (server, _answers) = recording::http_held_back();
        let config = TestConfig {
            drain_timeout: Some(3600 * SECOND),
            ..config(&server.addr.to_string())
        };
        match kind {
            Test::ByHand => drop(thief.send::<Value>("/test/start", &config).unwrap()),
            _ => {
                thief.prepare("t", &config).unwrap();
                thief.start("t");
            }
        }
        until("load", || !server.requests().is_empty());
        if let Test::Draining = kind {
            thief.report("t", 0).unwrap();
            let stop = ReportRequest {
                test: test("t"),
                heard_ms: 0,
                details: None,
            };
            thief.send::<Value>("/cluster/stop", &stop).unwrap();
            assert!(!other.is_free());
        }

        taken_back(&machine, &thief, &other);
        tls.refresh();
        until("the agent is free", || other.is_free());
        let error = other.why_it_ended();
        for part in [
            "its leader \"leader1\" (serial",
            &thief.serial.to_string(),
            "your certificate has been revoked",
        ] {
            assert!(error.contains(part), "{kind:?}: {error}");
        }
        let sent = server.requests().len();
        std::thread::sleep(SECOND);
        assert_eq!(server.requests().len(), sent, "{kind:?}");
    }
}

/// Nobody renews the certificate for a test that was started by hand.
#[test]
fn a_test_ends_with_the_time_of_a_certificate() {
    let machine = Machine::new();
    let agent = start_agent(machine.server(Kind::Agent));
    let leader = Leader {
        client: client(&machine.client(Kind::Leader, Kind::Agent))
            .build()
            .unwrap(),
        ..Leader::new(&machine, "any", &agent)
    };
    leader
        .send::<Value>("/test/start", &config("127.0.0.1:1"))
        .unwrap();
    machine.wait(89 * DAY);
    std::thread::sleep(2 * SECOND);
    assert!(!leader.is_free());
    machine.wait(2 * DAY);
    let other = Leader::new(&machine, "leader2", &agent);
    until("the agent is free", || other.is_free());
    let error = other.why_it_ended();
    assert!(
        error.contains("your certificate was valid until"),
        "{error}"
    );
}

/// It may have got the new one because somebody has a copy of the old one. Then the list
/// comes to the agent as soon as the leader has both.
#[test]
fn a_leader_with_a_new_certificate_keeps_its_test() {
    type Command = fn(&Leader);
    let report: Command = |leader| drop(leader.report("t", 0).unwrap());
    let change_rate: Command = |leader| {
        let done = leader.send::<Value>("/cluster/rate", &rate("t", 2));
        done.unwrap();
    };
    // As a leader does that has got no answer.
    let prepare_again: Command =
        |leader| drop(leader.prepare("t", &config("127.0.0.1:1")).unwrap());
    for (with_new, with_old, brings_it, goes_on) in [
        // It says so with the list itself, or with a command before that, whoever still uses
        // the old one.
        (None, None, true, true),
        (Some(report), None, false, true),
        (Some(change_rate), None, false, true),
        (Some(prepare_again), None, false, true),
        (Some(report), Some(report), false, true),
        // The agent cannot know that there is another certificate.
        (None, Some(report), false, false),
    ] {
        let machine = Machine::new();
        let agent = start_agent(machine.server(Kind::Agent));
        let [old, new] = [(); 2].map(|()| Leader::new(&machine, "leader1", &agent));
        old.prepare("t", &config("127.0.0.1:1")).unwrap();
        old.start("t");
        for (leader, command) in [(&new, with_new), (&old, with_old)] {
            if let Some(command) = command {
                command(leader);
            }
        }
        let list = old.list_with_it(&machine);
        new.revoked_during(brings_it.then_some("t"), &list).unwrap();
        std::thread::sleep(2 * SECOND);
        assert_eq!(
            !new.is_free(),
            goes_on,
            "{with_new:?} {with_old:?} {brings_it}"
        );
    }
}

/// Otherwise somebody with the certificate of a leader could make the answers of the agent
/// so long that no other leader reads them, and so none could take that certificate away.
#[test]
fn an_agent_only_passes_on_what_is_short() {
    let machine = Machine::new();
    let agent = start_agent(machine.server(Kind::Agent));
    let leader = Leader::new(&machine, "leader1", &agent);
    let config = config("127.0.0.1:1");
    for odd in ["", "a b", "a\nb", "\u{e4}", &"x".repeat(129)] {
        let error = leader.prepare(odd, &config).unwrap_err();
        assert!(error.starts_with("400 the ID of a test"), "{error}");
        assert_eq!(leader.info().last_uses, []);
    }
    let longest = "x".repeat(128);
    assert_eq!(leader.prepare(&longest, &config), Ok(None));
    leader.stop(&longest);

    // There is no limit for the name of a CA.
    let name = "\u{1f980}".repeat(2000);
    let ca = machine.ca_between(&name);
    let leader = Leader::of(&ca, &machine, "leader2", &agent);
    let of_ca = leader.info().revocation_lists.pop().unwrap();
    assert!(of_ca.ca.ends_with(&"\u{1f980}".repeat(200)), "{of_ca:?}");
}

/// Whoever has a copy of a leader's key looks like that leader, except that this one
/// does not know the test, nor what the agent calls that.
#[test]
fn an_agent_tells_who_has_used_it_before() {
    let machine = Machine::new();
    let agent = start_agent(machine.server(Kind::Agent));
    let [first, second] = ["first", "second"].map(|name| Leader::new(&machine, name, &agent));
    let here: IpAddr = "127.0.0.1".parse().unwrap();
    let is_by = |said: &LastUse, leader: &Leader, name: &str, test: Option<TestRef>| {
        assert_eq!((said.leader.as_str(), &said.test), (name, &test));
        assert_eq!(said.serial, leader.serial.to_string());
        assert_eq!([said.address, said.your_address], [here; 2]);
        assert!(said.ago_ms < 60_000);
    };
    assert_eq!(first.info().last_uses, []);
    let config = config("127.0.0.1:1");
    let t = first.use_agent("t", &config).unwrap();
    assert_eq!(t.last_use, None);
    assert_eq!(second.uses(), [t.use_id.as_str()]);
    is_by(
        &second.info().last_uses[0],
        &first,
        "first",
        Some(test("t")),
    );
    // A command that is repeated is no other use.
    assert_eq!(first.use_agent("t", &config).unwrap().use_id, t.use_id);
    // Nor is one that is refused.
    let refused = second.prepare("u", &config).unwrap_err();
    assert!(refused.contains("busy with test t"), "{refused}");
    assert_eq!(second.uses(), [t.use_id.as_str()]);
    first.stop("t");

    // One leader cannot make another one forget what was done with its name.
    let u = second.use_agent("u", &config).unwrap();
    assert_eq!(u.last_use, None);
    assert_eq!(first.uses(), [&*u.use_id, &*t.use_id]);
    second.stop("u");
    first.send::<Value>("/test/start", &config).unwrap();
    let uses = second.info().last_uses;
    is_by(&uses[0], &first, "first", None);
    is_by(&uses[1], &second, "second", Some(test("u")));
    let [by_hand, second_last] = &second.uses()[..] else {
        panic!("{uses:?}");
    };
    assert_eq!(second_last, &u.use_id);
    first.send::<Value>("/stop", &json!({})).unwrap();
    until("the agent is free", || first.is_free());

    let v = second.use_agent("v", &config).unwrap();
    assert_eq!(v.last_use.unwrap().id, u.use_id);
    second.stop("v");
    // The answer may have been lost.
    for _ in 0..2 {
        let w = first.use_agent("w", &config).unwrap();
        assert_eq!(&w.last_use.unwrap().id, by_hand);
        assert_eq!(first.uses(), [w.use_id, v.use_id.clone()]);
    }
    first.stop("w");
}

/// That is how a leader recognises what it has done itself, if it stores nothing.
#[test]
fn an_agent_tells_a_leader_which_address_it_has() {
    let machine = Machine::new();
    let agent = start_agent(machine.server(Kind::Agent));
    let [here, there]: [IpAddr; 2] = ["127.0.0.1", "127.0.0.2"].map(|ip| ip.parse().unwrap());
    let from = |address| {
        let mut leader = Leader::new(&machine, "leader1", &agent);
        let files = machine.somebody(Port::Agent, Kind::Leader, "leader1").0;
        leader.client = client(&files).local_address(address).build().unwrap();
        leader
    };
    let used = from(here);
    used.prepare("t", &config("127.0.0.1:1")).unwrap();
    used.stop("t");
    let expected = [here, there];
    let addresses = |last: LastUse| [last.address, last.your_address];
    let again = from(there);
    assert_eq!(addresses(again.info().last_uses.remove(0)), expected);
    let last = again.prepare("u", &config("127.0.0.1:1")).unwrap();
    assert_eq!(addresses(last.unwrap()), expected);
    again.stop("u");
}

#[test]
fn an_agent_does_not_remember_everybody() {
    let machine = Machine::new();
    let agent = start_agent(machine.server(Kind::Agent));
    let config = config("127.0.0.1:1");
    let uses = (0..MAX_LEADERS + 2).map(|i| {
        let leader = Leader::new(&machine, &format!("leader{i}"), &agent);
        let id = format!("t{i}");
        let used = leader.use_agent(&id, &config).unwrap();
        leader.stop(&id);
        used.use_id
    });
    let mut uses: Vec<String> = uses.collect();
    uses.reverse();
    let other = Leader::new(&machine, "other", &agent);
    assert_eq!(other.uses(), uses[..MAX_LEADERS]);

    // Each has another ID, also on other agents, as an address can change.
    let another = start_agent(machine.server(Kind::Agent));
    let leader = Leader::new(&machine, "leader0", &another);
    uses.push(leader.use_agent("t0", &config).unwrap().use_id);
    let different: BTreeSet<_> = uses.iter().collect();
    assert_eq!(different.len(), uses.len());
}

fn cluster(tmp: &tempfile::TempDir) -> Dir {
    let places = Places::new(Some(tmp.path().join("cluster"))).unwrap();
    let dir = places.for_new_files().unwrap();
    let now = std::time::SystemTime::now();
    let ca = Ca::new(Scope::Cluster, now).unwrap();
    dir.init(&ca, &[Kind::Leader], now).unwrap();
    dir
}

/// Plugins are code of somebody else. If one got out of its limits, it should not find
/// a key that controls every agent.
#[test]
fn an_agent_beside_a_leader_runs_no_plugins() {
    let machine = Machine::new();
    let tmp = tempfile::tempdir().unwrap();
    let cluster = cluster(&tmp);
    let agent = start_agent(machine.server_beside(Kind::Agent, &[&cluster]));
    let leader = Leader::new(&machine, "leader1", &agent);
    let [plain, plugin] = [config, with_plugin].map(|config| config("127.0.0.1:1"));
    for key in [cluster.of_ca().join("ca.key"), cluster.key(Kind::Leader)] {
        let by_hand = leader.send::<Value>("/test/start", &plugin).map(drop);
        let of_leader = leader.prepare("t", &plugin).map(drop);
        for refused in [by_hand, of_leader] {
            let error = refused.unwrap_err();
            assert!(error.contains("runs no plugins"), "{error}");
            assert!(error.contains("AN AGENT BESIDE A LEADER"), "{error}");
        }
        assert_eq!(leader.info().last_uses, []);
        fs::remove_file(key).unwrap();
    }
    // The keys of the try-out are of no use for others, and they are all there.
    assert!(machine.dir().key(Kind::Leader).exists());
    assert_eq!(leader.prepare("plugin", &plugin), Ok(None));
    leader.stop("plugin");

    fs::write(cluster.key(Kind::Leader), "").unwrap();
    assert!(leader.prepare("plugin2", &plugin).is_err());
    // Other tests are only numbers and addresses.
    assert!(leader.prepare("plain", &plain).is_ok());
    leader.stop("plain");
}

/// Each time, as a key can come later.
#[test]
fn a_service_looks_for_keys_whenever_there_is_a_plugin() {
    let machine = Machine::new();
    let tmp = tempfile::tempdir().unwrap();
    let cluster = cluster(&tmp);
    let agent = machine.server_beside(Kind::Agent, &[&cluster]);
    let key = cluster.key(Kind::Leader);
    fs::remove_file(cluster.of_ca().join("ca.key")).unwrap();
    let content = fs::read(&key).unwrap();
    for _ in 0..2 {
        let why = agent.may_run_code().unwrap_err();
        assert!(why.contains(key.to_str().unwrap()), "{why}");
        fs::remove_file(&key).unwrap();
        assert_eq!(agent.may_run_code(), Ok(()));
        fs::write(&key, &content).unwrap();
    }
}
