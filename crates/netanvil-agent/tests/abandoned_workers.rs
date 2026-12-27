//! A test that is abandoned while its I/O workers load their plugin. This file
//! has a single test, because the thread that is left loading counts for the
//! whole process, and no agent in it takes a test meanwhile.

use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_certs::testing;
use netanvil_serve::{ClientTls, Kind};
use netanvil_test_servers::{json, recording};
use netanvil_types::{PluginConfig, PluginLimits, PluginType, RateConfig, TestConfig};
use serde_json::Value;

/// The configuration is loaded once, and then each I/O worker loads it.
#[test]
fn a_test_abandoned_while_its_workers_load_is_stopped() {
    let mut server =
        AgentServer::new("127.0.0.1:0", 1, None, testing::access(Kind::Agent)).unwrap();
    // The first load ends after 14 to 15 seconds, that of the only worker after
    // 28 to 30.
    server.set_start_timeout(Duration::from_secs(22));
    let url = format!("https://{}", server.local_addr().unwrap());
    std::thread::spawn(move || server.run());
    let certificate = testing::client(Kind::Leader, Kind::Agent);
    let client = reqwest::blocking::Client::builder()
        .use_preconfigured_tls((*certificate.config()).clone())
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap();
    let get = |path: &str| -> Value {
        let reply = client.get(format!("{url}{path}")).send();
        json::read(reply.unwrap().text().unwrap()).unwrap()
    };

    let target = recording::http();
    let script = format!(
        "local start = os.time()
        while os.time() - start < 15 do end
        function generate(ctx) return {{ url = 'http://{}/' }} end",
        target.addr
    );
    let config = TestConfig {
        targets: vec![format!("http://{}", target.addr)],
        duration: Duration::from_secs(1),
        rate: RateConfig::Static { rps: 10.0 },
        cores: 1,
        plugin: Some(PluginConfig {
            plugin_type: PluginType::Lua,
            source: script.into(),
            limits: PluginLimits {
                load_timeout: Duration::from_millis(30_000),
                ..Default::default()
            },
        }),
        ..Default::default()
    };

    let started = Instant::now();
    let reply = client
        .post(format!("{url}/test/start"))
        .json(&config)
        .send()
        .unwrap();
    let status = reply.status().as_u16();
    let body: Value = json::read(reply.text().unwrap()).unwrap();
    assert_eq!(status, 500, "{body}");
    assert!(body["error"].as_str().unwrap().contains("timed out"));
    // Freed without waiting for the worker, which has 6 seconds to go.
    let failed = Instant::now();
    while !get("/info")["state"]
        .as_str()
        .unwrap()
        .eq_ignore_ascii_case("idle")
    {
        assert!(failed.elapsed() < Duration::from_secs(4), "not stopped");
        std::thread::sleep(Duration::from_millis(50));
    }
    let result = get("/test/result");
    assert!(result["error"].as_str().unwrap().contains("timed out"));
    std::thread::sleep(Duration::from_secs(32).saturating_sub(started.elapsed()));
    assert!(target.requests().is_empty());
}
