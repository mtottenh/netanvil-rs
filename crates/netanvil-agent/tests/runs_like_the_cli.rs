//! What an agent accepts, and that it runs a configuration the same way as
//! the runner does when the CLI calls it.

use std::time::{Duration, Instant};

use netanvil_agent::AgentServer;
use netanvil_certs::testing;
use netanvil_proto::cluster::{PrepareRequest, TestRef, PROTOCOL_VERSION, RELEASE};
use netanvil_runner::Hooks;
use netanvil_serve::{ClientTls, Kind};
use netanvil_test_servers::json;
use netanvil_test_servers::recording::{self, Recording};
use netanvil_types::config::FloorPolicyConfig;
use netanvil_types::{
    BoundsConfig, ConstraintConfig, DnsProtocolConfig, EventLogOutput, ExternalMetricRef,
    GainsConfig, HttpProtocolConfig, MetricRef, PluginConfig, PluginLimits, PluginType,
    ProtocolConfig, RateConfig, RedisProtocolConfig, RequestBody, SetpointConstraintConfig,
    TcpFraming, TcpProtocolConfig, TestConfig, UdpProtocolConfig,
};
use serde_json::{json, Value};

fn new_server(cores: usize) -> AgentServer {
    AgentServer::new("127.0.0.1:0", cores, None, testing::access(Kind::Agent)).unwrap()
}

struct Agent {
    url: String,
    client: reqwest::blocking::Client,
}

impl Agent {
    fn start() -> Self {
        Self::serve(new_server(1))
    }

    fn serve(server: AgentServer) -> Self {
        Self::serve_after(|| (), server)
    }

    /// Call `first` on the thread of the agent.
    fn serve_after(first: impl FnOnce() + Send + 'static, server: AgentServer) -> Self {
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

    fn get(&self, path: &str) -> Value {
        let reply = self.client.get(format!("{}{path}", self.url)).send();
        json::read(reply.unwrap().text().unwrap()).unwrap()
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
        let body: Value = json::read(reply.text().unwrap()).unwrap();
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

fn config(scheme: &str, server: &Recording, protocol: ProtocolConfig) -> TestConfig {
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

fn lua(source: &str) -> Option<PluginConfig> {
    Some(PluginConfig {
        plugin_type: PluginType::Lua,
        source: source.into(),
        limits: Default::default(),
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
        ProtocolConfig,
        &'static str,
    );
    let rhai = |scheme: &str| {
        let request = match scheme {
            "http" => "url: targets[0], method: \"PATCH\"",
            "dns" => "query_name: \"rhai\"",
            "redis" => "command: \"RHAI\"",
            _ => "payload: \"rhai\"",
        };
        Some(PluginConfig {
            plugin_type: PluginType::Rhai,
            source: format!("fn generate(ctx) {{ #{{ {request} }} }}").into(),
            limits: Default::default(),
        })
    };
    let cases: [Case; 5] = [
        (
            "http",
            recording::http,
            ProtocolConfig::default(),
            "url = target, method = 'PUT'",
        ),
        ("tcp", recording::tcp_echo, tcp, "payload = 'lua'"),
        ("udp", recording::udp_echo, udp, "payload = 'lua'"),
        ("dns", recording::dns, dns, "query_name = 'lua'"),
        ("redis", recording::redis, redis, "command = 'LUA'"),
    ];
    for (scheme, start_server, protocol, request) in cases {
        let script = format!(
            "function init(targets) target = targets[1] end
             function generate(ctx) return {{ {request} }} end"
        );
        // A UDP test without a payload would send only sequence numbers.
        let native = (scheme != "udp").then_some(None);
        for plugin in native.into_iter().chain([lua(&script), rhai(scheme)]) {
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
fn an_agent_applies_the_limit_on_tcp_responses() {
    let agent = Agent::start();
    let server = recording::tcp_echo();
    for (max_response_bytes, is_ok) in [(3, true), (2, false)] {
        let tcp = ProtocolConfig::Tcp(TcpProtocolConfig {
            payload: b"tcp".to_vec(),
            framing: TcpFraming::LengthPrefixed { width: 4 },
            max_response_bytes,
            ..Default::default()
        });
        let config = config("tcp", &server, tcp);
        assert_eq!(agent.start_test(&config), (200, "".into()));
        let result = agent.finish();
        let errors = match is_ok {
            true => 0,
            false => result["total_requests"].as_u64().unwrap(),
        };
        assert_eq!(result["total_errors"], errors, "{result}");
        assert!(result["total_requests"].as_u64() > Some(0));
    }
}

#[test]
fn unusable_tests_are_refused_and_leave_the_agent_idle() {
    let agent = Agent::start();
    let server = recording::http();
    let good = config("http", &server, ProtocolConfig::default());
    let tcp = ProtocolConfig::Tcp(TcpProtocolConfig {
        payload: b"ping".to_vec(),
        ..Default::default()
    });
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
                max_errors: Some(0),
                ..good.clone()
            },
            400,
            "max_errors",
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

#[test]
fn a_test_in_the_format_of_an_older_release_is_refused_with_the_new_one() {
    let agent = Agent::start();
    let target = recording::http();
    let old = json!({
        "targets": [format!("http://{}/", target.addr)], "num_cores": 1,
        "duration": {"secs": 1, "nanos": 0}, "rate": {"Static": {"rps": 20.0}},
    });
    let (status, error) = agent.send("POST", "/test/start", &old);
    assert_eq!(status, 400, "{error}");
    let (_, new) = error.split_once("current format: ").expect(&error);
    let new: Value = serde_json::from_str(new).unwrap();
    assert_eq!(agent.send("POST", "/test/start", &new), (200, "".into()));
    assert_eq!(agent.finish()["total_requests"], 20);
}

#[test]
fn the_operator_limits_what_plugins_may_use() {
    let mut server = new_server(2);
    let default = server.max_plugin_limits();
    assert!((128..=2048).contains(&default.memory_mb), "{default:?}");
    assert_eq!(default.load_timeout, Duration::from_secs(30));
    assert_eq!(default.call_timeout, Duration::from_secs(5));
    let max = PluginLimits {
        load_timeout: Duration::from_millis(2_000),
        call_timeout: Duration::from_millis(200),
        memory_mb: 100,
    };
    server.set_max_plugin_limits(max);
    let agent = Agent::serve(server);
    let target = recording::http();
    let asks_for = |cores, limits| {
        let mut plugin = lua("function generate() error('no') end");
        plugin.as_mut().unwrap().limits = limits;
        TestConfig {
            cores,
            plugin,
            ..config("http", &target, ProtocolConfig::default())
        }
    };
    let more_time = PluginLimits {
        call_timeout: Duration::from_millis(201),
        ..max
    };
    let more_loading = PluginLimits {
        load_timeout: Duration::from_millis(2_001),
        ..max
    };
    let more_memory = PluginLimits {
        memory_mb: 101,
        ..max
    };
    for (cores, limits, expected) in [
        (1, more_time, "at most 0.2s, but the test asks for 0.201s"),
        (1, more_loading, "at most 2s, but the test asks for 2.001s"),
        (1, more_memory, "100 MiB"),
        (3, max, "200 MiB, but the test asks for 300 MiB"),
    ] {
        let (status, error) = agent.start_test(&asks_for(cores, limits));
        assert_eq!(status, 400, "{limits:?}: {error}");
        assert!(error.contains(expected), "{error}");
        assert!(agent.is_idle());
    }
    // 0 stands for all cores of the agent.
    assert_eq!(agent.start_test(&asks_for(0, max)), (200, "".into()));
    agent.finish();
}

/// Whatever generates the requests, a test cannot name files of the agent.
#[test]
fn the_submission_policy_applies_to_every_plugin_type() {
    let agent = Agent::start();
    let target = recording::http();
    let ca = json!({ "ca_cert": "/etc/ssl/ca.pem" });
    for plugin_type in [
        PluginType::Hybrid,
        PluginType::Lua,
        PluginType::Rhai,
        PluginType::Wasm,
        PluginType::Js,
    ] {
        let base = || TestConfig {
            plugin: Some(PluginConfig {
                plugin_type,
                // Not even loaded.
                source: b"?".to_vec(),
                limits: PluginLimits::default(),
            }),
            ..config("http", &target, ProtocolConfig::default())
        };
        for (field, test) in [
            (
                "control_trace",
                TestConfig {
                    control_trace: Some("trace".into()),
                    ..base()
                },
            ),
            (
                "event_log",
                TestConfig {
                    event_log: Some(EventLogOutput {
                        output_dir: "events".into(),
                        sample_rate: 1.0,
                    }),
                    ..base()
                },
            ),
            (
                "tls_client.ca_cert",
                TestConfig {
                    protocol: ProtocolConfig::Http(HttpProtocolConfig {
                        tls_client: Some(serde_json::from_value(ca.clone()).unwrap()),
                        ..Default::default()
                    }),
                    ..base()
                },
            ),
        ] {
            let (status, error) = agent.start_test(&test);
            assert_eq!(status, 400, "{plugin_type:?} {field}: {error}");
            assert!(error.contains(field), "{plugin_type:?}: {error}");
            let request = PrepareRequest {
                protocol_version: PROTOCOL_VERSION,
                release: RELEASE.into(),
                test: TestRef {
                    test_id: "t".into(),
                    leader_id: "l".into(),
                },
                lease_ms: 5000,
                planned_load: test.planned_load(),
                config: test,
            };
            let url = format!("{}/cluster/prepare", agent.url);
            let reply = agent.client.post(url).json(&request).send().unwrap();
            let answer = reply.text().unwrap();
            assert!(answer.contains(field), "{plugin_type:?}: {answer}");
            assert!(agent.is_idle());
        }
    }
}

#[test]
fn a_test_refused_for_its_plugin_leaves_no_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = new_server(1);
    server.set_artifact_dir(dir.path().into());
    let max = server.max_plugin_limits();
    let agent = Agent::serve(server);
    let target = recording::http();
    let adaptive = serde_json::json!({ "type": "Adaptive",
        "bounds": {"min_rps": 10.0, "max_rps": 100.0},
        "constraints": [{
            "type": "Threshold", "id": "errors", "metric": "ErrorRate", "threshold": 5.0,
        }],
    });
    let test = |limits| {
        let mut plugin = lua("function generate() error('no') end");
        plugin.as_mut().unwrap().limits = limits;
        TestConfig {
            plugin,
            // Creates a file, and needs a rate that is controlled.
            control_trace: Some("trace".into()),
            rate: serde_json::from_value(adaptive.clone()).unwrap(),
            ..config("http", &target, ProtocolConfig::default())
        }
    };
    let too_much = PluginLimits {
        call_timeout: max.call_timeout + Duration::from_nanos(1),
        ..Default::default()
    };
    let (status, error) = agent.start_test(&test(too_much));
    assert_eq!(status, 400, "{error}");
    assert!(error.contains("a call timeout of at most"), "{error}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    // So the name is still free.
    let answer = agent.start_test(&test(PluginLimits::default()));
    assert_eq!(answer, (200, "".into()));
    agent.finish();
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
        cores: 1,
        protocol: ProtocolConfig::Udp(UdpProtocolConfig {
            payload: b"ping".to_vec(),
            ..Default::default()
        }),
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
        ..config("http", server, ProtocolConfig::default())
    }
}

/// A test whose plugin takes `seconds` of wall clock time to load, or up to one
/// second less, however busy the machine is.
fn slow_to_load(server: &Recording, seconds: u64) -> TestConfig {
    let script = format!(
        "local start = os.time()
        while os.time() - start < {seconds} do end
        function generate(ctx) return {{ url = 'http://{}/' }} end",
        server.addr
    );
    let mut plugin = lua(&script).unwrap();
    // The longest that an agent allows.
    plugin.limits.load_timeout = Duration::from_millis(30_000);
    TestConfig {
        plugin: Some(plugin),
        ..config("http", server, ProtocolConfig::default())
    }
}

#[test]
fn a_test_that_takes_too_long_to_start_is_abandoned() {
    let mut server = new_server(1);
    // Also the limit for the second test, which needs a fraction of a second on
    // an idle machine. The first one takes far longer to load.
    server.set_start_timeout(Duration::from_secs(15));
    let agent = Agent::serve(server);
    let target = recording::http();

    let started = Instant::now();
    let (status, error) = agent.start_test(&slow_to_load(&target, 25));
    assert_eq!(status, 500);
    assert!(error.contains("timed out"), "{error}");
    // The plugin is still loading, but the node is free.
    assert!(agent.is_idle());
    let result = agent.get("/test/result");
    assert!(result["error"].as_str().unwrap().contains("timed out"));

    // Neither the end of the loading nor the next test revives it.
    let next = recording::http();
    assert_eq!(
        agent
            .start_test(&config("http", &next, ProtocolConfig::default()))
            .0,
        200
    );
    agent.finish();
    std::thread::sleep(Duration::from_secs(27).saturating_sub(started.elapsed()));
    assert!(!next.requests().is_empty());
    assert!(target.requests().is_empty());
}

/// The agent has to answer its leader whatever the plugins do.
#[test]
#[cfg(target_os = "linux")]
fn the_agent_has_more_priority_than_a_plugin_that_loads() {
    // The nice value of a thread of this process.
    let nice = |stat: &std::path::Path| -> Option<i32> {
        let stat = std::fs::read_to_string(stat).ok()?;
        stat.rsplit_once(") ")?.1.split(' ').nth(16)?.parse().ok()
    };
    let ordinary = nice("/proc/thread-self/stat".as_ref()).unwrap();
    let (task_tx, task_rx) = flume::bounded(1);
    let tell_task = move || {
        let task = std::fs::read_link("/proc/thread-self").unwrap();
        task_tx.send(task).unwrap();
    };
    let agent = Agent::serve_after(tell_task, new_server(1));
    let target = recording::http();
    std::thread::scope(|scope| {
        scope.spawn(|| agent.start_test(&slow_to_load(&target, 4)));
        wait_until("the test is loading", || !agent.is_idle());
        // Several tests of this process may load a plugin at the same time.
        let mut loading = Vec::new();
        wait_until("the plugin is loading", || {
            loading.clear();
            for task in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
                let name = std::fs::read_to_string(task.path().join("comm"));
                if name.is_ok_and(|name| "netanvil-agent-test".starts_with(name.trim())) {
                    loading.extend(nice(&task.path().join("stat")));
                }
            }
            loading.contains(&ordinary)
        });
        let task = std::path::Path::new("/proc").join(task_rx.recv().unwrap());
        let of_agent = nice(&task.join("stat")).unwrap();
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let rights = status.lines().find_map(|l| l.strip_prefix("CapEff:"));
        let rights = u64::from_str_radix(rights.unwrap().trim(), 16).unwrap();
        const CAP_SYS_NICE: u64 = 1 << 23;
        if rights & CAP_SYS_NICE != 0 {
            assert!(of_agent < ordinary, "{of_agent}, {ordinary}");
        } else {
            eprintln!("no right to raise the priority");
        }
        assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
    });
}

/// One thread that is still loading for an abandoned test is tolerated. With
/// two, the next test of a leader waits until one has ended.
#[test]
fn a_new_test_waits_for_the_threads_of_abandoned_ones() {
    let agent = Agent::start();
    let target = recording::http();
    let slow = slow_to_load(&target, 4);
    let next = recording::http();
    let next = config("http", &next, ProtocolConfig::default());
    let request = PrepareRequest {
        protocol_version: PROTOCOL_VERSION,
        release: RELEASE.into(),
        test: TestRef {
            test_id: "test".into(),
            leader_id: "leader".into(),
        },
        lease_ms: 5000,
        planned_load: next.planned_load(),
        config: next,
    };
    std::thread::scope(|scope| {
        for _ in 0..2 {
            // Answered only when the loading is over.
            scope.spawn(|| agent.start_test(&slow));
            wait_until("the test is loading", || !agent.is_idle());
            assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
        }
        let reply = agent.send("POST", "/cluster/prepare", &request);
        assert_eq!(reply, (200, "".into()));
    });
    assert!(target.requests().is_empty());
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
        ..config("http", &server, ProtocolConfig::default())
    };
    let udp_test = TestConfig {
        duration: long,
        ..config("udp", &udp, ProtocolConfig::Udp(Default::default()))
    };
    for (test, name, expected) in [
        (http_test, "bad name", "invalid header name (header 1)"),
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
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            method: "POST".into(),
            body: Some(RequestBody(b"abc".to_vec())),
            ..Default::default()
        }),
        ..config("http", &server, ProtocolConfig::default())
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
        ..config("udp", &first, ProtocolConfig::Udp(Default::default()))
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

/// Nobody would notice that the requests still go to the old ones.
#[test]
fn new_targets_that_would_have_no_effect_are_refused() {
    let agent = Agent::start();
    let http = recording::http();
    let udp = recording::udp_echo();
    let of_type = |plugin_type, source: String| {
        Some(PluginConfig {
            plugin_type,
            source: source.into(),
            limits: Default::default(),
        })
    };
    let url = format!("http://{}/", http.addr);
    let hybrid = format!(
        "function configure() return {{ method = 'GET', url_patterns = {{
            {{ pattern = '{url}', weight = 1 }} }} }} end"
    );
    let fixed = format!("function generate(ctx) return {{ url = '{url}' }} end");
    let rhai = format!("fn generate(ctx) {{ #{{ url: \"{url}\" }} }}");
    let own = format!(
        "function generate(ctx) return {{ payload = 'x', target = '{}' }} end",
        udp.addr
    );
    let without = "function generate(ctx) return { payload = 'x' } end";
    let makes_urls = "makes the URLs itself and has no update_targets";
    for (scheme, server, plugin, expected) in [
        (
            "http",
            &http,
            of_type(PluginType::Hybrid, hybrid),
            Some("configure()"),
        ),
        ("http", &http, lua(&fixed), Some(makes_urls)),
        (
            "http",
            &http,
            of_type(PluginType::Rhai, rhai),
            Some(makes_urls),
        ),
        ("http", &http, None, None),
        (
            "udp",
            &udp,
            lua(&own),
            Some("without a target of their own"),
        ),
        ("udp", &udp, lua(without), None),
    ] {
        let protocol = match scheme {
            "udp" => ProtocolConfig::Udp(Default::default()),
            _ => ProtocolConfig::default(),
        };
        let test = TestConfig {
            duration: Duration::from_secs(300),
            plugin,
            ..config(scheme, server, protocol)
        };
        let before = server.requests().len();
        assert_eq!(agent.start_test(&test).0, 200);
        wait_until("a request arrives", || server.requests().len() > before);
        let targets = json!({ "targets": [format!("{scheme}://{}", server.addr)] });
        let (status, error) = agent.send("PUT", "/targets", &targets);
        match expected {
            Some(reason) => {
                assert_eq!(status, 409, "{:?}", test.plugin);
                assert!(error.contains(reason), "{error}");
            }
            None => assert_eq!(status, 200, "{:?}: {error}", test.plugin),
        }
        assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
        agent.finish();
    }
}

/// Without waiting for the end of a control interval.
#[test]
fn a_running_test_changes_its_rate_at_once() {
    let agent = Agent::start();
    let target = recording::http();
    let test = TestConfig {
        duration: Duration::from_secs(300),
        control_interval: Duration::from_secs(60),
        rate: RateConfig::Static { rps: 2.0 },
        ..config("http", &target, ProtocolConfig::default())
    };
    assert_eq!(agent.start_test(&test).0, 200);
    let fast = json!({ "rps": 200.0 });
    let set_rate = json!({ "action": "set_rate", "rps": 200.0 });
    let started = Instant::now();
    for (method, path, body, is_fast) in [
        ("PUT", "/hold", &fast, true),
        ("DELETE", "/hold", &json!({}), false),
        ("PUT", "/rate", &fast, true),
        ("DELETE", "/hold", &json!({}), false),
        ("PUT", "/controller", &set_rate, true),
    ] {
        let (status, error) = agent.send(method, path, body);
        assert_eq!(status, 200, "{method} {path}: {error}");
        loop {
            let before = target.requests().len();
            std::thread::sleep(Duration::from_millis(500));
            if (target.requests().len() - before > 20) == is_fast {
                break;
            }
            let waited = started.elapsed();
            assert!(
                waited < Duration::from_secs(50),
                "{method} {path} did nothing"
            );
        }
    }
    assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
    agent.finish();
    // It is not only about the rate that was asked for.
    let notes = &agent.get("/test/result")["notes"];
    let held = "somebody held the rate at 200 requests/s";
    assert!(
        notes[0].as_str().unwrap_or_default().starts_with(held),
        "{notes}"
    );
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
        ..config("udp", &first, ProtocolConfig::Udp(Default::default()))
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

/// A test whose rate goes by a signal that somebody has to send, and that is missed after
/// so many ticks of 3 seconds.
fn by_load(server: &Recording, stale_after_ticks: u32) -> TestConfig {
    let load = SetpointConstraintConfig {
        id: "load".into(),
        metric: MetricRef::External(ExternalMetricRef {
            name: "load".into(),
            direction: Default::default(),
            stale_after_ticks,
            on_missing: Default::default(),
        }),
        smoother: None,
        target: 10.0,
        gains: GainsConfig::Manual {
            kp: 0.3,
            ki_per_s: 0.1,
            kd_s: 0.1,
        },
    };
    TestConfig {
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
        ..config("http", server, ProtocolConfig::default())
    }
}

#[test]
fn pushed_signals_reach_the_rate_controller() {
    let agent = Agent::start();
    let server = recording::http();
    let test = by_load(&server, 3);
    assert_eq!(agent.start_test(&test).0, 200);
    // The load is far above its setpoint, so the rate has to come down.
    let overload = json!({"name": "load", "value": 1000.0});
    wait_until("the rate falls", || {
        assert_eq!(agent.send("PUT", "/signal", &overload).0, 200);
        let rps = agent.get("/status")["target_rps"].as_f64().unwrap();
        rps > 0.0 && rps < 50.0
    });
    assert_eq!(agent.send("POST", "/stop", &json!({})).0, 200);
    let result = agent.finish();
    assert!(result["notes"].is_null(), "{result}");
}

/// Where there is no verdict that could say so.
#[test]
fn the_result_says_that_a_signal_was_missing() {
    let agent = Agent::start();
    let server = recording::http();
    let test = TestConfig {
        duration: Duration::from_secs(6),
        ..by_load(&server, 1)
    };
    assert_eq!(agent.start_test(&test).0, 200);
    let result = agent.finish();
    let notes = result["notes"].as_array().expect("there are notes");
    assert_eq!(notes.len(), 1, "{result}");
    let note = notes[0].as_str().unwrap();
    assert!(note.contains("'load' was never received"), "{note}");
}

/// An option that only the CLI used to act on.
#[test]
fn the_event_log_is_written_by_an_agent() {
    let dir = tempfile::tempdir().unwrap();
    let mut agent = new_server(1);
    agent.set_artifact_dir(dir.path().into());
    let agent = Agent::serve(agent);
    let server = recording::http();
    let test = TestConfig {
        event_log: Some(EventLogOutput {
            output_dir: "events".into(),
            sample_rate: 1.0,
        }),
        ..config("http", &server, ProtocolConfig::default())
    };
    // A test that does not start leaves nothing that is in the way.
    let broken = TestConfig {
        plugin: lua("this is not Lua"),
        ..test.clone()
    };
    assert_eq!(agent.start_test(&broken).0, 400);
    assert_eq!(agent.start_test(&test).0, 200);
    agent.finish();
    let log = dir.path().join("events/events_core_0.arrow");
    assert!(std::fs::metadata(log).unwrap().len() > 0);
}

/// It may be a password or a key in the wrong place.
#[test]
fn an_error_about_a_test_names_the_field_and_not_its_value() {
    let agent = Agent::start();
    let url = "http://me:c2VjcmV0@a/";
    let source = |url| serde_json::json!({"url": url, "field": "load"});
    for (field, value) in [
        ("external_metrics", url.into()),
        ("external_metrics", source(url)),
        ("external_metrics", source("http://me:c2VjcmV0@a:x/")),
        ("headers", serde_json::json!(["Authorization: c2VjcmV0"])),
        ("headers", serde_json::json!([["X-Api-Key", 8675309]])),
        (
            "header",
            serde_json::json!([["Authorization: c2VjcmV0", ""]]),
        ),
    ] {
        let mut test = serde_json::to_value(TestConfig::default()).unwrap();
        test["targets"] = serde_json::json!(["http://127.0.0.1:1/"]);
        test[if field == "header" { "headers" } else { field }] = value;
        let (status, error) = agent.send("POST", "/test/start", &test);
        assert_eq!(status, 400, "{error}");
        assert!(error.replace(' ', "_").contains(field), "{error}");
        assert!(
            !error.contains("c2VjcmV0") && !error.contains("8675309"),
            "{error}"
        );
        assert!(!error.contains("--"), "{error}");
    }
}
