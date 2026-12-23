//! End-to-end: a `TestConfig` goes in, and the servers record what was sent.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arrow_array::{Array, BooleanArray};
use arrow_ipc::reader::StreamReader;
use netanvil_core::{TestResult, WorkerCommand};
#[cfg(feature = "v8")]
use netanvil_runner::allow_js_plugins;
use netanvil_runner::{prepare, run, Hooks};
use netanvil_test_servers::recording::{self, Recording};
use netanvil_types::{
    ConnectionConfig, DnsProtocolConfig, DnsQueryType, EventLogOutput, PluginConfig, PluginType,
    ProtocolConfig, RateConfig, RedisProtocolConfig, SaturationAssessment, TcpFraming,
    TcpProtocolConfig, TcpTestMode, TestConfig, UdpProtocolConfig, ValueDistribution,
};

fn config(targets: &[String], protocol: Option<ProtocolConfig>) -> TestConfig {
    TestConfig {
        targets: targets.to_vec(),
        duration: Duration::from_secs(1),
        // Slow enough that requests do not overlap on a busy machine.
        rate: RateConfig::Static { rps: 10.0 },
        num_cores: 1,
        connections: ConnectionConfig {
            request_timeout: Duration::from_secs(5),
            ..Default::default()
        },
        control_interval: Duration::from_secs(1),
        protocol,
        ..Default::default()
    }
}

fn plugin(plugin_type: PluginType, source: impl Into<Vec<u8>>) -> Option<PluginConfig> {
    Some(PluginConfig {
        plugin_type,
        source: source.into(),
        limits: Default::default(),
    })
}

/// A Lua plugin whose `generate()` returns `table`.
fn lua(table: &str) -> Option<PluginConfig> {
    plugin(
        PluginType::Lua,
        format!("function generate(ctx) return {table} end"),
    )
}

#[track_caller]
fn run_clean(config: TestConfig) -> TestResult {
    let result = run(config, Hooks::default()).unwrap();
    assert!(result.total_requests > 0, "no requests completed");
    assert_eq!(result.total_errors, 0);
    result
}

#[track_caller]
fn rejects(config: TestConfig, expected: &str) {
    let error = prepare(config).err().expect("must be rejected").to_string();
    assert!(error.contains(expected), "{error:?} vs {expected:?}");
}

fn url(server: &Recording, scheme: &str) -> String {
    format!("{scheme}://{}", server.addr)
}

/// Every protocol, natively and with a plugin that names no target.
#[test]
fn http_native_and_plugin() {
    let server = recording::http();
    let base = config(&[format!("{}/native", url(&server, "http"))], None);
    run_clean(TestConfig {
        method: "PUT".into(),
        ..base.clone()
    });
    assert_eq!(server.distinct(), ["PUT /native HTTP/1.1"]);

    let server = recording::http();
    let script = "local t; function init(targets) t = targets[1] end
        function generate(ctx)
            return { method = 'POST', url = t .. '/lua', body = 'hello' }
        end";
    run_clean(TestConfig {
        targets: vec![url(&server, "http")],
        plugin: plugin(PluginType::Lua, script),
        ..base.clone()
    });
    assert_eq!(server.distinct(), ["POST /lua HTTP/1.1 hello"]);

    let server = recording::http();
    let script = format!(
        "function configure() return {{
            method = 'GET',
            url_patterns = {{ {{ pattern = '{}/hybrid', weight = 1 }} }},
        }} end",
        url(&server, "http")
    );
    run_clean(TestConfig {
        targets: vec![],
        plugin: plugin(PluginType::Hybrid, script),
        ..base
    });
    assert_eq!(server.distinct(), ["GET /hybrid HTTP/1.1"]);
}

#[test]
fn tcp_native_and_plugin() {
    let options = TcpProtocolConfig {
        payload: b"native".to_vec(),
        framing: TcpFraming::LengthPrefixed { width: 2 },
        ..Default::default()
    };
    let server = recording::tcp_echo();
    let base = config(
        &[url(&server, "tcp")],
        Some(ProtocolConfig::Tcp(options.clone())),
    );
    run_clean(base.clone());
    assert_eq!(server.distinct(), ["\0\u{6}native"]);

    // The plugin supplies the payload; framing still comes from the config.
    let server = recording::tcp_echo();
    run_clean(TestConfig {
        targets: vec![url(&server, "tcp")],
        plugin: lua("{ payload = 'from lua' }"),
        ..base
    });
    assert_eq!(server.distinct(), ["\0\u{8}from lua"]);
}

#[test]
fn tcp_plugin_uses_the_configured_mode() {
    let server = netanvil_test_servers::tcp::start_tcp_echo();
    let options = TcpProtocolConfig {
        mode: TcpTestMode::RR,
        response_size: ValueDistribution::Fixed(1000),
        ..Default::default()
    };
    let result = run_clean(TestConfig {
        plugin: lua("{ payload = 'ping' }"),
        ..config(
            &[format!("tcp://{}", server.addr)],
            Some(ProtocolConfig::Tcp(options)),
        )
    });
    assert_eq!(
        result.total_bytes_received,
        result.total_requests * 1000,
        "the server must be asked for 1000-byte responses"
    );
}

#[test]
fn udp_native_and_plugin() {
    let server = recording::udp_echo();
    let options = UdpProtocolConfig {
        payload: b"native".to_vec(),
        expect_response: true,
    };
    let base = config(&[url(&server, "udp")], Some(ProtocolConfig::Udp(options)));
    run_clean(base.clone());
    assert!(server.requests().iter().all(|r| r.ends_with(b"native")));

    let server = recording::udp_echo();
    run_clean(TestConfig {
        targets: vec![url(&server, "udp")],
        plugin: lua("{ payload = 'from lua' }"),
        ..base
    });
    assert_eq!(server.distinct(), ["from lua"]);
}

#[test]
fn dns_native_and_plugin() {
    let server = recording::dns();
    let options = DnsProtocolConfig {
        domains: vec!["a.example".into(), "b.example".into()],
        query_type: DnsQueryType::AAAA,
        recursion: false,
    };
    let base = config(&[url(&server, "dns")], Some(ProtocolConfig::Dns(options)));
    run_clean(base.clone());
    assert_eq!(
        server.distinct(),
        ["a.example 28 false", "b.example 28 false"]
    );

    // Type and recursion default to the config when the plugin omits them.
    let server = recording::dns();
    run_clean(TestConfig {
        targets: vec![url(&server, "dns")],
        plugin: lua("{ query_name = 'lua.example' }"),
        ..base
    });
    assert_eq!(server.distinct(), ["lua.example 28 false"]);
}

#[test]
fn redis_native_and_plugin() {
    let server = recording::redis();
    let options = RedisProtocolConfig {
        password: Some("secret".into()),
        db: Some(3),
        command: "SET".into(),
        args: vec!["k".into(), "v".into()],
    };
    let base = config(
        &[url(&server, "redis")],
        Some(ProtocolConfig::Redis(options)),
    );
    run_clean(base.clone());
    assert_eq!(server.distinct(), ["AUTH secret", "SELECT 3", "SET k v"]);

    let server = recording::redis();
    run_clean(TestConfig {
        targets: vec![url(&server, "redis")],
        plugin: lua("{ command = 'GET', args = { 'lua' } }"),
        ..base
    });
    assert_eq!(server.distinct(), ["AUTH secret", "GET lua", "SELECT 3"]);
}

/// A guest that always returns `output`.
fn wasm_module(output: &[u8]) -> String {
    let data: String = output.iter().map(|b| format!("\\{b:02x}")).collect();
    format!(
        r#"(module
            (memory (export "memory") 1)
            (data (i32.const 1024) "{data}")
            (func (export "get_input_buf_ptr") (result i32) i32.const 4096)
            (func (export "get_output_buf_ptr") (result i32) i32.const 1024)
            (func (export "init") (param i32) (result i32) i32.const 0)
            (func (export "update_targets") (param i32) (result i32) i32.const 0)
            (func (export "generate") (param i32) (result i32) i32.const {}))"#,
        output.len()
    )
}

#[test]
fn wasm_plugin_reaches_the_configured_or_its_own_target() {
    // The wire form of a UDP request: payload bytes, optional payload text.
    let request = (Vec::<u8>::new(), Some("from wasm"));
    let configured = recording::udp_echo();
    let own = recording::udp_echo();
    let base = config(
        &[url(&configured, "udp")],
        Some(ProtocolConfig::Udp(UdpProtocolConfig::default())),
    );

    let bytes = postcard::to_stdvec(&request).unwrap();
    run_clean(TestConfig {
        plugin: plugin(PluginType::Wasm, wasm_module(&bytes)),
        ..base.clone()
    });
    assert_eq!(configured.distinct(), ["from wasm"]);
    let before = configured.requests().len();

    let bytes = postcard::to_stdvec(&(request, Some(own.addr.to_string()))).unwrap();
    run_clean(TestConfig {
        plugin: plugin(PluginType::Wasm, wasm_module(&bytes)),
        ..base
    });
    assert_eq!(own.distinct(), ["from wasm"]);
    assert_eq!(configured.requests().len(), before);
}

#[cfg(feature = "v8")]
#[test]
fn js_plugin_reaches_the_configured_target() {
    allow_js_plugins();
    let server = recording::redis();
    run_clean(TestConfig {
        plugin: plugin(
            PluginType::Js,
            "function generate(ctx) { return { command: 'ECHO', args: ['js'] }; }",
        ),
        ..config(
            &[url(&server, "redis")],
            Some(ProtocolConfig::Redis(Default::default())),
        )
    });
    assert_eq!(server.distinct(), ["ECHO js"]);
}

#[test]
fn plugin_requests_alternate_between_targets() {
    let servers = [recording::dns(), recording::dns()];
    run_clean(TestConfig {
        plugin: lua("{ query_name = 'x' }"),
        ..config(
            &servers.each_ref().map(|s| url(s, "dns")),
            Some(ProtocolConfig::Dns(Default::default())),
        )
    });
    let counts = servers.each_ref().map(|s| s.requests().len());
    assert!(
        counts[0] > 1 && counts[0].abs_diff(counts[1]) <= 1,
        "{counts:?}"
    );
}

#[test]
fn plugin_target_wins_over_the_configured_one() {
    let configured = recording::tcp_echo();
    let own = recording::tcp_echo();
    run_clean(TestConfig {
        plugin: lua(&format!(
            "{{ payload = 'x', target = 'localhost:{}' }}",
            own.addr.port()
        )),
        ..config(
            &[url(&configured, "tcp")],
            Some(ProtocolConfig::Tcp(Default::default())),
        )
    });
    assert!(!own.requests().is_empty());
    assert!(configured.requests().is_empty());
}

#[test]
fn host_name_targets_resolve() {
    let server = recording::tcp_echo();
    let options = TcpProtocolConfig {
        payload: b"x".to_vec(),
        ..Default::default()
    };
    run_clean(config(
        &[format!("tcp://localhost:{}", server.addr.port())],
        Some(ProtocolConfig::Tcp(options)),
    ));
    assert!(!server.requests().is_empty());
}

/// Runs a plugin whose `generate()` fails on every `period`-th call against
/// each protocol, and checks that the failures reach no server and are kept
/// apart from the requests that were sent.
fn failing_generate(period: u64) {
    let good = [
        (recording::tcp_echo(), "tcp", "{ payload = 'x' }"),
        (recording::udp_echo(), "udp", "{ payload = 'x' }"),
        (recording::dns(), "dns", "{ query_name = 'a.example' }"),
        (
            recording::redis(),
            "redis",
            "{ command = 'GET', args = {'k'} }",
        ),
        (
            recording::http(),
            "http",
            "{ method = 'GET', url = target }",
        ),
    ];
    for (server, scheme, table) in good {
        let protocol = match scheme {
            "tcp" => Some(ProtocolConfig::Tcp(Default::default())),
            "udp" => Some(ProtocolConfig::Udp(Default::default())),
            "dns" => Some(ProtocolConfig::Dns(Default::default())),
            "redis" => Some(ProtocolConfig::Redis(Default::default())),
            _ => None,
        };
        let script = format!(
            "local n, target = 0
            function init(targets) target = targets[1] end
            function generate(ctx)
                n = n + 1
                if n % {period} == 0 then error('boom') end
                return {table}
            end"
        );
        let result = run(
            TestConfig {
                rate: RateConfig::Static { rps: 20.0 },
                plugin: plugin(PluginType::Lua, script),
                ..config(&[url(&server, scheme)], protocol)
            },
            Hooks::default(),
        )
        .unwrap();
        let (sent, failed) = (result.total_requests, result.generator_errors);
        assert!(failed > 0, "{scheme}");
        assert_eq!(failed, (sent + failed) / period, "{scheme}");
        assert_eq!(result.total_errors, 0, "{scheme}");
        assert_eq!(server.requests().len() as u64, sent, "{scheme}");
        assert!(server.distinct().len() <= 1, "{scheme}");
    }
}

#[test]
fn a_generator_that_always_fails_sends_nothing() {
    failing_generate(1);
}

#[test]
fn generator_failures_do_not_disturb_the_other_requests() {
    failing_generate(2);
}

/// The same for each runtime: every second call never returns. Those requests
/// are counted and not sent, and the others are.
#[test]
fn a_plugin_that_exceeds_a_limit_only_loses_that_request() {
    #[cfg(feature = "v8")]
    allow_js_plugins();
    let endless_wasm = |url: &str| {
        wasm_module(&postcard::to_stdvec(&("GET", url)).unwrap()).replace(
            r#"(func (export "generate") (param i32) (result i32)"#,
            r#"(global $calls (mut i32) (i32.const 0))
            (func (export "generate") (param i32) (result i32)
                (global.set $calls (i32.add (global.get $calls) (i32.const 1)))
                (if (i32.eqz (i32.rem_u (global.get $calls) (i32.const 2)))
                    (then (loop $forever (br $forever))))"#,
        )
    };
    let endless_lua = |url: &str| {
        format!(
            "local n = 0
            function generate()
                n = n + 1
                while n % 2 == 0 do end
                return {{ method = 'GET', url = '{url}' }}
            end"
        )
    };
    let server = recording::http();
    let url = url(&server, "http");
    #[allow(unused_mut)]
    let mut plugins = vec![
        plugin(PluginType::Lua, endless_lua(&url)),
        plugin(PluginType::Wasm, endless_wasm(&url)),
    ];
    #[cfg(feature = "v8")]
    plugins.push(plugin(
        PluginType::Js,
        format!(
            "let n = 0;
            function generate() {{
                n++;
                while (n % 2 == 0) {{}}
                return {{ method: 'GET', url: '{url}' }};
            }}"
        ),
    ));
    for mut plugin in plugins {
        let before = server.requests().len() as u64;
        plugin.as_mut().unwrap().limits.call_timeout_ms = 50;
        let kind = plugin.as_ref().unwrap().plugin_type;
        let result = run(
            TestConfig {
                plugin,
                ..config(std::slice::from_ref(&url), None)
            },
            Hooks::default(),
        )
        .unwrap();
        let (sent, failed) = (result.total_requests, result.generator_errors);
        assert!(
            sent > 0 && failed > 0,
            "{kind:?}: {sent} sent, {failed} failed"
        );
        assert!(
            sent.abs_diff(failed) <= 1,
            "{kind:?}: {sent} sent, {failed} failed"
        );
        assert_eq!(server.requests().len() as u64 - before, sent, "{kind:?}");
    }
}

#[test]
fn a_plugin_that_never_finishes_loading_fails_the_start() {
    #[cfg(feature = "v8")]
    allow_js_plugins();
    for (plugin_type, source) in [
        (PluginType::Lua, "while true do end".to_string()),
        (PluginType::Hybrid, "while true do end".to_string()),
        (
            PluginType::Wasm,
            wasm_module(b"x").replace(
                r#"(func (export "init") (param i32) (result i32)"#,
                r#"(func (export "init") (param i32) (result i32)
                    (loop $forever (br $forever))"#,
            ),
        ),
        #[cfg(feature = "v8")]
        (PluginType::Js, "while (true) {}".to_string()),
    ] {
        let mut plugin = plugin(plugin_type, source);
        plugin.as_mut().unwrap().limits.load_timeout_ms = 100;
        let bad = TestConfig {
            plugin,
            ..config(&["http://127.0.0.1:9".into()], None)
        };
        rejects(
            bad,
            "loading the plugin took longer than the limit of 100ms",
        );
    }
}

/// Far more requests are waiting than the plugin can fail in time.
#[test]
fn a_test_can_be_stopped_while_its_plugin_hangs() {
    let (command_tx, command_rx) = flume::unbounded();
    let hooks = Hooks::new()
        .commands(command_rx)
        .on_progress(move |_| drop(command_tx.send(WorkerCommand::Stop)));
    let mut plugin = plugin(PluginType::Lua, "function generate() while true do end end");
    plugin.as_mut().unwrap().limits.call_timeout_ms = 300;
    let started = Instant::now();
    let result = run(
        TestConfig {
            duration: Duration::from_secs(600),
            rate: RateConfig::Static { rps: 1000.0 },
            // It is not this that ends the test.
            drain_timeout: Some(Duration::from_secs(60)),
            plugin,
            ..config(&["http://127.0.0.1:9".into()], None)
        },
        hooks,
    )
    .unwrap();
    // The queue holds hundreds of requests, of which each would take 300 ms.
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "stopped after {elapsed:?}"
    );
    assert!((1..30).contains(&result.generator_errors), "{result:?}");
    assert_eq!(result.total_requests, 0);
    assert!(result.abandoned_requests > 0);
    // The server has no part in this.
    assert_eq!(
        result.saturation.assessment,
        SaturationAssessment::ClientSaturated
    );
}

/// A call may take longer than the engine waits for other threads.
#[test]
fn a_test_waits_for_the_longest_call_of_its_plugin() {
    let mut plugin = plugin(PluginType::Lua, "function generate() while true do end end");
    plugin.as_mut().unwrap().limits.call_timeout_ms = 8_000;
    let result = run(
        TestConfig {
            duration: Duration::from_secs(1),
            drain_timeout: Some(Duration::ZERO),
            plugin,
            ..config(&["http://127.0.0.1:9".into()], None)
        },
        Hooks::new(),
    )
    .unwrap();
    assert_eq!(result.stuck_threads, 0);
    assert_eq!(result.generator_errors, 1);
}

#[test]
fn unusable_configurations_are_rejected_before_the_start() {
    let tcp = || Some(ProtocolConfig::Tcp(Default::default()));
    let target = || vec!["tcp://127.0.0.1:9".to_string()];

    rejects(
        config(&["tcp://no-such-host.invalid:80".into()], tcp()),
        "no-such-host.invalid",
    );
    rejects(config(&["tcp://127.0.0.1".into()], tcp()), "HOST:PORT");
    // Nothing but the validation of the whole configuration looks at this.
    rejects(
        TestConfig {
            control_interval: Duration::from_secs(300_000_000),
            ..config(&target(), tcp())
        },
        "control_interval",
    );
    for (plugin_type, source, expected) in [
        (PluginType::Lua, "function generate(", "Lua"),
        (PluginType::Lua, "x = 1", "generate"),
        (
            PluginType::Lua,
            "function generate() end function init() error('bad init') end",
            "bad init",
        ),
        (PluginType::Wasm, "not wasm", "Wasm"),
        (PluginType::Hybrid, "x = 1", "hybrid"),
        #[cfg(not(feature = "v8"))]
        (PluginType::Js, "function generate() {}", "v8"),
    ] {
        rejects(
            TestConfig {
                plugin: plugin(plugin_type, source),
                ..config(&target(), tcp())
            },
            expected,
        );
    }

    let http = || config(&["http://127.0.0.1:9".into()], None);
    rejects(
        TestConfig {
            plugin: plugin(PluginType::Hybrid, "function configure() return {} end"),
            ..http()
        },
        "url_patterns",
    );
    rejects(
        TestConfig {
            tls_client: Some(
                serde_json::from_str(
                    r#"{"client_cert": "/nonexistent/cert.pem", "client_key": "/nonexistent/key.pem"}"#,
                )
                .unwrap(),
            ),
            ..http()
        },
        "/nonexistent/cert.pem",
    );
    rejects(
        TestConfig {
            event_log: Some(EventLogOutput {
                output_dir: "/dev/null/events".into(),
                sample_rate: 1.0,
            }),
            ..http()
        },
        "/dev/null/events",
    );
}

/// Loading is checked before the start, but a script can still behave
/// differently when each core loads its own copy.
#[test]
fn a_plugin_that_fails_to_load_on_a_core_fails_the_test() {
    let server = recording::http();
    let good_until = SystemTime::now() + Duration::from_secs(5);
    let script = format!(
        "if os.time() >= {} then error('second load') end
        function generate(ctx) return {{ url = 'http://{}/' }} end",
        good_until.duration_since(UNIX_EPOCH).unwrap().as_secs(),
        server.addr
    );
    let test = prepare(TestConfig {
        plugin: plugin(PluginType::Lua, script),
        ..config(&[url(&server, "http")], None)
    })
    .unwrap();
    if let Ok(wait) = good_until.duration_since(SystemTime::now()) {
        std::thread::sleep(wait);
    }
    let error = test.run(Hooks::default()).unwrap_err().to_string();
    assert!(error.contains("second load"), "{error}");
    assert!(server.requests().is_empty());
}

#[test]
fn a_rejected_test_never_signals_readiness() {
    let (tx, rx) = flume::bounded(1);
    let bad = TestConfig {
        plugin: lua("{"),
        ..config(&["http://127.0.0.1:9".into()], None)
    };
    assert!(run(bad, Hooks::new().ready(tx)).is_err());
    assert_eq!(rx.recv(), Err(flume::RecvError::Disconnected));
}

#[test]
fn event_log_names_the_protocol() {
    let server = recording::udp_echo();
    let dir = tempfile::tempdir().unwrap();
    run_clean(TestConfig {
        event_log: Some(EventLogOutput {
            output_dir: dir.path().join("new").to_str().unwrap().into(),
            sample_rate: 1.0,
        }),
        ..config(
            &[url(&server, "udp")],
            Some(ProtocolConfig::Udp(Default::default())),
        )
    });
    let log = std::fs::read(dir.path().join("new/events_core_0.arrow")).unwrap();
    assert!(log.windows(6).any(|w| w == b"udpudp"));
    assert!(!log.windows(4).any(|w| w == b"http"));
}

/// The log and the results classify status codes by the same threshold.
#[test]
fn event_log_uses_the_configured_error_threshold() {
    let server = recording::http(); // always answers 200
    for (threshold, is_error) in [(200, true), (201, false)] {
        let dir = tempfile::tempdir().unwrap();
        let test = TestConfig {
            error_status_threshold: threshold,
            event_log: Some(EventLogOutput {
                output_dir: dir.path().to_str().unwrap().into(),
                sample_rate: 1.0,
            }),
            ..config(&[url(&server, "http")], None)
        };
        let result = run(test, Hooks::default()).unwrap();
        assert_eq!(result.total_errors > 0, is_error);

        let file = std::fs::File::open(dir.path().join("events_core_0.arrow")).unwrap();
        let mut rows = 0;
        for batch in StreamReader::try_new(file, None).unwrap() {
            let batch = batch.unwrap();
            let column = batch.column_by_name("is_error").unwrap();
            let column = column.as_any().downcast_ref::<BooleanArray>().unwrap();
            assert!(column.iter().all(|v| v == Some(is_error)), "{threshold}");
            rows += batch.num_rows();
        }
        assert!(rows > 0);
    }
}

/// Both HTTP clients, the usual one and the one behind a bandwidth limit,
/// accept what validation accepts.
#[test]
fn http_targets_may_need_normalization() {
    for bandwidth_limit_bps in [None, Some(1_000_000_000)] {
        let server = recording::http();
        // Full-width digits, which mean 127.
        let target = format!(
            "http://\u{ff11}\u{ff12}\u{ff17}.0.0.1:{}/",
            server.addr.port()
        );
        run_clean(TestConfig {
            bandwidth_limit_bps,
            ..config(&[target], None)
        });
        assert!(!server.requests().is_empty());
    }
}

#[test]
fn hooks_connect_the_caller_to_the_test() {
    let server = recording::http();
    let (command_tx, command_rx) = flume::unbounded();
    let (ready_tx, ready_rx) = flume::bounded(1);
    let (seen_tx, seen_rx) = flume::unbounded();
    let progress_tx = seen_tx.clone();

    // Stop the test from inside, once it has reported progress.
    let hooks = Hooks::new()
        .commands(command_rx)
        .ready(ready_tx)
        .pushed_signals(move || {
            let _ = seen_tx.send("signals");
            vec![("load".into(), 1.0)]
        })
        .on_progress(move |_| {
            let _ = progress_tx.send("progress");
            let _ = command_tx.send(WorkerCommand::Stop);
        });
    let started = std::time::Instant::now();
    let long = TestConfig {
        duration: Duration::from_secs(60),
        ..config(&[url(&server, "http")], None)
    };
    run(long, hooks).unwrap();

    assert!(started.elapsed() < Duration::from_secs(30), "stop ignored");
    assert_eq!(ready_rx.recv(), Ok(()));
    let seen: Vec<_> = seen_rx.drain().collect();
    assert!(seen.contains(&"signals") && seen.contains(&"progress"));
}
