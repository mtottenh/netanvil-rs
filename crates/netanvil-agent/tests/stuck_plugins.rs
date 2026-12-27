//! Plugins that cannot be interrupted. This file has a single test, because
//! their threads count for the whole process and keep running until its end.

use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_certs::testing;
use netanvil_proto::cluster::{PrepareRequest, TestRef, PROTOCOL_VERSION, RELEASE};
use netanvil_serve::{ClientTls, Kind};
use netanvil_test_servers::json;
use netanvil_types::{PluginConfig, PluginLimits, PluginType, RateConfig, TestConfig};
use serde_json::Value;

struct Agent {
    url: String,
    client: reqwest::blocking::Client,
    /// For everybody.
    health: String,
}

impl Agent {
    fn start() -> Self {
        let access = testing::access(Kind::Agent);
        let mut server = AgentServer::new("127.0.0.1:0", 1, None, access).unwrap();
        server.set_start_timeout(Duration::from_millis(1500));
        let url = format!("https://{}", server.local_addr().unwrap());
        let health = server.serve_health("127.0.0.1:0".parse().unwrap());
        let health = format!("http://{}/health", health.unwrap());
        std::thread::spawn(move || server.run());
        let certificate = testing::client(Kind::Leader, Kind::Agent);
        let client = reqwest::blocking::Client::builder()
            .use_preconfigured_tls((*certificate.config()).clone())
            .no_proxy()
            .timeout(Duration::from_secs(60));
        let client = client.build().unwrap();
        Self {
            url,
            client,
            health,
        }
    }

    /// Whether Kubernetes would let it live.
    fn is_healthy(&self) -> bool {
        let reply = self.client.get(&self.health).send().unwrap();
        let status = reply.status().as_u16();
        match (status, &*reply.text().unwrap()) {
            (200, "ok") => true,
            (503, "failed") => false,
            other => panic!("{other:?}"),
        }
    }

    fn get(&self, path: &str) -> Value {
        let reply = self.client.get(format!("{}{path}", self.url)).send();
        json::read(reply.unwrap().text().unwrap()).unwrap()
    }

    fn config(script: &str) -> TestConfig {
        TestConfig {
            targets: vec!["http://127.0.0.1:9".into()],
            duration: Duration::from_secs(2),
            rate: RateConfig::Static { rps: 10.0 },
            cores: 1,
            control_interval: Duration::from_secs(1),
            drain_timeout: Some(Duration::ZERO),
            plugin: Some(PluginConfig {
                plugin_type: PluginType::Lua,
                source: script.into(),
                limits: PluginLimits {
                    load_timeout: Duration::from_millis(1000),
                    call_timeout: Duration::from_millis(100),
                    ..Default::default()
                },
            }),
            ..Default::default()
        }
    }

    fn start_test(&self, script: &str) -> (u16, String) {
        self.start_config(&Self::config(script))
    }

    fn start_config(&self, config: &TestConfig) -> (u16, String) {
        let request = self.client.post(format!("{}/test/start", self.url));
        let reply = request.json(config).send().unwrap();
        let status = reply.status().as_u16();
        let body: Value = json::read(reply.text().unwrap()).unwrap();
        (status, body["error"].as_str().unwrap_or("").into())
    }

    /// The answer to a leader.
    fn prepare(&self, script: &str) -> Value {
        let config = Self::config(script);
        let request = PrepareRequest {
            protocol_version: PROTOCOL_VERSION,
            release: RELEASE.into(),
            test: TestRef {
                test_id: "t".into(),
                leader_id: "l".into(),
            },
            lease_ms: 5000,
            planned_load: config.planned_load(),
            config,
        };
        let post = self.client.post(format!("{}/cluster/prepare", self.url));
        json::read(post.json(&request).send().unwrap().text().unwrap()).unwrap()
    }

    fn stop(&self) {
        let reply = self.client.post(format!("{}/stop", self.url)).send();
        assert_eq!(reply.unwrap().status().as_u16(), 200);
    }

    fn state(&self) -> String {
        self.get("/info")["state"].as_str().unwrap().to_lowercase()
    }

    fn wait_for_state(&self, state: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.state() != state {
            assert!(Instant::now() < deadline, "{} != {state}", self.state());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

const GOOD: &str = "function generate() error('nothing to send') end";
const STUCK_WHEN_LOADED: &str = "while true do end";
const STUCK_SOON: &str = "local calls = 0
    function generate()
        calls = calls + 1
        while calls == 3 do end
        error('nothing to send')
    end";
const STUCK_LATER: &str = "local calls = 0
    function generate()
        calls = calls + 1
        while calls == 15 do end
        error('nothing to send')
    end";

/// The second stop ends the wait for requests, but not that for a thread, which
/// is limited. Until the thread is gone, it is in the way of other tests.
fn stopping_twice_leaves_a_stuck_thread_behind() {
    let agent = Agent::start();
    let config = TestConfig {
        duration: Duration::from_secs(3600),
        drain_timeout: Some(Duration::from_secs(3600)),
        ..Agent::config(STUCK_SOON)
    };
    netanvil_plugin::watchdog::set_interrupting(false);
    assert_eq!(agent.start_config(&config), (200, String::new()));
    std::thread::sleep(Duration::from_secs(2));
    agent.stop();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(agent.state(), "running");
    assert_eq!(agent.start_test(GOOD).0, 409);
    assert!(agent.is_healthy(), "it still has a test");

    let stopped = Instant::now();
    agent.stop();
    while agent.state() == "running" {
        assert!(stopped.elapsed() < Duration::from_secs(20), "still waiting");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(stopped.elapsed() > Duration::from_secs(5), "gave up early");
    let result = agent.get("/test/result");
    assert_eq!(result["stuck_threads"], 1, "{result}");
    let incomplete = result["error"].as_str().unwrap();
    assert!(incomplete.contains("was stopped"), "{result}");
    assert!(
        incomplete.contains("1 threads did not stop"),
        "{incomplete}"
    );
    let (status, error) = agent.start_test(GOOD);
    assert_eq!(status, 409, "{error}");
    assert!(error.contains("1 threads of earlier tests"), "{error}");
    assert_eq!(agent.get("/status")["state"], "stuck");
    assert!(!agent.is_healthy());

    // Now the thread ends.
    netanvil_plugin::watchdog::set_interrupting(true);
    agent.wait_for_state("idle");
    assert!(agent.is_healthy());
    assert_eq!(agent.start_test(GOOD), (200, String::new()));
    agent.wait_for_state("idle");
}

#[test]
fn an_agent_with_stuck_threads_says_so_and_takes_no_tests() {
    stopping_twice_leaves_a_stuck_thread_behind();
    netanvil_plugin::watchdog::set_interrupting(false);

    // One that never finishes loading is tolerated until its time limit.
    let agent = Agent::start();
    let (status, error) = agent.start_test(STUCK_WHEN_LOADED);
    assert_eq!((status, &*error), (500, "test startup timed out"));
    assert_eq!(agent.start_test(GOOD), (200, String::new()));
    agent.wait_for_state("failed");
    let (status, error) = agent.start_test(GOOD);
    assert_eq!(status, 409, "{error}");
    assert!(error.contains("1 threads of earlier tests"), "{error}");
    assert_eq!(agent.get("/status")["state"], "stuck");
    let refusal = agent.prepare(GOOD);
    assert_eq!(refusal["code"], "busy", "{refusal}");
    assert!(
        refusal["error"].as_str().unwrap().contains("do not stop"),
        "{refusal}"
    );

    // One that gets stuck later does not cost the result.
    let agent = Agent::start();
    assert_eq!(agent.start_test(STUCK_LATER), (200, String::new()));
    assert_eq!(agent.state(), "running");
    agent.wait_for_state("failed");
    let result = agent.get("/test/result");
    assert_eq!(result["stuck_threads"], 1, "{result}");
    // At least the one that the plugin was called for.
    assert!(result["abandoned_requests"].as_u64() > Some(0), "{result}");
    // From the report after the first second.
    assert!(result["generator_errors"].as_u64().unwrap() > 0, "{result}");
    assert_eq!(agent.start_test(GOOD).0, 409);
}
