//! What an agent accepts, and that it runs a configuration the same way as
//! the runner does when the CLI calls it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_proto::AGENT_START_TIMEOUT;
use netanvil_runner::Hooks;
use netanvil_test_servers::recording::{self, Recording};
use netanvil_types::config::FloorPolicyConfig;
use netanvil_types::{
    BoundsConfig, ConstraintConfig, DnsProtocolConfig, EventLogOutput, ExternalMetricRef,
    GainsConfig, MetricRef, PluginConfig, PluginType, ProtocolConfig, RateConfig,
    RedisProtocolConfig, RequestBody, SetpointConstraintConfig, TcpFraming, TcpProtocolConfig,
    TestConfig, UdpProtocolConfig,
};
use serde_json::{json, Value};

struct Agent {
    url: String,
    client: reqwest::blocking::Client,
}

impl Agent {
    fn start() -> Self {
        Self::serve(AgentServer::new("127.0.0.1:0", 1, None).unwrap())
    }

    fn serve(server: AgentServer) -> Self {
        let url = format!("http://{}", server.local_addr().unwrap());
        std::thread::spawn(move || server.run());
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap();
        Self { url, client }
    }

    fn get(&self, path: &str) -> Value {
        let reply = self.client.get(format!("{}{path}", self.url)).send();
        reply.unwrap().json().unwrap()
    }

    /// The status and the error message, if any.
    fn send(&self, method: &str, path: &str, body: &impl serde::Serialize) -> (u16, String) {
        let reply = self
            .client
            .request(method.parse().unwrap(), format!("{}{path}", self.url))
            .json(body)
            .send()
            .unwrap();
        let status = reply.status().as_u16();
        let body: Value = reply.json().unwrap();
        (status, body["error"].as_str().unwrap_or("").into())
    }

    fn start_test(&self, config: &TestConfig) -> (u16, String) {
        self.send("POST", "/test/start", config)
    }

    fn is_idle(&self) -> bool {
        self.get("/info")["state"]
            .as_str()
            .unwrap()
            .eq_ignore_ascii_case("idle")
    }

    /// Wait for the running test to end and return its result.
    fn finish(&self) -> Value {
        wait_until("the test ends", || self.is_idle());
        self.get("/test/result")
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn config(scheme: &str, server: &Recording, protocol: Option<ProtocolConfig>) -> TestConfig {
    TestConfig {
        targets: vec![format!("{scheme}://{}", server.addr)],
        duration: Duration::from_secs(1),
        // Slow enough that requests do not overlap on a busy machine.
        rate: RateConfig::Static { rps: 10.0 },
        num_cores: 1,
        control_interval: Duration::from_secs(1),
        protocol,
        ..Default::default()
    }
}

fn lua(source: &str) -> Option<PluginConfig> {
    Some(PluginConfig {
        plugin_type: PluginType::Lua,
        source: source.into(),
    })
}

#[test]
fn an_agent_sends_what_the_cli_sends() {
    let agent = Agent::start();
    let tcp = ProtocolConfig::Tcp(TcpProtocolConfig {
        payload: b"tcp".to_vec(),
        framing: TcpFraming::LengthPrefixed { width: 4 },
        ..Default::default()
    });
    let udp = ProtocolConfig::Udp(UdpProtocolConfig::default());
    let dns = ProtocolConfig::Dns(DnsProtocolConfig {
        domains: vec!["dns.example".into()],
        ..Default::default()
    });
    let redis = ProtocolConfig::Redis(RedisProtocolConfig {
        password: Some("secret".into()),
        ..Default::default()
    });
    type Case = (
        &'static str,
        fn() -> Recording,
        Option<ProtocolConfig>,
        &'static str,
    );
    let cases: [Case; 5] = [
        (
            "http",
            recording::http,
            None,
            "url = target, method = 'PUT'",
        ),
        ("tcp", recording::tcp_echo, Some(tcp), "payload = 'lua'"),
        ("udp", recording::udp_echo, Some(udp), "payload = 'lua'"),
        ("dns", recording::dns, Some(dns), "query_name = 'lua'"),
        ("redis", recording::redis, Some(redis), "command = 'LUA'"),
    ];
    for (scheme, start_server, protocol, request) in cases {
        let script = format!(
            "function init(targets) target = targets[1] end
             function generate(ctx) return {{ {request} }} end"
        );
        // A UDP test without a payload would send only sequence numbers.
        let native = (scheme != "udp").then_some(None);
        for plugin in native.into_iter().chain([lua(&script)]) {
            let by_cli = start_server();
            let by_agent = start_server();
            let run = |server: &Recording| TestConfig {
                plugin: plugin.clone(),
                ..config(scheme, server, protocol.clone())
            };

            let cli = netanvil_runner::run(run(&by_cli), Hooks::default()).unwrap();
            assert_eq!(agent.start_test(&run(&by_agent)), (200, "".into()));
            let result = agent.finish();

            assert_eq!(cli.total_errors, 0, "{scheme}: {:?}", cli.counts);
            assert_eq!(result["total_errors"], 0, "{scheme}: {result}");
            assert!(!by_cli.distinct().is_empty(), "{scheme}");
            assert_eq!(by_agent.distinct(), by_cli.distinct(), "{scheme}");
        }
    }
}

#[test]
fn unusable_tests_are_refused_and_leave_the_agent_idle() {
    let agent = Agent::start();
    let server = recording::http();
    let good = config("http", &server, None);
    let tcp = Some(ProtocolConfig::Tcp(TcpProtocolConfig {
        payload: b"ping".to_vec(),
        ..Default::default()
    }));
    for (bad, status, expected) in [
        (
            TestConfig {
                targets: vec![],
                ..good.clone()
            },
            400,
            "target",
        ),
        (
            TestConfig {
                targets: vec!["tcp://no-such-host.invalid:80".into()],
                protocol: tcp,
                ..good.clone()
            },
            // Another time, the name may be known.
            500,
            "no-such-host.invalid",
        ),
        (
            TestConfig {
                plugin: lua("function generate("),
                ..good.clone()
            },
            400,
            "Lua",
        ),
        (
            TestConfig {
                control_interval: Duration::from_millis(999),
                ..good.clone()
            },
            400,
            "control_interval",
        ),
        (
            TestConfig {
                autostop_threshold: Some(0),
                ..good.clone()
            },
            400,
            "autostop_threshold",
        ),
    ] {
        let (actual, error) = agent.start_test(&bad);
        assert_eq!(actual, status, "{error}");
        assert!(error.contains(expected), "{error:?} vs {expected:?}");
        assert!(agent.is_idle());
    }
    let mut unknown_mode = serde_json::to_value(&good).unwrap();
    unknown_mode["protocol"] = json!({"type": "Tcp", "mode": "warp", "payload": []});
    let (status, error) = agent.send("POST", "/test/start", &unknown_mode);
    assert_eq!(status, 400);
    assert!(error.contains("warp"), "{error}");

    assert_eq!(agent.start_test(&good).0, 200);
    agent.finish();
    assert!(!server.requests().is_empty());
}

/// The default of the protocol, not the 30 seconds of others: with those, the
/// requests would be abandoned after the longest default drain of 10 seconds.
#[test]
fn lost_datagrams_time_out_without_a_configured_timeout() {
    let agent = Agent::start();
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let test = TestConfig {
        targets: vec![format!("udp://{}", silent.local_addr().unwrap())],
        rate: RateConfig::Static { rps: 10.0 },
        duration: Duration::from_millis(500),
        num_cores: 1,
        protocol: Some(ProtocolConfig::Udp(UdpProtocolConfig {
            payload: b"ping".to_vec(),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(agent.start_test(&test).0, 200);
    let result = agent.finish();
    assert_eq!(result["timeouts"], 5, "{result}");
}

/// A test whose plugin takes `seconds` of CPU time to load.
fn slow_plugin(server: &Recording, seconds: f64) -> TestConfig {
    let script = format!(
        "local start = os.clock()
        while os.clock() - start < {seconds} do end
        function generate(ctx) return {{ url = 'http://{}/' }} end",
        server.addr
    );
    TestConfig {
        plugin: lua(&script),
        ..config("http", server, None)
    }
}

/// A test with a plugin that gets stuck the `stuck`th time that it is loaded,
/// until the file `release` exists.
struct StuckPlugin {
    stuck: usize,
    /// Gets a byte each time the plugin is loaded.
    loads: PathBuf,
    release: PathBuf,
    /// Created when the stuck load is over.
    loaded: PathBuf,
}

impl StuckPlugin {
    fn new(test: &str, stuck: usize) -> Self {
        let file = |name| {
            let name = format!("{test}-{}-{name}", std::process::id());
            let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
            let _ = std::fs::remove_file(&path);
            path
        };
        Self {
            stuck,
            loads: file("loads"),
            release: file("release"),
            loaded: file("loaded"),
        }
    }

    fn config(&self, server: &Recording) -> TestConfig {
        let script = format!(
            "local file = io.open('{loads}', 'a'); file:write('x'); file:close()
            file = io.open('{loads}'); local load = #file:read('*a'); file:close()
            if load == {stuck} then
                repeat file = io.open('{release}') until file
                file:close()
                io.open('{loaded}', 'w'):close()
            end
            function generate(ctx) return {{ url = 'http://{addr}/' }} end",
            loads = self.loads.display(),
            stuck = self.stuck,
            release = self.release.display(),
            loaded = self.loaded.display(),
            addr = server.addr
        );
        TestConfig {
            plugin: lua(&script),
            ..config("http", server, None)
        }
    }

    /// Let the stuck load end, and wait for that.
    fn release(&self) {
        std::fs::write(&self.release, "").unwrap();
        wait_until("the abandoned plugin is loaded", || self.loaded.exists());
    }

    fn remove_files(self) {
        for file in [self.loads, self.release, self.loaded] {
            std::fs::remove_file(file).unwrap();
        }
    }
}

#[test]
fn a_test_that_takes_too_long_to_start_is_abandoned() {
    let mut server = AgentServer::new("127.0.0.1:0", 1, None).unwrap();
    // Also the limit for the second test, which needs a fraction of a second on
    // an idle machine. The first one cannot start however long this is.
    server.set_start_timeout(Duration::from_secs(15));
    let agent = Agent::serve(server);
    let target = recording::http();
    let plugin = StuckPlugin::new("abandoned-start", 1);

    let started = Instant::now();
    let (status, error) = agent.start_test(&plugin.config(&target));
    // The timeout that was set, not the longer one an agent has by default.
    assert!(started.elapsed() < AGENT_START_TIMEOUT, "timeout ignored");
    assert_eq!(status, 500);
    assert!(error.contains("timed out"), "{error}");
    // The plugin is still loading, but the node is free.
    assert!(agent.is_idle());
    let result = agent.get("/test/result");
    assert!(result["error"].as_str().unwrap().contains("timed out"));

    // Neither the end of the loading nor the next test revives it.
    let next = recording::http();
    assert_eq!(agent.start_test(&config("http", &next, None)).0, 200);
    plugin.release();
    std::thread::sleep(Duration::from_secs(1));
    agent.finish();
    assert!(!next.requests().is_empty());
    assert!(target.requests().is_empty());
    plugin.remove_files();
}

/// The configuration has been loaded once, and now each I/O worker loads it.
#[test]
fn a_test_abandoned_while_its_workers_load_is_stopped() {
    let mut server = AgentServer::new("127.0.0.1:0", 1, None).unwrap();
    // Time enough for everything that comes before the workers.
    server.set_start_timeout(Duration::from_secs(10));
    let agent = Agent::serve(server);
    let target = recording::http();
    // The second load is that of the only worker.
    let plugin = StuckPlugin::new("abandoned-workers", 2);
    let (status, error) = agent.start_test(&plugin.config(&target));
    assert_eq!(status, 500);
    assert!(error.contains("timed out"), "{error}");
    // Freed without waiting for the worker, which is still loading. The engine
    // would give up on it by itself 30 seconds after starting it, at least 20
    // seconds from now.
    let failed = Instant::now();
    wait_until("the node is free", || agent.is_idle());
    assert!(failed.elapsed() < Duration::from_secs(10), "not stopped");
    let result = agent.get("/test/result");
    assert!(result["error"].as_str().unwrap().contains("timed out"));
    assert_eq!(std::fs::read(&plugin.loads).unwrap().len(), 2);
    assert!(!plugin.loaded.exists());
    plugin.release();
    std::thread::sleep(Duration::from_secs(3));
    assert!(agent.is_idle());
    assert!(target.requests().is_empty());
    plugin.remove_files();
}

#[test]
fn a_test_whose_client_went_away_never_runs() {
    let agent = Agent::start();
    let target = recording::http();
    let impatient = agent
        .client
        .post(format!("{}/test/start", agent.url))
        .timeout(Duration::from_millis(300))
        .json(&slow_plugin(&target, 1.5))
        .send();
    assert!(impatient.unwrap_err().is_timeout());
    wait_until("the agent notices", || agent.is_idle());
    // Longer than the rest of the loading.
    std::thread::sleep(Duration::from_secs(2));
    assert!(agent.is_idle());
    assert!(target.requests().is_empty());
}

#[test]
fn unusable_headers_are_refused() {
    let agent = Agent::start();
    let server = recording::http();
    let udp = recording::udp_echo();
    let headers = |name: &str| json!({ "headers": [[name, "1"]] });
    let long = Duration::from_secs(300);
    let http_test = TestConfig {
        duration: long,
        ..config("http", &server, None)
    };
    let udp_test = TestConfig {
        duration: long,
        ..config("udp", &udp, Some(ProtocolConfig::Udp(Default::default())))
    };
    for (test, name, expected) in [
        (http_test, "bad name", "bad name"),
        (udp_test, "x-fine", "only supported for HTTP"),
    ] {
        assert_eq!(agent.start_test(&test).0, 200);
        let (status, error) = agent.send("PUT", "/headers", &headers(name));
        assert_eq!(status, 400, "{error}");
        assert!(error.contains(expected), "{error}");
        assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
        agent.finish();
    }
}

/// What a header is checked against is that of the test that runs.
#[test]
fn a_content_length_is_checked_against_the_body_of_the_running_test() {
    let agent = Agent::start();
    let server = recording::http();
    let test = TestConfig {
        duration: Duration::from_secs(300),
        method: "POST".into(),
        body: Some(RequestBody(b"abc".to_vec())),
        ..config("http", &server, None)
    };
    assert_eq!(agent.start_test(&test).0, 200);
    for (length, expected) in [("5", 400), ("3", 200)] {
        let headers = json!({ "headers": [["content-length", length]] });
        let (status, error) = agent.send("PUT", "/headers", &headers);
        assert_eq!(status, expected, "{length}: {error}");
    }
    assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
    agent.finish();
}

#[test]
fn control_requests_reach_the_running_test() {
    let agent = Agent::start();
    let first = recording::udp_echo();
    let second = recording::udp_echo();
    let long = TestConfig {
        duration: Duration::from_secs(300),
        ..config("udp", &first, Some(ProtocolConfig::Udp(Default::default())))
    };
    assert_eq!(agent.start_test(&long).0, 200);
    assert_eq!(agent.start_test(&long).0, 409);
    wait_until("the first target is used", || !first.requests().is_empty());

    let targets = |t: &str| json!({ "targets": [t] });
    assert_eq!(agent.send("PUT", "/targets", &targets("nonsense")).0, 400);
    let other = format!("udp://{}", second.addr);
    assert_eq!(agent.send("PUT", "/targets", &targets(&other)).0, 200);
    wait_until("the new target is used", || !second.requests().is_empty());

    for path in ["/rate", "/hold"] {
        for (rps, expected) in [(-1.0, 400), (1e300, 400), (0.0, 200), (20.0, 200)] {
            let (status, error) = agent.send("PUT", path, &json!({ "rps": rps }));
            assert_eq!(status, expected, "{path} {rps}: {error}");
        }
    }
    assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
    agent.finish();
}

#[test]
fn a_plugin_sees_new_targets_the_way_the_user_wrote_them() {
    let agent = Agent::start();
    let first = recording::udp_echo();
    let second = recording::udp_echo();
    let script = "local seen
        function init(targets) seen = targets[1] end
        function update_targets(targets) seen = targets[1] end
        function generate(ctx) return { payload = seen } end";
    let named = |server: &Recording| format!("udp://localhost:{}", server.addr.port());
    let test = TestConfig {
        targets: vec![named(&first)],
        duration: Duration::from_secs(300),
        plugin: lua(script),
        ..config("udp", &first, Some(ProtocolConfig::Udp(Default::default())))
    };
    assert_eq!(agent.start_test(&test).0, 200);
    wait_until("the first target is used", || !first.requests().is_empty());
    let update = json!({ "targets": [named(&second)] });
    assert_eq!(agent.send("PUT", "/targets", &update).0, 200);
    wait_until("the new target is used", || !second.requests().is_empty());
    assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
    agent.finish();

    assert_eq!(first.distinct(), [named(&first)]);
    assert_eq!(second.distinct(), [named(&second)]);
}

#[test]
fn pushed_signals_reach_the_rate_controller() {
    let agent = Agent::start();
    let server = recording::http();
    let load = SetpointConstraintConfig {
        id: "load".into(),
        metric: MetricRef::External(ExternalMetricRef {
            name: "load".into(),
            direction: Default::default(),
            stale_after_ticks: 3,
            on_missing: Default::default(),
        }),
        smoother: None,
        target: 10.0,
        gains: GainsConfig::Manual {
            kp: 0.3,
            ki: 0.1,
            kd: 0.1,
        },
    };
    let test = TestConfig {
        duration: Duration::from_secs(300),
        rate: RateConfig::Adaptive {
            bounds: BoundsConfig {
                min_rps: 10.0,
                max_rps: 1000.0,
            },
            warmup: None,
            initial_rps: Some(200.0),
            constraints: vec![ConstraintConfig::Setpoint(load)],
            increase: None,
            cooldown: None,
            // The default floor would keep the rate at 80% of its best.
            floor: Some(FloorPolicyConfig {
                fraction: 0.01,
                ..Default::default()
            }),
            rate_change_limits: None,
        },
        ..config("http", &server, None)
    };
    assert_eq!(agent.start_test(&test).0, 200);
    // The load is far above its setpoint, so the rate has to come down.
    let overload = json!({"name": "load", "value": 1000.0});
    wait_until("the rate falls", || {
        assert_eq!(agent.send("PUT", "/signal", &overload).0, 200);
        let rps = agent.get("/status")["target_rps"].as_f64().unwrap();
        rps > 0.0 && rps < 50.0
    });
    assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
    agent.finish();
}

/// An option that only the CLI used to act on.
#[test]
fn the_event_log_is_written_by_an_agent() {
    let dir = tempfile::tempdir().unwrap();
    let mut agent = AgentServer::new("127.0.0.1:0", 1, None).unwrap();
    agent.set_artifact_dir(dir.path().into());
    let agent = Agent::serve(agent);
    let server = recording::http();
    let test = TestConfig {
        event_log: Some(EventLogOutput {
            output_dir: "events".into(),
            sample_rate: 1.0,
        }),
        ..config("http", &server, None)
    };
    assert_eq!(agent.start_test(&test).0, 200);
    agent.finish();
    let log = dir.path().join("events/events_core_0.arrow");
    assert!(std::fs::metadata(log).unwrap().len() > 0);
}
