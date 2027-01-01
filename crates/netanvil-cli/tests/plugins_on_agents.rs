//! Runs the real binary: a leader sends plugins of every type to two agents.

mod clients;
mod common;
mod logins;

use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use clients::https;
use common::OutputInTime;
use logins::Logins;
use netanvil_certs::testing::machine;
use netanvil_serve::Kind;
use netanvil_test_servers::recording::{self, Recording};
use netanvil_types::{PluginConfig, PluginType};
use serde_json::Value;

/// Every test pins its timer thread to the same CPU at real-time priority, so
/// tests that ran at the same time would starve each other.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// The process of an agent or a leader daemon, which ends with the test.
struct Service {
    process: Child,
    addr: String,
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Service {
    fn agent(options: &[&str]) -> Self {
        Self::start("agent", &[&["--cores", "1"], options].concat())
    }

    fn start(command: &str, options: &[&str]) -> Self {
        let port = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = port.local_addr().unwrap().to_string();
        drop(port);
        let process = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"))
            .args([command, "--listen", &addr])
            .args(options)
            .env("NETANVIL_CERTS", machine().dir().path())
            .env("RUST_LOG", "off")
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let service = Self { process, addr };
        let deadline = Instant::now() + Duration::from_secs(30);
        while TcpStream::connect(&service.addr).is_err() {
            assert!(Instant::now() < deadline, "{command} does not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        service
    }

    /// Submit a test to this leader daemon, and return why it failed.
    fn failure_of(
        &self,
        logins: &Logins,
        plugin: &Plugin,
        plugin_type: PluginType,
        url: &str,
    ) -> String {
        let client = https(&logins.files(Kind::Operator));
        let plugin = PluginConfig {
            plugin_type,
            source: plugin.content.clone(),
            limits: Default::default(),
        };
        let test = serde_json::json!({
            "targets": [url],
            "duration": "1s",
            "rate": { "type": "Static", "rps": 10 },
            "plugin": plugin,
        });
        let tests = format!("https://{}/tests", self.addr);
        let reply = client.post(&tests).json(&test).send().unwrap();
        let submitted: Value = reply.json().unwrap();
        let id = submitted["test"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{submitted}"));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let reply = client.get(format!("{tests}/{id}")).send().unwrap();
            let test: Value = reply.json().unwrap();
            if let Some(error) = test["error"].as_str() {
                return error.into();
            }
            assert!(Instant::now() < deadline, "{test}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// A leader and its agents.
struct Cluster {
    agents: [Service; 2],
    dir: tempfile::TempDir,
}

impl Cluster {
    fn start(agent_options: &[&str]) -> Self {
        Self {
            agents: [Service::agent(agent_options), Service::agent(agent_options)],
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn workers(&self) -> String {
        self.agents.each_ref().map(|a| a.addr.as_str()).join(",")
    }

    fn daemon(&self) -> (Service, Logins) {
        let results = self.dir.path().join("results");
        let logins = Logins::at(&results);
        let results = results.to_str().unwrap();
        let workers = self.workers();
        let options = ["--workers", &workers, "--results-dir", results];
        (Service::start("leader-server", &options), logins)
    }

    fn file(&self, name: &str, content: &[u8]) -> PathBuf {
        let path = self.dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    /// Run a test of one second. On a busy machine, agents may send only some of
    /// the requests.
    fn run(&self, plugin: &Plugin, more: &[&str]) -> Output {
        let path = self.file(plugin.file, &plugin.content);
        let workers = self.workers();
        Command::new(env!("CARGO_BIN_EXE_netanvil-cli"))
            .args(["leader", "--workers", &workers, "--plugin"])
            .arg(path)
            .args(plugin.options)
            .args(["--rps", "40", "--duration", "1s", "--output", "json"])
            .args(more)
            .env("NETANVIL_CERTS", machine().dir().path())
            .env("RUST_LOG", "off")
            .output_in_time()
            .unwrap()
    }

    /// Run a plugin against `server`, check that both agents took part, and
    /// return what they sent.
    fn requests(&self, plugin: &Plugin, scheme: &str, server: &Recording) -> Vec<String> {
        let earlier = server.requests().len();
        let url = format!("{scheme}://{}", server.addr);
        let output = self.run(plugin, &["--url", &url]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let what = format!("{} with {scheme}", plugin.file);
        assert!(output.status.success(), "{what}: {stderr}");
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        let counts = ["total_errors", "generator_errors"].map(|name| result[name].as_u64());
        assert_eq!(counts, [Some(0); 2], "{what}: {result}");
        for agent in result["agents"].as_array().unwrap() {
            assert!(
                agent["total_requests"].as_u64() > Some(0),
                "{what}: {agent}"
            );
        }
        let requests: Vec<String> = server
            .requests()
            .iter()
            .skip(earlier)
            .map(|r| String::from_utf8_lossy(r).into_owned())
            .collect();
        assert_eq!(result["total_requests"], requests.len(), "{what}");
        requests
    }
}

struct Plugin {
    /// Its extension decides about the type.
    file: &'static str,
    content: Vec<u8>,
    options: &'static [&'static str],
}

fn plugin(file: &'static str, content: impl Into<Vec<u8>>) -> Plugin {
    Plugin {
        file,
        content: content.into(),
        options: &[],
    }
}

/// A module that always returns the same request, given in the text format of
/// WebAssembly. Texts in it start with their length.
fn wasm(request: &str, length: usize) -> Plugin {
    let text = format!(
        r#"(module
            (memory (export "memory") 1)
            (data (i32.const 1024) "{request}")
            (func (export "get_input_buf_ptr") (result i32) i32.const 4096)
            (func (export "get_output_buf_ptr") (result i32) i32.const 1024)
            (func (export "init") (param i32) (result i32) i32.const 0)
            (func (export "update_targets") (param i32) (result i32) i32.const 0)
            (func (export "generate") (param i32) (result i32) i32.const {length}))"#,
    );
    plugin("generator.wasm", text)
}

/// Agents that accept all plugins that this build supports.
fn permissive() -> Cluster {
    Cluster::start(if cfg!(feature = "v8") {
        &["--allow-js-plugins"]
    } else {
        &[]
    })
}

#[test]
fn plugins_run_on_agents_with_every_protocol() {
    let _alone = alone();
    let cluster = permissive();
    type Case = (
        &'static str,
        fn() -> Recording,
        &'static str,
        Plugin,
        &'static str,
    );
    let cases: [Case; 4] = [
        (
            "tcp",
            recording::tcp_echo,
            "payload: 'hello'",
            wasm("\\05hello", 6),
            "hello",
        ),
        (
            "udp",
            recording::udp_echo,
            "payload: 'hello'",
            wasm("\\05hello", 6),
            "hello",
        ),
        (
            "dns",
            recording::dns,
            "query_name: 'example.com', query_type: 'AAAA'",
            wasm("\\0bexample.com\\04AAAA", 17),
            "example.com 28 true",
        ),
        (
            "redis",
            recording::redis,
            "command: 'PING'",
            wasm("\\04PING", 5),
            "PING",
        ),
    ];
    for (scheme, start_server, request, wasm, expected) in cases {
        let lua = request.replace(": ", " = ");
        let rhai = request.replace('\'', "\"");
        let mut plugins = vec![
            plugin(
                "generator.lua",
                format!("function generate(ctx) return {{ {lua} }} end"),
            ),
            plugin(
                "generator.rhai",
                format!("fn generate(ctx) {{ #{{ {rhai} }} }}"),
            ),
            wasm,
        ];
        if cfg!(feature = "v8") {
            plugins.push(plugin(
                "generator.js",
                format!("function generate(ctx) {{ return {{ {request} }} }}"),
            ));
        }
        if cfg!(feature = "python") {
            let names = ["payload", "query_name", "query_type", "command"];
            let dict = names.iter().fold(request.to_string(), |dict, name| {
                dict.replace(&format!("{name}:"), &format!("'{name}':"))
            });
            plugins.push(plugin(
                "generator.py",
                format!("def generate(ctx): return {{ {dict} }}"),
            ));
        }
        for plugin in plugins {
            let requests = cluster.requests(&plugin, scheme, &start_server());
            assert!(
                requests.iter().all(|r| r == expected),
                "{} with {scheme}: {requests:?}",
                plugin.file
            );
        }
    }
}

/// What `docs/plugins.md` says about several agents.
#[test]
fn agents_use_the_same_ids_but_different_random_numbers() {
    let _alone = alone();
    let cluster = permissive();
    let server = recording::http();
    let url = format!("http://{}", server.addr);
    let hybrid = Plugin {
        options: &["--plugin-type", "hybrid"],
        ..plugin(
            "hybrid.lua",
            format!(
                "function configure()
                    local agent = math.random(2^30)
                    local pattern = '{url}/hybrid/{{request_id}}/{{core_id}}/' .. agent
                    return {{ url_patterns = {{ {{ pattern = pattern, weight = 1 }} }} }}
                end"
            ),
        )
    };
    let lua = plugin(
        "generator.lua",
        "local instance = math.random(2^30)
        function init(targets) target = targets[1] end
        function generate(ctx)
            local path = table.concat({ ctx.request_id, ctx.core_id, instance }, '/')
            return { url = target .. '/lua/' .. path }
        end",
    );
    let rhai = plugin(
        "generator.rhai",
        "fn generate(ctx) {
            #{ url: `${targets[0]}/rhai/${ctx.request_id}/${ctx.core_id}/` }
        }",
    );
    let wasm = plugin(
        "guest.wasm",
        include_bytes!("../../netanvil-plugin/testdata/netanvil_guest_wasm.wasm"),
    );
    let js = plugin(
        "generator.js",
        "const instance = Math.floor(Math.random() * 2 ** 30);
        let target;
        function init(targets) { target = targets[0]; }
        function generate(ctx) {
            return { url: `${target}/js/${ctx.request_id}/${ctx.core_id}/${instance}` };
        }",
    );
    let python = plugin(
        "generator.py",
        "import random
instance = random.getrandbits(30)
def init(targets):
    global target
    target = targets[0]
def generate(ctx):
    return {'url': f'{target}/python/{ctx.request_id}/{ctx.core_id}/{instance}'}",
    );
    let mut cases = vec![
        (hybrid, "GET /hybrid/0/0/", true),
        (lua, "GET /lua/0/0/", true),
        (rhai, "GET /rhai/0/0/", false),
        (wasm, "GET /?seq=0&core=0 ", false),
    ];
    if cfg!(feature = "v8") {
        cases.push((js, "GET /js/0/0/", true));
    }
    if cfg!(feature = "python") {
        cases.push((python, "GET /python/0/0/", true));
    }
    for (plugin, first, random) in cases {
        let requests = cluster.requests(&plugin, "http", &server);
        let first: Vec<_> = requests.iter().filter(|r| r.starts_with(first)).collect();
        assert_eq!(first.len(), 2, "{}: {requests:?}", plugin.file);
        if random {
            assert_ne!(first[0], first[1], "{}", plugin.file);
        }
    }
}

/// The same reason in the same words, wherever the test is started.
#[test]
fn agents_refuse_javascript_unless_they_were_told_to_accept_it() {
    let _alone = alone();
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let script = format!("function generate(ctx) {{ return {{ url: '{url}' }} }}");
    let reason = if cfg!(feature = "v8") {
        "--allow-js-plugins"
    } else {
        "JavaScript support is not built in; rebuild with `--features v8`"
    };

    let cluster = Cluster::start(&[]);
    let plugin = plugin("generator.js", script);
    let output = cluster.run(&plugin, &["--url", &url]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    for expected in ["2 of 2 agents", reason] {
        assert!(stderr.contains(expected), "{stderr}");
    }

    let (daemon, logins) = cluster.daemon();
    let error = daemon.failure_of(&logins, &plugin, PluginType::Js, &url);
    assert!(error.contains(reason), "{error}");
    assert!(server.requests().is_empty());

    // A plugin of one's own needs no permission.
    let output = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"))
        .args(["test", "--cores", "1", "--duration", "1s", "--url", &url])
        .arg("--plugin")
        .arg(cluster.file(plugin.file, &plugin.content))
        .env("RUST_LOG", "off")
        .output_in_time()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if cfg!(feature = "v8") {
        assert!(output.status.success(), "{stderr}");
        return;
    }
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains(reason), "{stderr}");

    // There is nothing to allow in a build without it.
    let output = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"))
        .args(["agent", "--listen", "127.0.0.1:0", "--allow-js-plugins"])
        .output_in_time()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains(reason), "{stderr}");
}

#[test]
fn a_leader_needs_no_url_for_a_plugin_that_has_its_own() {
    let _alone = alone();
    let server = recording::http();
    let script = format!(
        "function generate(ctx) return {{ url = 'http://{}/' }} end",
        server.addr
    );
    let output = Cluster::start(&[]).run(&plugin("generator.lua", script), &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!server.requests().is_empty());
}
