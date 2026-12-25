//! End-to-end: tests that open connections with TCP Fast Open, in a network that
//! allows it.

use std::time::Duration;

use netanvil_core::{Report, TestResult};
use netanvil_runner::{run, Hooks};
use netanvil_test_servers::{network, recording};
use netanvil_types::{
    ConnectionConfig, ConnectionPolicy, FastOpenCounts, PluginConfig, PluginType, ProtocolConfig,
    RateConfig, RedisProtocolConfig, TcpProtocolConfig, TestConfig,
};

/// For clients and servers, whether the servers ask for it or not.
const EVERYWHERE: (&str, &str) = ("tcp_fastopen", "1027");

/// 20 requests, each on a connection of its own.
fn config(target: String, protocol: Option<ProtocolConfig>) -> TestConfig {
    TestConfig {
        targets: vec![target],
        duration: Duration::from_millis(500),
        // Slow enough that the first is answered before the second.
        rate: RateConfig::Static { rps: 40.0 },
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Some(Duration::from_secs(5)),
            connection_policy: ConnectionPolicy::AlwaysNew,
            tcp_fast_open: true,
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        protocol,
        ..Default::default()
    }
}

fn plugin(plugin_type: PluginType, source: &str) -> Option<PluginConfig> {
    Some(PluginConfig {
        plugin_type,
        source: source.into(),
        limits: Default::default(),
    })
}

/// All connections but the first are opened with the request.
#[track_caller]
fn check(name: &str, config: TestConfig) -> TestResult {
    let result = run(config, Hooks::default()).unwrap();
    assert_eq!(
        (result.total_requests, result.total_errors),
        (20, 0),
        "{name}: {:?}",
        result.counts
    );
    let counts = result.tcp_fast_open.expect(name);
    assert_eq!(counts.connections(), 20, "{name}: {counts:?}");
    assert!(counts.accepted >= 19, "{name}: {counts:?}");
    result
}

#[test]
fn every_protocol_with_connections_uses_it() {
    network::private(&[EVERYWHERE], || {
        let (tcp, redis, http) = (recording::tcp_echo(), recording::redis(), recording::http());
        let ping = ProtocolConfig::Tcp(TcpProtocolConfig {
            payload: b"ping".to_vec(),
            ..Default::default()
        });
        check("tcp", config(format!("tcp://{}", tcp.addr), Some(ping)));
        assert_eq!(tcp.distinct(), ["ping"]);

        // Then it is AUTH that leaves with the SYN.
        let set_up = ProtocolConfig::Redis(RedisProtocolConfig {
            command: "PING".into(),
            password: Some("secret".into()),
            ..Default::default()
        });
        let target = format!("redis://{}", redis.addr);
        check("redis", config(target, Some(set_up)));
        assert_eq!(redis.distinct(), ["AUTH secret", "PING"]);

        let result = check("http", config(format!("http://{}/", http.addr), None));
        assert_eq!(http.distinct(), ["GET / HTTP/1.1"]);
        assert_eq!(http.connections(), 20);

        let json = serde_json::to_value(&result).unwrap();
        let accepted = result.tcp_fast_open.unwrap().accepted;
        assert_eq!(json["tcp_fast_open"]["accepted"], accepted);
        let text = Report::new(&result).to_string();
        let expected = format!("TCP Fast Open:   {accepted:>10} of 20 connections");
        assert!(text.contains(&expected), "{text}");
    });
}

/// They describe requests. How these get to the target is not their business.
#[test]
fn plugins_do_not_have_to_know() {
    network::private(&[EVERYWHERE], || {
        let http = recording::http();
        let target = format!("http://{}/", http.addr);
        let hybrid = format!(
            "function configure() return {{
                method = 'GET',
                url_patterns = {{ {{ pattern = '{target}hybrid', weight = 1 }} }},
            }} end"
        );
        let per_request = "local url
            function init(targets) url = targets[1] .. 'lua' end
            function generate(ctx)
                assert(ctx.fast_open == nil)
                return { url = url }
            end";
        for (kind, source, path) in [
            (PluginType::Hybrid, &*hybrid, "hybrid"),
            (PluginType::Lua, per_request, "lua"),
        ] {
            let mut config = config(target.clone(), None);
            config.plugin = plugin(kind, source);
            if path == "hybrid" {
                config.targets.clear();
            }
            check(path, config);
        }
        let paths = ["GET /hybrid HTTP/1.1", "GET /lua HTTP/1.1"];
        assert_eq!(http.distinct(), paths);

        let tcp = recording::tcp_echo();
        let options = ProtocolConfig::Tcp(TcpProtocolConfig::default());
        let mut config = config(format!("tcp://{}", tcp.addr), Some(options));
        let source = "function generate(ctx) return { payload = 'from lua' } end";
        config.plugin = plugin(PluginType::Lua, source);
        check("tcp", config);
        assert_eq!(tcp.distinct(), ["from lua"]);
    });
}

#[test]
fn nothing_is_said_about_it_without_the_option() {
    network::private(&[EVERYWHERE], || {
        let server = recording::http();
        let mut config = config(format!("http://{}/", server.addr), None);
        config.connections.tcp_fast_open = false;
        let result = run(config, Hooks::default()).unwrap();
        assert_eq!(result.total_errors, 0);
        assert_eq!(result.counts.fast_open, FastOpenCounts::default());
        let json = serde_json::to_value(&result).unwrap();
        assert!(json.get("tcp_fast_open").is_none());
        assert!(!Report::new(&result).to_string().contains("Fast Open"));
    });
}

#[test]
fn a_machine_that_does_not_allow_it_refuses_the_test() {
    network::private(&[("tcp_fastopen", "2")], || {
        let server = recording::http();
        let mut config = config(format!("http://{}/", server.addr), None);
        let error = run(config.clone(), Hooks::default()).err().unwrap();
        let error = error.to_string();
        assert!(error.contains("net.ipv4.tcp_fastopen"), "{error}");
        config.connections.tcp_fast_open = false;
        run(config, Hooks::default()).unwrap();
    });
}
