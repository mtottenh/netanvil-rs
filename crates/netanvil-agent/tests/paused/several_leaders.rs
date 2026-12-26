//! Agents that several leaders use, one after the other.

use std::collections::BTreeSet;
use std::fs;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use netanvil_agent::testing::Script;
use netanvil_agent::AgentServer;
use netanvil_certs::testing::Machine;
use netanvil_certs::{Ca, ClientFiles, Dir, Places, Scope, ServerFiles};
use netanvil_proto::cluster::*;
use netanvil_serve::{Access, Kind, Port, Serial};
use netanvil_types::{NodeState, PluginConfig, PluginType, RateConfig, TestConfig};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use crate::agent::PausedAgent;

const SECOND: Duration = Duration::from_secs(1);

fn server(tls: Arc<ServerFiles>) -> AgentServer {
    let access = Access {
        tls,
        allowed_hosts: Vec::new(),
    };
    AgentServer::new("127.0.0.1:0", 1, None, access).unwrap()
}

fn start_agent(tls: Arc<ServerFiles>) -> PausedAgent {
    PausedAgent::start(server(tls), Script::default())
}

struct Leader<'a> {
    files: Arc<ClientFiles>,
    agent: &'a PausedAgent,
    serial: Serial,
}

impl<'a> Leader<'a> {
    fn new(machine: &Machine, name: &str, agent: &'a PausedAgent) -> Self {
        let (files, caller) = machine.somebody(Port::Agent, Kind::Leader, name);
        Self {
            files,
            agent,
            serial: caller.who().serial.clone(),
        }
    }

    fn send<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<T, String> {
        let (status, body) = self.agent.send(&*self.files, "POST", path, body);
        match status {
            200 => Ok(serde_json::from_value(body).unwrap()),
            _ => Err(format!("{status} {}", body["error"].as_str().unwrap())),
        }
    }

    fn info(&self) -> NodeDescription {
        let (status, body, took) = self.agent.request(&*self.files, "GET", "/info", None);
        assert_eq!((status, took), (200, Duration::ZERO));
        let info = NodeDescription::read(&body).unwrap();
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

    /// End a test, which frees the agent at once: its target has answered every
    /// request by then.
    fn stop(&self, id: &str) {
        let request = ReportRequest {
            test: test(id),
            heard_ms: 0,
            details: None,
        };
        self.send::<Value>("/cluster/stop", &request).unwrap();
        assert!(self.is_free());
    }

    fn is_free(&self) -> bool {
        self.info().node.state == NodeState::Idle
    }
}

fn test(id: &str) -> TestRef {
    TestRef {
        test_id: id.into(),
        leader_id: "l".into(),
    }
}

fn config() -> TestConfig {
    TestConfig {
        targets: vec!["http://127.0.0.1:9/".into()],
        duration: 60 * SECOND,
        rate: RateConfig::Static { rps: 1.0 },
        cores: 1,
        control_interval: SECOND,
        ..Default::default()
    }
}

/// A test as it is written down, which is how two of them can be compared.
fn written(config: &TestConfig) -> Value {
    serde_json::to_value(config).unwrap()
}

fn with_plugin() -> TestConfig {
    let source = "function generate() return { method = 'GET', url = 'http://127.0.0.1:1/' } end";
    TestConfig {
        plugin: Some(PluginConfig {
            plugin_type: PluginType::Lua,
            source: source.into(),
            limits: Default::default(),
        }),
        ..config()
    }
}

/// Whoever has a copy of a leader's key looks like that leader, except that this one
/// does not know the test, nor what the agent calls that.
#[test]
fn an_agent_tells_who_has_used_it_before() {
    let machine = Machine::new();
    let agent = start_agent(machine.server(Kind::Agent));
    let [first, second] = ["first", "second"].map(|name| Leader::new(&machine, name, &agent));
    let here: IpAddr = "127.0.0.1".parse().unwrap();
    // How long ago a use was is at least what the clock of the test says. The
    // agent also asks the clock of the machine, which goes on while it sleeps,
    // and on which this test takes far less than the minute between two uses
    // here. Each second of it costs the agent a look at its certificates.
    let is_by = |said: &LastUse, leader: &Leader, name: &str, test: Option<TestRef>, ago| {
        assert_eq!((said.leader.as_str(), &said.test), (name, &test));
        assert_eq!(said.serial, leader.serial.to_string());
        assert_eq!([said.address, said.your_address], [here; 2]);
        assert_eq!(Duration::from_millis(said.ago_ms), ago);
    };
    assert_eq!(first.info().last_uses, []);
    let between = 60 * SECOND;
    // The test that is started by hand below is still running when it is stopped.
    let config = TestConfig {
        duration: 3600 * SECOND,
        ..config()
    };
    let t = first.use_agent("t", &config).unwrap();
    assert_eq!(t.last_use, None);
    assert_eq!(second.uses(), [t.use_id.as_str()]);
    agent.sleep(between);
    is_by(
        &second.info().last_uses[0],
        &first,
        "first",
        Some(test("t")),
        between,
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
    agent.sleep(between);
    first.send::<Value>("/test/start", &config).unwrap();
    agent.sleep(between);
    let uses = second.info().last_uses;
    is_by(&uses[0], &first, "first", None, between);
    is_by(&uses[1], &second, "second", Some(test("u")), 2 * between);
    let [by_hand, second_last] = &second.uses()[..] else {
        panic!("{uses:?}");
    };
    assert_eq!(second_last, &u.use_id);
    first.send::<Value>("/stop", &json!({})).unwrap();
    assert!(first.is_free());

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
    // The agent has passed every test on that it has accepted, and no other.
    let passed_on = agent.runner.tests();
    let passed_on = passed_on.iter().map(|test| written(&test.config));
    assert_eq!(passed_on.collect::<Vec<_>>(), vec![written(&config); 5]);
}

#[test]
fn an_agent_does_not_remember_everybody() {
    let machine = Machine::new();
    let agent = start_agent(machine.server(Kind::Agent));
    let config = config();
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
    let another = agent.another(server(machine.server(Kind::Agent)), Script::default());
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
///
/// The agent decides that before it passes a test on to what runs it, which
/// here runs no plugin at all.
#[test]
fn an_agent_beside_a_leader_runs_no_plugins() {
    let machine = Machine::new();
    let tmp = tempfile::tempdir().unwrap();
    let cluster = cluster(&tmp);
    let agent = start_agent(machine.server_beside(Kind::Agent, &[&cluster]));
    let leader = Leader::new(&machine, "leader1", &agent);
    let [plain, plugin] = [config(), with_plugin()];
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
    assert!(agent.runner.tests().is_empty());
    // The keys of the try-out are of no use for others, and they are all there.
    assert!(machine.dir().key(Kind::Leader).exists());
    assert_eq!(leader.prepare("plugin", &plugin), Ok(None));
    leader.stop("plugin");

    fs::write(cluster.key(Kind::Leader), "").unwrap();
    assert!(leader.prepare("plugin2", &plugin).is_err());
    // Other tests are only numbers and addresses.
    assert!(leader.prepare("plain", &plain).is_ok());
    leader.stop("plain");
    let passed_on = agent.runner.tests();
    let passed_on = passed_on.iter().map(|test| written(&test.config));
    assert_eq!(
        passed_on.collect::<Vec<_>>(),
        [&plugin, &plain].map(written)
    );
}
