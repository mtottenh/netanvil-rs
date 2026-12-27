//! What the test programs that run an agent like the CLI share.

#![allow(dead_code, reason = "each test program uses a part")]

use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_certs::testing;
use netanvil_serve::{ClientTls, Kind};
use netanvil_test_servers::json;
use netanvil_test_servers::recording::Recording;
use netanvil_types::{PluginConfig, PluginType, ProtocolConfig, RateConfig, TestConfig};
use serde_json::Value;

pub fn new_server(cores: usize) -> AgentServer {
    AgentServer::new("127.0.0.1:0", cores, None, testing::access(Kind::Agent)).unwrap()
}

pub struct Agent {
    pub url: String,
    pub client: reqwest::blocking::Client,
}

impl Agent {
    pub fn start() -> Self {
        Self::serve(new_server(1))
    }

    pub fn serve(server: AgentServer) -> Self {
        Self::serve_after(|| (), server)
    }

    /// Call `first` on the thread of the agent.
    pub fn serve_after(first: impl FnOnce() + Send + 'static, server: AgentServer) -> Self {
        let url = format!("https://{}", server.local_addr().unwrap());
        std::thread::spawn(move || {
            first();
            server.run()
        });
        let certificate = testing::client(Kind::Leader, Kind::Agent);
        let client = reqwest::blocking::Client::builder()
            .use_preconfigured_tls((*certificate.config()).clone())
            .no_proxy()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap();
        Self { url, client }
    }

    pub fn get(&self, path: &str) -> Value {
        let reply = self.client.get(format!("{}{path}", self.url)).send();
        json::read(reply.unwrap().text().unwrap()).unwrap()
    }

    /// The status and the error message, if any.
    pub fn send(&self, method: &str, path: &str, body: &impl serde::Serialize) -> (u16, String) {
        let reply = self
            .client
            .request(method.parse().unwrap(), format!("{}{path}", self.url))
            .json(body)
            .send()
            .unwrap();
        let status = reply.status().as_u16();
        let body: Value = json::read(reply.text().unwrap()).unwrap();
        (status, body["error"].as_str().unwrap_or("").into())
    }

    pub fn start_test(&self, config: &TestConfig) -> (u16, String) {
        self.send("POST", "/test/start", config)
    }

    pub fn is_idle(&self) -> bool {
        self.get("/info")["state"]
            .as_str()
            .unwrap()
            .eq_ignore_ascii_case("idle")
    }

    /// Wait for the running test to end and return its result.
    pub fn finish(&self) -> Value {
        wait_until("the test ends", || self.is_idle());
        self.get("/test/result")
    }
}

pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn config(scheme: &str, server: &Recording, protocol: ProtocolConfig) -> TestConfig {
    TestConfig {
        targets: vec![format!("{scheme}://{}", server.addr)],
        duration: Duration::from_secs(1),
        // Slow enough that requests do not overlap on a busy machine.
        rate: RateConfig::Static { rps: 10.0 },
        cores: 1,
        control_interval: Duration::from_secs(1),
        protocol,
        ..Default::default()
    }
}

pub fn lua(source: &str) -> Option<PluginConfig> {
    Some(PluginConfig {
        plugin_type: PluginType::Lua,
        source: source.into(),
        limits: Default::default(),
    })
}
