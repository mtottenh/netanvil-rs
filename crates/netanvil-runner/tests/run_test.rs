//! End-to-end: a `TestConfig` goes in, and the servers record what was sent.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arrow_array::{Array, BooleanArray};
use arrow_ipc::reader::StreamReader;
use netanvil_core::{SendPermit, TestResult, WorkerCommand, WorkersObserver, WorkersUpdate};
#[cfg(feature = "v8")]
use netanvil_runner::allow_js_plugins;
use netanvil_runner::{prepare, prepare_on, run, Hooks, Machine};
use netanvil_test_servers::recording::{self, Recording};
use netanvil_types::{
    ConnectionPolicy, DnsProtocolConfig, DnsQueryType, EventLogOutput, HttpProtocolConfig,
    NetAnvilError, Placement, PluginConfig, PluginType, ProtocolConfig, RateConfig,
    RedisProtocolConfig, Result, SaturationAssessment, TcpFraming, TcpProtocolConfig, TcpTestMode,
    TestConfig, UdpMatching, UdpProtocolConfig, ValueDistribution,
};

/// Tests that generate load run one at a time: they expect every request to be
/// answered in time, timer threads spin at real-time priority, and there may be
/// few CPUs.
fn alone() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn config(targets: &[String], protocol: ProtocolConfig) -> TestConfig {
    TestConfig {
        targets: targets.to_vec(),
        duration: Duration::from_secs(1),
        // Slow enough that requests do not overlap on a busy machine.
        rate: RateConfig::Static { rps: 10.0 },
        cores: 1,
        timeout: Some(Duration::from_secs(5)),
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
    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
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
    let _alone = alone();
    let server = recording::http();
    let base = config(
        &[format!("{}/native", url(&server, "http"))],
        ProtocolConfig::default(),
    );
    run_clean(TestConfig {
        protocol: ProtocolConfig::Http(HttpProtocolConfig {
            method: "PUT".into(),
            ..Default::default()
        }),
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
    let _alone = alone();
    let options = TcpProtocolConfig {
        payload: b"native".to_vec(),
        framing: TcpFraming::LengthPrefixed { width: 2 },
        ..Default::default()
    };
    let server = recording::tcp_echo();
    let base = config(&[url(&server, "tcp")], ProtocolConfig::Tcp(options.clone()));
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

/// The server decides how long a reply is. Here it returns what it got.
#[test]
fn tcp_replies_may_be_large_unless_there_is_a_limit() {
    let _alone = alone();
    let server = netanvil_test_servers::tcp::start_tcp_echo();
    let target = format!("tcp://{}", server.addr);
    let base = |framing: &str| TcpProtocolConfig {
        payload: vec![b'x'; 200_000],
        framing: framing.parse().unwrap(),
        ..Default::default()
    };
    for (framing, size) in [("length-prefix:4", 200_004), ("delimiter", 200_002)] {
        for plugin in [None, lua("{ payload = string.rep('x', 200000) }")] {
            let run = |options| {
                let protocol = ProtocolConfig::Tcp(options);
                let mut config = config(std::slice::from_ref(&target), protocol);
                config.plugin = plugin.clone();
                run(config, Hooks::default()).unwrap()
            };
            let result = run(base(framing));
            assert_eq!(result.total_errors, 0, "{framing}: {:?}", result.counts);
            let received = result.total_bytes_received;
            assert_eq!(received, result.total_requests * size);
            let limited = run(TcpProtocolConfig {
                max_response_bytes: 199_999,
                ..base(framing)
            });
            assert_eq!(limited.total_errors, limited.total_requests, "{framing}");
        }
    }
}

#[test]
fn tcp_plugin_uses_the_configured_mode() {
    let _alone = alone();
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
            ProtocolConfig::Tcp(options),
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
    let _alone = alone();
    let server = recording::udp_echo();
    let options = UdpProtocolConfig {
        payload: b"native".to_vec(),
        ..Default::default()
    };
    let base = config(&[url(&server, "udp")], ProtocolConfig::Udp(options));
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
    let _alone = alone();
    let server = recording::dns();
    let options = DnsProtocolConfig {
        domains: vec!["a.example".into(), "b.example".into()],
        query_type: DnsQueryType::AAAA,
        recursion: false,
    };
    let base = config(&[url(&server, "dns")], ProtocolConfig::Dns(options));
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
    let _alone = alone();
    let server = recording::redis();
    let options = RedisProtocolConfig {
        password: Some("secret".into()),
        db: Some(3),
        command: "SET".into(),
        args: vec!["k".into(), "v".into()],
        ..Default::default()
    };
    let base = config(&[url(&server, "redis")], ProtocolConfig::Redis(options));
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

#[test]
fn connection_policy_applies_to_redis() {
    let _alone = alone();
    for policy in [ConnectionPolicy::KeepAlive, ConnectionPolicy::AlwaysNew] {
        let server = recording::redis();
        let options = RedisProtocolConfig {
            command: "PING".into(),
            ..Default::default()
        };
        let mut config = config(&[url(&server, "redis")], ProtocolConfig::Redis(options));
        config.protocol.connections_mut().unwrap().connection_policy = policy.clone();
        let result = run_clean(config);
        let expected = match policy {
            ConnectionPolicy::KeepAlive => 1,
            _ => result.total_requests as usize,
        };
        assert_eq!(server.connections(), expected, "{policy:?}");
    }
}

/// Every runtime gets the body of a response of every protocol: `on_response`
/// puts five bytes of it into the next request.
#[test]
fn plugins_get_the_bodies_of_responses() {
    let _alone = alone();
    #[cfg(feature = "v8")]
    allow_js_plugins().unwrap();
    let tcp = ProtocolConfig::Tcp(TcpProtocolConfig {
        framing: TcpFraming::LengthPrefixed { width: 2 },
        ..Default::default()
    });
    let udp = |matching| {
        ProtocolConfig::Udp(UdpProtocolConfig {
            matching,
            ..Default::default()
        })
    };
    // The servers for TCP and UDP return the request. The one for DNS returns
    // the question, which follows 12 bytes and the length of the name.
    type Case = (
        ProtocolConfig,
        fn() -> Recording,
        &'static str,
        Relay,
        [&'static str; 2],
    );
    let echo = |request| Relay {
        request,
        length: 5,
        at: 0,
        status: "none",
    };
    let cases: [Case; 5] = [
        (
            tcp,
            recording::tcp_echo,
            "tcp",
            echo("payload = X"),
            ["\0\u{5}first", "\0\r<first>none 5"],
        ),
        (
            udp(UdpMatching::Raw),
            recording::udp_echo,
            "udp",
            echo("payload = X"),
            ["first", "<first>none 5"],
        ),
        (
            udp(UdpMatching::Sequenced),
            recording::udp_echo,
            "udp",
            echo("payload = X"),
            ["first", "<first>none 5"],
        ),
        (
            ProtocolConfig::Dns(Default::default()),
            recording::dns,
            "dns",
            Relay {
                request: "query_name = X",
                length: 23,
                at: 13,
                status: "0",
            },
            ["first 1 true", "<first>0 23 1 true"],
        ),
        (
            ProtocolConfig::Redis(Default::default()),
            recording::redis,
            "redis",
            Relay {
                request: "command = X",
                length: 5,
                at: 0,
                status: "0",
            },
            ["first", "<+OK\r\n>0 5"],
        ),
    ];
    for (protocol, serve, scheme, relay, expected) in cases {
        for plugin in relay.plugins() {
            let server = serve();
            let runtime = plugin.plugin_type;
            run_clean(TestConfig {
                plugin: Some(plugin),
                ..config(&[url(&server, scheme)], protocol.clone())
            });
            let seen = server.distinct().concat();
            let [first, second] = expected;
            assert!(seen.contains(first), "{scheme} {runtime:?}: {seen:?}");
            // The module for WASM only does the simplest thing.
            let second = match runtime {
                PluginType::Wasm => &second[second.find('<').unwrap()..second.find('>').unwrap()],
                _ => second,
            };
            assert!(seen.contains(second), "{scheme} {runtime:?}: {seen:?}");
        }
    }
}

/// A plugin whose first request is `first`. Later ones have `<`, five bytes of the
/// last response from `at` on, `>`, the status, and the length of the body.
struct Relay {
    /// With `X` in place of the text.
    request: &'static str,
    length: usize,
    at: usize,
    /// As a script sees it.
    status: &'static str,
}

impl Relay {
    fn plugins(&self) -> Vec<PluginConfig> {
        let (from, to) = (self.at, self.at + 5);
        let request = |text| self.request.replace("X", text);
        let colons = |text| request(text).replace(" =", ":");
        let lua = format!(
            "local text = 'first'
            function generate() return {{ {} }} end
            function response_config() return {{ body = true }} end
            function on_response(r)
                text = '<' .. r.body:sub({from} + 1, {to}) .. '>' .. (r.status or 'none') .. ' ' .. #r.body
            end",
            request("text")
        );
        let rhai = format!(
            "let text = \"first\";
            fn generate(ctx) {{ #{{ {} }} }}
            fn response_config() {{ #{{ body: \"bytes\" }} }}
            fn on_response(r) {{
                let status = if r.status == () {{ \"none\" }} else {{ r.status }};
                text = \"<\" + r.body.extract({from}, 5).as_string() + \">\" + status + \" \" + r.body.len();
            }}",
            colons("text")
        );
        let mut plugins = vec![
            plugin(PluginType::Lua, lua),
            plugin(PluginType::Rhai, rhai),
            plugin(PluginType::Wasm, self.wasm()),
        ];
        if cfg!(feature = "v8") {
            let js = format!(
                "let text = 'first';
                function generate() {{ return {{ {} }}; }}
                function response_config() {{ return {{ body: 'bytes' }}; }}
                function on_response(r) {{
                    const part = String.fromCharCode(...r.body.slice({from}, {to}));
                    text = `<${{part}}>${{r.status ?? 'none'}} ${{r.body.length}}`;
                }}",
                colons("text")
            );
            plugins.push(plugin(PluginType::Js, js));
        }
        if cfg!(feature = "python") {
            let dict = (self.request.split(", "))
                .map(|field| format!("'{}", field.replacen(" =", "':", 1)))
                .collect::<Vec<_>>();
            let python = format!(
                "text = 'first'
def generate(ctx): return {{ {} }}
def response_config(): return {{'body': 'bytes'}}
def on_response(r):
    global text
    part = r.body[{from}:{to}].decode()
    text = f'<{{part}}>{{\"none\" if r.status is None else r.status}} {{len(r.body)}}'",
                dict.join(", ").replace("X", "text")
            );
            plugins.push(plugin(PluginType::Python, python));
        }
        plugins.into_iter().flatten().collect()
    }

    /// The encoding of a response that is not an error: 40 bytes, no error, no
    /// headers, a body, its length, and the body itself. That of a request
    /// begins with the length of the text.
    fn wasm(&self) -> String {
        let (length, from) = (self.length, 4096 + 44 + self.at);
        let status = self.status.parse().unwrap_or(0);
        let last = from + 4;
        format!(
            r#"(module
                (memory (export "memory") 2)
                (data (i32.const 1024) "\05first")
                (func (export "get_input_buf_ptr") (result i32) i32.const 4096)
                (func (export "get_output_buf_ptr") (result i32) i32.const 1024)
                (func (export "init") (param i32) (result i32) i32.const 0)
                (func (export "update_targets") (param i32) (result i32) i32.const 0)
                (func (export "generate") (param i32) (result i32)
                    (i32.add (i32.const 1) (i32.load8_u (i32.const 1024))))
                (func (export "response_config") (result i32) i32.const 2)
                (func (export "on_response") (param i32) (result i32)
                    (if (i32.ne (i32.load8_u (i32.const 4138)) (i32.const 1)) (then unreachable))
                    (if (i32.ne (i32.load8_u (i32.const 4139)) (i32.const {length})) (then unreachable))
                    (if (i32.ne (i32.load16_u (i32.const 4104)) (i32.const {status})) (then unreachable))
                    (i32.store8 (i32.const 1024) (i32.const 6))
                    (i32.store8 (i32.const 1025) (i32.const 60))
                    (i32.store (i32.const 1026) (i32.load (i32.const {from})))
                    (i32.store8 (i32.const 1030) (i32.load8_u (i32.const {last})))
                    i32.const 0))"#
        )
    }
}

/// Otherwise a plugin would wait for them in vain.
#[test]
fn bodies_that_never_come_are_refused() {
    let tcp = |mode, expect_response, size| {
        ProtocolConfig::Tcp(TcpProtocolConfig {
            mode,
            expect_response,
            response_size: ValueDistribution::Fixed(size),
            ..Default::default()
        })
    };
    let udp = ProtocolConfig::Udp(UdpProtocolConfig {
        expect_response: false,
        ..Default::default()
    });
    for (protocol, expected) in [
        (tcp(TcpTestMode::Echo, false, 0), "nothing waits for them"),
        (tcp(TcpTestMode::Sink, true, 0), "in sink mode"),
        (tcp(TcpTestMode::Source, true, 100), "in source mode"),
        (tcp(TcpTestMode::Bidir, true, 100), "in bidir mode"),
        (tcp(TcpTestMode::RR, true, 0), "response size of 0"),
        (udp, "nothing waits for them"),
    ] {
        let scheme = match protocol {
            ProtocolConfig::Udp(_) => "udp",
            _ => "tcp",
        };
        let asking = |what: &str| TestConfig {
            plugin: plugin(
                PluginType::Lua,
                format!(
                    "function generate() return {{ payload = 'x' }} end
                    function on_response() end
                    function response_config() return {{ {what} }} end"
                ),
            ),
            ..config(&[format!("{scheme}://127.0.0.1:9")], protocol.clone())
        };
        rejects(asking("body = true"), expected);
        prepare(asking("headers = true")).map(drop).unwrap();
    }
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
    let _alone = alone();
    // The wire form of a UDP request: payload bytes, optional payload text.
    let request = (Vec::<u8>::new(), Some("from wasm"));
    let configured = recording::udp_echo();
    let own = recording::udp_echo();
    let base = config(
        &[url(&configured, "udp")],
        ProtocolConfig::Udp(UdpProtocolConfig::default()),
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
    let _alone = alone();
    allow_js_plugins().unwrap();
    let server = recording::redis();
    run_clean(TestConfig {
        plugin: plugin(
            PluginType::Js,
            "function generate(ctx) { return { command: 'ECHO', args: ['js'] }; }",
        ),
        ..config(
            &[url(&server, "redis")],
            ProtocolConfig::Redis(Default::default()),
        )
    });
    assert_eq!(server.distinct(), ["ECHO js"]);
}

#[cfg(feature = "python")]
#[test]
fn python_plugin_reaches_the_configured_target() {
    let _alone = alone();
    let server = recording::redis();
    run_clean(TestConfig {
        plugin: plugin(
            PluginType::Python,
            "def generate(ctx): return {'command': 'ECHO', 'args': ['python']}",
        ),
        ..config(
            &[url(&server, "redis")],
            ProtocolConfig::Redis(Default::default()),
        )
    });
    assert_eq!(server.distinct(), ["ECHO python"]);
}

#[test]
fn plugin_requests_alternate_between_targets() {
    let _alone = alone();
    let servers = [recording::dns(), recording::dns()];
    run_clean(TestConfig {
        plugin: lua("{ query_name = 'x' }"),
        ..config(
            &servers.each_ref().map(|s| url(s, "dns")),
            ProtocolConfig::Dns(Default::default()),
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
    let _alone = alone();
    let configured = recording::tcp_echo();
    let own = recording::tcp_echo();
    run_clean(TestConfig {
        plugin: lua(&format!(
            "{{ payload = 'x', target = 'localhost:{}' }}",
            own.addr.port()
        )),
        ..config(
            &[url(&configured, "tcp")],
            ProtocolConfig::Tcp(Default::default()),
        )
    });
    assert!(!own.requests().is_empty());
    assert!(configured.requests().is_empty());
}

#[test]
fn host_name_targets_resolve() {
    let _alone = alone();
    let server = recording::tcp_echo();
    let options = TcpProtocolConfig {
        payload: b"x".to_vec(),
        ..Default::default()
    };
    run_clean(config(
        &[format!("tcp://localhost:{}", server.addr.port())],
        ProtocolConfig::Tcp(options),
    ));
    assert!(!server.requests().is_empty());
}

/// Runs a plugin whose `generate()` fails on every `period`-th call against
/// each protocol.
fn failing_generate(period: u64, check: impl Fn(&str, &Recording, Result<TestResult>)) {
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
            "tcp" => ProtocolConfig::Tcp(Default::default()),
            "udp" => ProtocolConfig::Udp(Default::default()),
            "dns" => ProtocolConfig::Dns(Default::default()),
            "redis" => ProtocolConfig::Redis(Default::default()),
            _ => ProtocolConfig::default(),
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
        );
        check(scheme, &server, result);
    }
}

#[test]
fn a_test_in_which_the_generator_always_fails_has_failed() {
    let _alone = alone();
    failing_generate(1, |scheme, server, result| {
        let error = result.expect_err(scheme).to_string();
        assert!(error.contains("no request was sent"), "{scheme}: {error}");
        assert!(server.requests().is_empty(), "{scheme}");
    });
}

/// The failures reach no server and are kept apart from what was sent.
#[test]
fn generator_failures_do_not_disturb_the_other_requests() {
    let _alone = alone();
    failing_generate(2, |scheme, server, result| {
        let result = result.unwrap();
        let (sent, failed) = (result.total_requests, result.generator_errors);
        assert!(failed > 0, "{scheme}");
        assert_eq!(failed, (sent + failed) / 2, "{scheme}");
        assert_eq!(result.total_errors, 0, "{scheme}: {:?}", result.counts);
        assert_eq!(server.requests().len() as u64, sent, "{scheme}");
        assert!(server.distinct().len() <= 1, "{scheme}");
    });
}

#[test]
fn generator_errors_count_towards_the_error_limit() {
    let _alone = alone();
    let server = recording::http();
    let script = "local n, target = 0
        function init(targets) target = targets[1] end
        function generate(ctx)
            n = n + 1
            if n > 5 then error('boom') end
            return { method = 'GET', url = target }
        end";
    let result = run(
        TestConfig {
            duration: Duration::from_secs(60),
            max_errors: Some(5),
            plugin: plugin(PluginType::Lua, script),
            ..config(&[url(&server, "http")], ProtocolConfig::default())
        },
        Hooks::default(),
    )
    .unwrap();
    assert!(result.duration < Duration::from_secs(30), "{result:?}");
    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
}

/// The same for each runtime: every second call never returns. Those requests
/// are counted and not sent, and the others are.
#[test]
fn a_plugin_that_exceeds_a_limit_only_loses_that_request() {
    #[cfg(feature = "v8")]
    allow_js_plugins().unwrap();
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
        plugin(
            PluginType::Rhai,
            format!(
                "fn generate(ctx) {{
                    counter += 1;
                    while counter % 2 == 0 {{}}
                    #{{ method: \"GET\", url: \"{url}\" }}
                }}"
            ),
        ),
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
    #[cfg(feature = "python")]
    plugins.push(plugin(
        PluginType::Python,
        format!(
            "n = 0
def generate(ctx):
    global n
    n += 1
    while n % 2 == 0: pass
    return {{'method': 'GET', 'url': '{url}'}}"
        ),
    ));
    for mut plugin in plugins {
        let before = server.requests().len() as u64;
        plugin.as_mut().unwrap().limits.call_timeout = Duration::from_millis(50);
        let kind = plugin.as_ref().unwrap().plugin_type;
        let result = run(
            TestConfig {
                plugin,
                ..config(std::slice::from_ref(&url), ProtocolConfig::default())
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
    allow_js_plugins().unwrap();
    for (plugin_type, source) in [
        (PluginType::Lua, "while true do end".to_string()),
        (PluginType::Hybrid, "while true do end".to_string()),
        (PluginType::Rhai, "fn generate(ctx) {} loop {}".to_string()),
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
        #[cfg(feature = "python")]
        (PluginType::Python, "while True: pass".to_string()),
    ] {
        let mut plugin = plugin(plugin_type, source);
        plugin.as_mut().unwrap().limits.load_timeout = Duration::from_millis(100);
        let bad = TestConfig {
            plugin,
            ..config(&["http://127.0.0.1:9".into()], ProtocolConfig::default())
        };
        rejects(
            bad,
            "loading the plugin took longer than the limit of 100ms",
        );
    }
}

/// Builds contain either LuaJIT or Lua 5.4.
#[test]
fn lua_plugins_run_in_the_interpreter_of_the_build() {
    let server = recording::http();
    let url = url(&server, "http");
    let script = format!(
        "function generate()
            return {{ url = '{url}/' .. _VERSION:gsub(' ', '-') .. (bit and '-bit' or '') }}
        end"
    );
    run_clean(TestConfig {
        plugin: plugin(PluginType::Lua, script),
        ..config(&[url], ProtocolConfig::default())
    });
    let expected = if cfg!(feature = "lua54") {
        "GET /Lua-5.4 HTTP/1.1"
    } else {
        "GET /Lua-5.1-bit HTTP/1.1"
    };
    assert_eq!(server.distinct(), [expected]);
}

/// Far more requests are waiting than the plugin can fail in time.
#[test]
fn a_test_can_be_stopped_while_its_plugin_hangs() {
    let _alone = alone();
    let (command_tx, command_rx) = flume::unbounded();
    let hooks = Hooks::new()
        .commands(command_rx)
        .on_progress(move |_| drop(command_tx.send(WorkerCommand::Stop)));
    let mut plugin = plugin(PluginType::Lua, "function generate() while true do end end");
    plugin.as_mut().unwrap().limits.call_timeout = Duration::from_millis(300);
    let started = Instant::now();
    let result = run(
        TestConfig {
            duration: Duration::from_secs(600),
            // The queue is full long before the stop after one second. If it was
            // not, the result would be the error that the generator always fails.
            rate: RateConfig::Static { rps: 5000.0 },
            // It is not this that ends the test.
            drain_timeout: Some(Duration::from_secs(60)),
            plugin,
            ..config(&["http://127.0.0.1:9".into()], ProtocolConfig::default())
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
    let _alone = alone();
    let mut plugin = plugin(PluginType::Lua, "function generate() while true do end end");
    plugin.as_mut().unwrap().limits.call_timeout = Duration::from_millis(8_000);
    let error = run(
        TestConfig {
            duration: Duration::from_secs(1),
            drain_timeout: Some(Duration::ZERO),
            plugin,
            ..config(&["http://127.0.0.1:9".into()], ProtocolConfig::default())
        },
        Hooks::new(),
    )
    .unwrap_err();
    // Without the wait, the worker could not have reported this.
    let error = error.to_string();
    assert!(error.contains("failed all 1 times"), "{error}");
}

#[test]
fn unusable_configurations_are_rejected_before_the_start() {
    let tcp = || {
        ProtocolConfig::Tcp(TcpProtocolConfig {
            payload: b"ping".to_vec(),
            ..Default::default()
        })
    };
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
        (PluginType::Rhai, "let x = ;", "Rhai"),
        (PluginType::Rhai, "let x = 1;", "generate"),
        #[cfg(not(feature = "v8"))]
        (PluginType::Js, "function generate() {}", "v8"),
        #[cfg(not(feature = "python"))]
        (
            PluginType::Python,
            "def generate(ctx): pass",
            "--features python",
        ),
    ] {
        rejects(
            TestConfig {
                plugin: plugin(plugin_type, source),
                ..config(&target(), tcp())
            },
            expected,
        );
    }

    let http = || config(&["http://127.0.0.1:9".into()], ProtocolConfig::default());
    rejects(
        TestConfig {
            plugin: plugin(PluginType::Hybrid, "function configure() return {} end"),
            ..http()
        },
        "url_patterns",
    );
    rejects(
        TestConfig { protocol: ProtocolConfig::Http(HttpProtocolConfig {
            tls_client: Some(
                serde_json::from_str(
                    r#"{"client_cert": "/nonexistent/cert.pem", "client_key": "/nonexistent/key.pem"}"#,
                )
                .unwrap(),
            ),..Default::default()}),
            ..config(&["https://127.0.0.1:9".into()], ProtocolConfig::default())
        },
        "client certificate: neither PEM",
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
    let _alone = alone();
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
        ..config(&[url(&server, "http")], ProtocolConfig::default())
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
    let _alone = alone();
    let (tx, rx) = flume::bounded(1);
    let bad = TestConfig {
        plugin: lua("{"),
        ..config(&["http://127.0.0.1:9".into()], ProtocolConfig::default())
    };
    assert!(run(bad, Hooks::new().ready(tx)).is_err());
    assert_eq!(rx.recv(), Err(flume::RecvError::Disconnected));
}

#[test]
fn event_log_names_the_protocol() {
    let _alone = alone();
    let server = recording::udp_echo();
    let dir = tempfile::tempdir().unwrap();
    run_clean(TestConfig {
        event_log: Some(EventLogOutput {
            output_dir: dir.path().join("new").to_str().unwrap().into(),
            sample_rate: 1.0,
        }),
        ..config(
            &[url(&server, "udp")],
            ProtocolConfig::Udp(Default::default()),
        )
    });
    let log = std::fs::read(dir.path().join("new/events_core_0.arrow")).unwrap();
    assert!(log.windows(6).any(|w| w == b"udpudp"));
    assert!(!log.windows(4).any(|w| w == b"http"));
}

/// Another test may write to the directory after this one has been checked.
#[test]
fn an_event_log_is_never_written_over() {
    let _alone = alone();
    let server = recording::http();
    let dir = tempfile::tempdir().unwrap();
    let test = prepare(TestConfig {
        cores: 2,
        event_log: Some(EventLogOutput {
            output_dir: dir.path().to_str().unwrap().into(),
            sample_rate: 1.0,
        }),
        ..config(&[url(&server, "http")], ProtocolConfig::default())
    })
    .unwrap();
    let log = dir.path().join("events_core_1.arrow");
    std::fs::write(&log, "precious").unwrap();

    let error = test.run(Hooks::default()).unwrap_err();
    assert!(matches!(error, NetAnvilError::Config(_)), "{error}");
    let error = error.to_string();
    assert!(error.contains("events_core_1.arrow"), "{error}");
    assert!(error.contains("use another directory"), "{error}");
    assert_eq!(std::fs::read(&log).unwrap(), b"precious");
    // The file that it had created for its first core is gone.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    assert!(server.requests().is_empty());
}

/// The test is ready, and then somebody else decides that it does not begin.
#[test]
fn a_test_that_does_not_start_leaves_no_files() {
    let _alone = alone();
    let server = recording::http();
    let dir = tempfile::tempdir().unwrap();
    let test = TestConfig {
        cores: 2,
        rate: serde_json::from_str(
            r#"{"type": "Adaptive", "bounds": {"min_rps": 1.0, "max_rps": 10.0}, "constraints": []}"#,
        )
        .unwrap(),
        control_trace: Some(dir.path().join("trace").to_str().unwrap().into()),
        event_log: Some(EventLogOutput {
            output_dir: dir.path().join("events").to_str().unwrap().into(),
            sample_rate: 1.0,
        }),
        ..config(&[url(&server, "http")], ProtocolConfig::default())
    };
    let left = || {
        let logs = std::fs::read_dir(dir.path().join("events"))
            .unwrap()
            .count();
        (logs, dir.path().join("trace").exists())
    };

    let (gate, closed) = flume::bounded(1);
    drop(gate);
    let error = run(test.clone(), Hooks::new().start_gate(closed)).unwrap_err();
    assert!(error.to_string().contains("cancelled"), "{error}");
    assert_eq!(left(), (0, false));

    let (ready, nobody) = flume::bounded(1);
    drop(nobody);
    let error = run(test.clone(), Hooks::new().ready(ready)).unwrap_err();
    assert!(error.to_string().contains("nobody waits"), "{error}");
    assert_eq!(left(), (0, false));

    // A trace that was there before is not this test's to remove or to change.
    std::fs::write(dir.path().join("trace"), "old").unwrap();
    let (gate, closed) = flume::bounded(1);
    drop(gate);
    run(test, Hooks::new().start_gate(closed)).unwrap_err();
    assert_eq!(left(), (0, true));
    assert_eq!(std::fs::read(dir.path().join("trace")).unwrap(), b"old");
    assert!(server.requests().is_empty());
}

/// Also one that has sent nothing. A control trace from before is emptied then.
#[test]
fn a_test_that_is_stopped_after_its_start_keeps_its_log() {
    let _alone = alone();
    let server = recording::http();
    for old_trace in [None, Some("left over\n".repeat(1000))] {
        let dir = tempfile::tempdir().unwrap();
        let trace = dir.path().join("trace");
        if let Some(old) = &old_trace {
            std::fs::write(&trace, old).unwrap();
        }
        let test = TestConfig {
            duration: Duration::from_secs(60),
            rate: serde_json::from_str(
                r#"{"type": "Adaptive", "bounds": {"min_rps": 1.0, "max_rps": 10.0}, "constraints": []}"#,
            )
            .unwrap(),
            control_trace: Some(trace.to_str().unwrap().into()),
            event_log: Some(EventLogOutput {
                output_dir: dir.path().to_str().unwrap().into(),
                sample_rate: 1.0,
            }),
            ..config(&[url(&server, "http")], ProtocolConfig::default())
        };
        let permit = SendPermit::unlimited();
        permit.allow_requests(0);
        // Stopped by its first tick, which shows that it has started.
        let (commands, received) = flume::unbounded();
        let hooks = Hooks::new()
            .send_permit(permit)
            .commands(received)
            .on_window(move |_, _| drop(commands.send(WorkerCommand::StopNow)));
        run(test, hooks).unwrap();
        assert!(dir.path().join("events_core_0.arrow").is_file());
        let written = std::fs::read_to_string(&trace).unwrap();
        assert!(!written.contains("left over"), "{written}");
        assert!(server.requests().is_empty());
    }
}

/// Without the warmup, the log has the requests of the result.
#[test]
fn event_log_marks_the_requests_of_the_warmup() {
    let _alone = alone();
    let server = recording::http();
    let dir = tempfile::tempdir().unwrap();
    let result = run_clean(TestConfig {
        duration: Duration::from_secs(2),
        warmup: Some(Duration::from_secs(1)),
        event_log: Some(EventLogOutput {
            output_dir: dir.path().to_str().unwrap().into(),
            sample_rate: 1.0,
        }),
        ..config(&[url(&server, "http")], ProtocolConfig::default())
    });

    let file = std::fs::File::open(dir.path().join("events_core_0.arrow")).unwrap();
    // Rows of the warmup, and measured ones.
    let mut rows = [0, 0];
    for batch in StreamReader::try_new(file, None).unwrap() {
        let batch = batch.unwrap();
        let column = batch.column_by_name("warmup").expect("a column `warmup`");
        let column = column.as_any().downcast_ref::<BooleanArray>().unwrap();
        for warmup in column {
            rows[usize::from(!warmup.unwrap())] += 1;
        }
    }
    assert!(rows[0] > 0, "{rows:?}");
    assert_eq!(rows[1], result.total_requests);
    assert_eq!(rows[0] + rows[1], server.requests().len() as u64);
}

/// The log and the results classify status codes by the same threshold.
#[test]
fn event_log_uses_the_configured_error_threshold() {
    let _alone = alone();
    let server = recording::http(); // always answers 200
    for (threshold, is_error) in [(200, true), (201, false)] {
        let dir = tempfile::tempdir().unwrap();
        let test = TestConfig {
            event_log: Some(EventLogOutput {
                output_dir: dir.path().to_str().unwrap().into(),
                sample_rate: 1.0,
            }),
            protocol: ProtocolConfig::Http(HttpProtocolConfig {
                error_threshold: threshold,
                ..Default::default()
            }),
            ..config(&[url(&server, "http")], ProtocolConfig::default())
        };
        let result = run(test, Hooks::default()).unwrap();
        assert_eq!(result.total_errors > 0, is_error, "{:?}", result.counts);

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
    let _alone = alone();
    for bandwidth in [None, Some(1_000_000_000)] {
        let server = recording::http();
        // Full-width digits, which mean 127.
        let target = format!(
            "http://\u{ff11}\u{ff12}\u{ff17}.0.0.1:{}/",
            server.addr.port()
        );
        run_clean(TestConfig {
            protocol: ProtocolConfig::Http(HttpProtocolConfig {
                bandwidth,
                ..Default::default()
            }),
            ..config(&[target], ProtocolConfig::default())
        });
        assert!(!server.requests().is_empty());
    }
}

#[test]
fn hooks_connect_the_caller_to_the_test() {
    let _alone = alone();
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
        ..config(&[url(&server, "http")], ProtocolConfig::default())
    };
    run(long, hooks).unwrap();

    assert!(started.elapsed() < Duration::from_secs(30), "stop ignored");
    assert_eq!(ready_rx.recv(), Ok(()));
    let seen: Vec<_> = seen_rx.drain().collect();
    assert!(seen.contains(&"signals") && seen.contains(&"progress"));
}

struct Onlooker(flume::Sender<Vec<u64>>);

impl WorkersObserver for Onlooker {
    fn is_interested(&self) -> bool {
        true
    }

    fn update(&mut self, update: &WorkersUpdate) {
        let requests = update.workers.iter().map(|w| w.counts.requests);
        let _ = self.0.send(requests.collect());
    }
}

/// Whoever looks at a test learns what each worker does and which CPU it has, and
/// changes nothing by that.
#[test]
fn an_onlooker_sees_the_workers_and_changes_nothing() {
    let _alone = alone();
    let server = recording::http();
    let test = || config(&[url(&server, "http")], Default::default());
    let planned = run_clean(test()).saturation.in_flight_capacity;

    let (_command_tx, command_rx) = flume::unbounded();
    let (layout_tx, layout_rx) = flume::unbounded();
    let (seen_tx, seen_rx) = flume::unbounded();
    let hooks = Hooks::new()
        .commands(command_rx)
        .keep_in_flight_limit()
        .on_layout(move |layout| {
            let _ = layout_tx.send(layout.clone());
        })
        .watch_workers(Onlooker(seen_tx));
    let result = run(test(), hooks).unwrap();
    assert_eq!(result.saturation.in_flight_capacity, planned);
    assert_eq!(layout_rx.drain().count(), 1);
    let seen: Vec<_> = seen_rx.drain().collect();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].len() == 1 && seen[0][0] > 0, "{seen:?}");
}

/// The gate, the signal and the commands of a caller are those of the engine.
/// What a test does while it waits, and that the wait is not part of it, is
/// stated to the millisecond in `engine_with_target.rs` of netanvil-core.
#[test]
fn a_ready_test_waits_for_the_go_ahead() {
    let _alone = alone();
    let server = recording::http();
    let start = |gate, commands| {
        let test = config(&[url(&server, "http")], ProtocolConfig::default());
        let (ready_tx, ready_rx) = flume::bounded(1);
        let run = std::thread::spawn(move || {
            let hooks = Hooks::new()
                .ready(ready_tx)
                .start_gate(gate)
                .commands(commands);
            run(test, hooks)
        });
        ready_rx.recv().unwrap();
        run
    };

    // Closing the gate or stopping the test: no load.
    let (gate_tx, gate_rx) = flume::bounded(1);
    let cancelled = start(gate_rx, flume::unbounded().1);
    drop(gate_tx);
    let error = cancelled.join().unwrap().unwrap_err().to_string();
    assert!(error.contains("cancelled before it started"), "{error}");
    let (_gate_tx, gate_rx) = flume::bounded(1);
    let (command_tx, command_rx) = flume::unbounded();
    let stopped = start(gate_rx, command_rx);
    command_tx.send(WorkerCommand::Stop).unwrap();
    let error = stopped.join().unwrap().unwrap_err().to_string();
    assert!(error.contains("stopped before"), "{error}");
    assert!(server.requests().is_empty());

    let (gate_tx, gate_rx) = flume::bounded(1);
    let started = start(gate_rx, flume::unbounded().1);
    assert!(server.requests().is_empty(), "load before the go-ahead");
    gate_tx.send(Placement::alone(1)).unwrap();
    let result = started.join().unwrap().unwrap();
    // The wait is not part of the test.
    assert!(result.total_requests >= 8, "{result:?}");
    assert!(result.duration <= Duration::from_secs(1));
}

#[test]
fn windows_and_final_histograms_agree_with_the_totals() {
    let _alone = alone();
    let server = recording::http();
    let (window_tx, window_rx) = flume::unbounded();
    let (drain_tx, drain_rx) = flume::bounded(1);
    let hooks = Hooks::new()
        .on_window(move |window, measured| {
            let _ = window_tx.send((
                window.total_requests(),
                window.histogram().len(),
                measured.total_requests(),
            ));
        })
        .on_drain(move || drain_tx.send(()).unwrap());
    let result = run(
        config(&[url(&server, "http")], ProtocolConfig::default()),
        hooks,
    )
    .unwrap();
    assert_eq!(drain_rx.try_recv(), Ok(()));
    let histograms = &result.histograms;
    assert_eq!(histograms.response_time.len(), result.total_requests);
    assert_eq!(histograms.service_time.len(), result.total_requests);
    let windows: Vec<_> = window_rx.drain().collect();
    assert!(!windows.is_empty());
    let mut seen = 0;
    for (requests, samples, measured) in windows {
        assert_eq!(requests, samples);
        seen += requests;
        assert_eq!(measured, seen, "there is no warmup");
    }
    assert!(seen > 0 && seen <= result.total_requests);
}

/// The threshold is about HTTP status codes. A DNS response code is reported in
/// the same field, but means something else: that a name does not exist is a valid
/// answer.
#[test]
fn the_http_error_threshold_does_not_apply_to_other_protocols() {
    let _alone = alone();
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let target = format!("dns://{}", socket.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut packet = [0; 512];
        while let Ok((n, from)) = socket.recv_from(&mut packet) {
            packet[2] |= 0x80; // a response
            packet[3] = 3; // no such name
            let _ = socket.send_to(&packet[..n], from);
        }
    });
    let options = DnsProtocolConfig {
        domains: vec!["a.example".into()],
        ..Default::default()
    };
    let protocol = ProtocolConfig::Dns(options);
    run_clean(config(std::slice::from_ref(&target), protocol));
}

/// Such as those of signals.
#[test]
fn commands_that_can_only_stop_a_test_do_not_raise_the_in_flight_limit() {
    let _alone = alone();
    let (_only_stop, stop) = flume::unbounded();
    let (_all, all) = flume::unbounded();
    for (hooks, expected) in [
        // 50 per second, for at most 30 seconds each.
        (Hooks::new().commands(stop).keep_in_flight_limit(), 1500),
        (Hooks::new().commands(all), 4096),
    ] {
        let config = TestConfig {
            rate: RateConfig::Static { rps: 50.0 },
            timeout: Some(Duration::from_secs(30)),
            ..config(
                &[format!("http://{}/", recording::http().addr)],
                ProtocolConfig::default(),
            )
        };
        let result = run(config, hooks).unwrap();
        assert_eq!(result.saturation.in_flight_capacity, expected);
    }
}

/// What the kernel says before a test and what it says afterwards.
#[test]
fn a_result_tells_which_limits_of_the_machine_mattered() {
    let _alone = alone();
    let kernel = tempfile::tempdir().unwrap();
    let write = |file: &str, content: &str| {
        let path = kernel.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    write("proc/sys/net/ipv4/ip_local_port_range", "40000 40009\n");
    write("proc/self/cgroup", "0::/\n");
    write("sys/fs/cgroup/cpu.max", "100000 100000\n");
    write("sys/fs/cgroup/cpu.stat", "nr_periods 7\nnr_throttled 0\n");

    let server = recording::http();
    let mut config = config(
        &[format!("http://{}/", server.addr)],
        ProtocolConfig::default(),
    );
    config.duration = Duration::from_secs(60);
    config.protocol.connections_mut().unwrap().max_connections = Some(20);
    let load = config.planned_load();
    let test = prepare_on(&Machine::at(kernel.path(), None), config, load).unwrap();
    let before = test.warnings().to_vec();
    assert_eq!(before.len(), 1, "{before:?}");
    assert!(before[0].contains("only has 10 local ports"), "{before:?}");

    let (command_tx, command_rx) = flume::unbounded();
    let (ready_tx, ready_rx) = flume::bounded(1);
    let hooks = Hooks::new().commands(command_rx).ready(ready_tx);
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            ready_rx.recv().unwrap();
            write("sys/fs/cgroup/cpu.stat", "nr_periods 17\nnr_throttled 5\n");
            command_tx.send(WorkerCommand::Stop).unwrap();
        });
        test.run(hooks).unwrap()
    });
    let [first, second] = &result.warnings[..] else {
        panic!("{:?}", result.warnings)
    };
    assert_eq!(*first, before[0]);
    assert!(second.contains("in 5 of 10 periods"), "{second}");
}

#[test]
fn sockets_by_default_leave_some_local_ports() {
    let _alone = alone();
    let kernel = tempfile::tempdir().unwrap();
    let range = kernel.path().join("proc/sys/net/ipv4/ip_local_port_range");
    std::fs::create_dir_all(range.parent().unwrap()).unwrap();
    std::fs::write(range, "40000 40009\n").unwrap();

    let udp = ProtocolConfig::Udp(UdpProtocolConfig {
        payload: b"x".to_vec(),
        ..Default::default()
    });
    let dns = ProtocolConfig::Dns(DnsProtocolConfig {
        domains: vec!["a.example".into()],
        ..Default::default()
    });
    for (scheme, protocol) in [("udp", udp), ("dns", dns)] {
        // Never answers, so that each request needs a socket of its own.
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let target = format!("{scheme}://{}", server.local_addr().unwrap());
        let clients = std::thread::spawn(move || {
            let mut clients = std::collections::HashSet::new();
            let mut first = None;
            while let Ok((_, client)) = server.recv_from(&mut [0; 512]) {
                // After a second, the datagrams count as lost, and their sockets
                // are replaced.
                let first = *first.get_or_insert_with(std::time::Instant::now);
                if first.elapsed() > Duration::from_millis(800) {
                    break;
                }
                clients.insert(client);
            }
            clients.len()
        });
        let mut config = config(&[target], protocol);
        config.duration = Duration::from_millis(400);
        config.rate = RateConfig::Static { rps: 100.0 };
        config.drain_timeout = Some(Duration::from_millis(100));
        let load = config.planned_load();
        let test = prepare_on(&Machine::at(kernel.path(), None), config, load).unwrap();
        test.run(Hooks::default()).unwrap();
        let clients = clients.join().unwrap();
        assert!((2..=9).contains(&clients), "{scheme}: {clients}");
    }
}
