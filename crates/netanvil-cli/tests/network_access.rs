//! Runs the real binary: where its services listen, and whom they let in.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use netanvil_test_servers::recording;
use netanvil_types::config::TlsClientConfig;
use netanvil_types::{EventLogOutput, TestConfig};
use serde_json::{json, Value};

const EXAMPLE: &str = "example-for-control-only";
const METRICS: &str = "example-for-metrics-only";

fn command(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_netanvil-cli"));
    command
        .args(args)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "debug,wasmtime=off,cranelift=off")
        .env_remove("NETANVIL_AGENT_TOKEN")
        .env_remove("NETANVIL_API_TOKEN")
        .env_remove("NETANVIL_METRICS_TOKEN");
    command
}

/// A process that is stopped at the end of the test.
struct Running {
    process: Child,
    log: Arc<Mutex<String>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Running {
    fn start(command: &mut Command) -> Self {
        let mut process = command
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        let (output, copy) = (process.stdout.take().unwrap(), log.clone());
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                *copy.lock().unwrap() += &(line + "\n");
            }
        });
        Self { process, log }
    }

    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    /// Where a service listens, once the log says so.
    fn addr(&self, service: &str) -> String {
        let started = Instant::now();
        loop {
            let log = self.log();
            let line = log
                .lines()
                .find(|l| l.contains(&format!("{service} listening")));
            if let Some(line) = line {
                let addr = line.split("addr=").nth(1).unwrap();
                return addr.split_whitespace().next().unwrap().into();
            }
            assert!(started.elapsed() < Duration::from_secs(30), "{log}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Run a command that has to fail, and return what it says.
fn failure(args: &[&str]) -> String {
    let mut process = command(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let status = loop {
        if let Some(status) = process.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > Duration::from_secs(30) {
            process.kill().unwrap();
            panic!("{args:?} keeps running");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut said = String::new();
    process.stderr.unwrap().read_to_string(&mut said).unwrap();
    assert!(!status.success(), "{args:?} succeeded");
    said
}

fn client() -> reqwest::blocking::Client {
    let builder = reqwest::blocking::Client::builder().no_proxy();
    builder.timeout(Duration::from_secs(30)).build().unwrap()
}

/// The status of a GET, by way of loopback.
fn get(addr: &str, path: &str, token: Option<&str>) -> u16 {
    let port = addr.rsplit(':').next().unwrap();
    let mut request = client().get(format!("http://127.0.0.1:{port}{path}"));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    request.send().unwrap().status().as_u16()
}

fn post(addr: &str, path: &str, token: &str, body: &impl serde::Serialize) -> (u16, Value) {
    let url = format!("http://{}{path}", addr.replace("0.0.0.0", "127.0.0.1"));
    let request = client().post(url).bearer_auth(token).json(body);
    let answer = request.send().unwrap();
    (answer.status().as_u16(), answer.json().unwrap())
}

fn file(dir: &Path, name: &str, content: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    path.to_str().unwrap().into()
}

/// Arguments of a leader daemon that has no agents.
fn daemon<'a>(results: &'a str, listen: &'a str, more: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["leader-server", "--workers", "127.0.0.1:1"];
    args.extend(["--results-dir", results, "--listen", listen]);
    args.extend(more);
    args
}

fn submission() -> Value {
    json!({
        "targets": ["http://127.0.0.1:1/"],
        "duration": "1s",
        "rate": {"type": "Static", "rps": 1.0},
    })
}

#[test]
fn services_without_credentials_are_only_for_this_machine() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().to_str().unwrap();
    let agent = Running::start(&mut command(&["agent", "--listen", "0", "--cores", "1"]));
    let leader = Running::start(&mut command(&daemon(results, "0", &[])));
    let target = recording::http();
    let url = format!("http://{}/", target.addr);
    let args = [
        "test",
        "--url",
        &url,
        "--duration",
        "60s",
        "--rps",
        "1",
        "--cores",
        "1",
    ];
    let test = Running::start(command(&args).args(["--api-port", "0"]));
    for (service, name, path) in [
        (&agent, "agent", "/info"),
        (&leader, "leader API", "/tests"),
        (&test, "control API", "/status"),
    ] {
        let addr = service.addr(name);
        assert!(addr.starts_with("127.0.0.1:"), "{name}: {addr}");
        assert_eq!(get(&addr, path, None), 200, "{name}");
    }
    // Those who expected more are told.
    for (service, flag) in [
        (&agent, "--agent-token-file"),
        (&leader, "--api-token-file"),
    ] {
        let log = service.log();
        assert!(log.contains("WARN") && log.contains(flag), "{log}");
    }
}

/// The defaults are ports without an address, whose meaning is tested above.
#[test]
fn the_default_addresses_are_ports() {
    for (service, port) in [("agent", "9090"), ("leader-server", "8080")] {
        let help = command(&[service, "--help"]).output().unwrap().stdout;
        let help = String::from_utf8(help).unwrap();
        assert!(help.contains(&format!("[default: {port}]")), "{help}");
    }
}

#[test]
fn other_addresses_need_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let results = results.to_str().unwrap();
    let everywhere = "0.0.0.0:0";
    for (args, flag) in [
        (vec!["agent", "--listen", everywhere], "--agent-token-file"),
        (daemon(results, everywhere, &[]), "--api-token-file"),
    ] {
        let error = failure(&args);
        for needed in [
            flag,
            "openssl rand",
            "gen-certs.sh",
            "--allow-unauthenticated-remote-control",
        ] {
            assert!(error.contains(needed), "{needed} not in {error}");
        }
        // One for metrics does not protect anything else.
        let secret = file(dir.path(), "metrics", METRICS);
        let mut args = args.clone();
        args.extend(["--metrics-token-file", &secret]);
        assert!(failure(&args).contains(flag));
        args.push("--allow-unauthenticated-remote-control");
        let forced = Running::start(&mut command(&args));
        let name = match flag {
            "--agent-token-file" => "agent",
            _ => "leader API",
        };
        assert!(forced.addr(name).starts_with("0.0.0.0:"));
        let warned = || forced.log().contains("ANYBODY");
        let started = Instant::now();
        while !warned() && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(warned(), "{}", forced.log());
    }
}

#[test]
fn a_token_opens_a_service_to_those_who_know_it() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let results = results.to_str().unwrap();
    let secret = file(dir.path(), "token", &format!("{EXAMPLE}\n"));
    let metrics = file(dir.path(), "metrics", METRICS);
    let metrics = ["--metrics-token-file", metrics.as_str()];

    let agent = Running::start(
        command(&[
            "agent",
            "--listen",
            "0",
            "--cores",
            "1",
            "--agent-token-file",
            &secret,
        ])
        .args(metrics),
    );
    let leader = Running::start(
        command(&daemon(results, "0", &["--api-token-file", &secret])).args(metrics),
    );
    let from_env = Running::start(
        command(&["agent", "--listen", "0", "--cores", "1"])
            .args(metrics)
            .env("NETANVIL_AGENT_TOKEN", EXAMPLE),
    );
    for (service, name, path) in [
        (&agent, "agent", "/info"),
        (&leader, "leader API", "/tests"),
        (&from_env, "agent", "/info"),
    ] {
        let addr = service.addr(name);
        assert!(addr.starts_with("0.0.0.0:"), "{addr}");
        for (token, control, prometheus) in [
            (None, 401, 401),
            (Some("example-for-nothing"), 401, 401),
            (Some(METRICS), 403, 200),
            (Some(EXAMPLE), 200, 200),
        ] {
            assert_eq!(get(&addr, path, token), control, "{name} {token:?}");
            assert_eq!(get(&addr, "/metrics/prometheus", token), prometheus);
        }
        let log = service.log();
        assert!(log.contains("WITHOUT ENCRYPTION"), "{log}");
        assert!(!log.contains(EXAMPLE) && !log.contains(METRICS), "{log}");
    }
}

#[test]
fn the_api_of_a_test_can_have_a_token() {
    let target = recording::http();
    let url = format!("http://{}/", target.addr);
    let args = [
        "test",
        "--url",
        &url,
        "--duration",
        "60s",
        "--rps",
        "1",
        "--cores",
        "1",
    ];
    let test = Running::start(
        command(&args)
            .args(["--api-port", "0"])
            .env("NETANVIL_API_TOKEN", EXAMPLE),
    );
    let addr = test.addr("control API");
    assert!(addr.starts_with("0.0.0.0:"), "{addr}");
    assert_eq!(get(&addr, "/status", None), 401);
    assert_eq!(get(&addr, "/status", Some(EXAMPLE)), 200);
}

#[test]
fn unusable_tokens_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let empty = file(dir.path(), "empty", "\n");
    let short = file(dir.path(), "short", "example");
    for path in [missing.to_str().unwrap(), &empty, &short] {
        let error = failure(&["agent", "--listen", "0", "--agent-token-file", path]);
        assert!(error.contains(path) && error.contains("token"), "{error}");
    }
}

#[test]
fn a_part_of_the_certificates_is_an_error() {
    let leader = [
        "leader",
        "--workers",
        "127.0.0.1:1",
        "--url",
        "http://127.0.0.1:1/",
        "--duration",
        "1s",
    ];
    let dir = tempfile::tempdir().unwrap();
    let daemon = daemon(dir.path().to_str().unwrap(), "0", &[]);
    let agent = ["agent", "--listen", "0"];
    let tls = ["--tls-ca", "--tls-cert", "--tls-key"];
    let api = ["--api-tls-ca", "--api-tls-cert", "--api-tls-key"];
    for (args, flags) in [
        (agent.as_slice(), tls),
        (&leader, tls),
        (&daemon, tls),
        (&daemon, api),
    ] {
        for missing in flags {
            let mut args = args.to_vec();
            for flag in flags.iter().filter(|f| **f != missing) {
                args.extend([*flag, "x.pem"]);
            }
            let error = failure(&args);
            let expected = format!("but {missing} is missing");
            assert!(error.contains(&expected), "{args:?}: {error}");
        }
    }
    let error = failure(&["agent", "--listen", "0", "--trusted-san", "leader"]);
    assert!(error.contains("--tls-ca"), "{error}");
    let mut nobody = daemon.clone();
    for flag in api {
        nobody.extend([flag, "x.pem"]);
    }
    assert!(failure(&nobody).contains("--api-trusted-san"));
}

#[test]
fn a_leader_needs_the_token_of_its_agents() {
    let dir = tempfile::tempdir().unwrap();
    let secret = file(dir.path(), "token", EXAMPLE);
    let wrong = file(dir.path(), "wrong", "example-for-nothing");
    let agent = ["agent", "--listen", "127.0.0.1:0", "--cores", "1"];
    let agent = Running::start(command(&agent).args(["--agent-token-file", &secret]));
    let addr = agent.addr("agent");
    let target = recording::http();
    let url = format!("http://{}/", target.addr);
    let leader = [
        "leader",
        "--workers",
        &addr,
        "--url",
        &url,
        "--rps",
        "50",
        "--duration",
        "1s",
    ];
    for token in [None, Some(&wrong)] {
        let mut args = leader.to_vec();
        if let Some(path) = token {
            args.extend(["--agent-token-file", path]);
        }
        let error = failure(&args);
        assert!(error.contains("a valid token is required"), "{error}");
    }
    assert!(target.requests().is_empty());
    let output = command(&leader)
        .args(["--agent-token-file", &secret])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}");
    assert!(!target.requests().is_empty());
    let log = String::from_utf8_lossy(&output.stdout);
    assert!(!log.contains(EXAMPLE), "{log}");
}

#[test]
fn a_metrics_port_only_has_metrics() {
    let dir = tempfile::tempdir().unwrap();
    let secret = file(dir.path(), "metrics", METRICS);
    let args = ["agent", "--listen", "127.0.0.1:0", "--cores", "1"];
    let metrics = ["--metrics-port", "0", "--metrics-token-file", &secret];
    let agent = Running::start(command(&args).args(metrics));
    let addr = agent.addr("metrics");
    assert_eq!(get(&addr, "/metrics/prometheus", None), 401);
    assert_eq!(get(&addr, "/metrics/prometheus", Some(METRICS)), 200);
    assert_eq!(get(&addr, "/info", Some(METRICS)), 404);
}

#[test]
fn a_test_cannot_choose_files_of_an_agent() {
    let dir = tempfile::tempdir().unwrap();
    let artifacts = dir.path().join("artifacts");
    let target = recording::http();
    let config = |event_log: Option<&str>, control_trace: Option<&str>| TestConfig {
        targets: vec![format!("http://{}/", target.addr)],
        duration: Duration::from_millis(2500),
        control_interval: Duration::from_secs(1),
        // The others have no decisions to record.
        rate: serde_json::from_value(json!({"Adaptive": {
            "bounds": {"min_rps": 20.0, "max_rps": 50.0},
            "constraints": [{
                "type": "Threshold",
                "id": "errors",
                "metric": "ErrorRate",
                "threshold": 50.0,
            }],
        }}))
        .unwrap(),
        num_cores: 1,
        event_log: event_log.map(|dir| EventLogOutput {
            output_dir: dir.into(),
            sample_rate: 1.0,
        }),
        control_trace: control_trace.map(Into::into),
        ..Default::default()
    };
    let outside = dir.path().join("outside");
    let outside = outside.to_str().unwrap();
    let args = ["agent", "--listen", "127.0.0.1:0", "--cores", "1"];

    let agent = Running::start(&mut command(&args));
    let addr = agent.addr("agent");
    for name in [outside, "name"] {
        for config in [config(Some(name), None), config(None, Some(name))] {
            let (status, answer) = post(&addr, "/test/start", EXAMPLE, &config);
            assert_eq!(status, 400, "{answer}");
            assert!(answer["error"].as_str().unwrap().contains("--artifact-dir"));
        }
    }
    let mut key = config(None, None);
    key.tls_client = Some(TlsClientConfig {
        client_cert: None,
        client_key: None,
        ca_cert: Some(file(dir.path(), "ca.pem", "x")),
        verify_server: true,
        sni_override: None,
        cipher_list: None,
        disable_session_resumption: false,
    });
    let (status, answer) = post(&addr, "/test/start", EXAMPLE, &key);
    assert_eq!(status, 400);
    assert!(
        answer["error"].as_str().unwrap().contains("ca_cert"),
        "{answer}"
    );

    let agent =
        Running::start(command(&args).args(["--artifact-dir", artifacts.to_str().unwrap()]));
    let addr = agent.addr("agent");
    for name in [outside, "../outside"] {
        let (status, _) = post(&addr, "/test/start", EXAMPLE, &config(Some(name), None));
        assert_eq!(status, 400);
    }
    assert!(!Path::new(outside).exists() && target.requests().is_empty());

    let both = config(Some("events"), Some("trace.jsonl"));
    let (status, answer) = post(&addr, "/test/start", EXAMPLE, &both);
    assert_eq!(status, 200, "{answer}");
    let started = Instant::now();
    while get(&addr, "/test/result", None) != 200 {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{}",
            agent.log()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let size = |name: &str| std::fs::metadata(artifacts.join(name)).unwrap().len();
    assert!(size("events/events_core_0.arrow") > 0);
    assert!(size("trace.jsonl") > 0);
    // Not a second time.
    let (status, answer) = post(&addr, "/test/start", EXAMPLE, &both);
    assert_eq!(status, 400, "{answer}");
}

#[test]
fn a_test_cannot_choose_files_of_a_leader() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("results");
    let results = results.to_str().unwrap();
    let artifacts = dir.path().join("artifacts");
    let outside = dir.path().join("outside");
    let outside = outside.to_str().unwrap();
    let with = |field: &str, value: &str| {
        let mut spec = submission();
        spec[field] = value.into();
        spec
    };
    let refused = |addr: &str, spec: &Value| {
        let (status, answer) = post(addr, "/tests", EXAMPLE, spec);
        assert!([200, 400].contains(&status), "{answer}");
        status == 400
    };
    let leader = Running::start(&mut command(&daemon(results, "0", &[])));
    let addr = leader.addr("leader API");
    assert!(refused(&addr, &with("control_trace", outside)));
    assert!(refused(&addr, &with("control_trace", "name")));
    let mut metrics = with("external_metrics_url", "http://127.0.0.1:1/");
    metrics["external_metrics_field"] = "load".into();
    assert!(!refused(&addr, &metrics));
    drop(leader);

    let more = [
        "--artifact-dir",
        artifacts.to_str().unwrap(),
        "--no-submitted-metrics-url",
    ];
    let leader = Running::start(&mut command(&daemon(results, "0", &more)));
    let addr = leader.addr("leader API");
    assert!(refused(&addr, &metrics));
    for bad in [outside, "../outside", ".."] {
        assert!(refused(&addr, &with("control_trace", bad)));
    }
    let named = with("control_trace", "trace.jsonl");
    let (status, answer) = post(&addr, "/tests", EXAMPLE, &named);
    assert_eq!(status, 200, "{answer}");
    let started = Instant::now();
    while !artifacts.join("trace.jsonl").exists() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{}",
            leader.log()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!Path::new(outside).exists());
}

#[test]
fn everybody_can_ask_whether_a_leader_is_there() {
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().to_str().unwrap();
    let args = daemon(results, "127.0.0.1:0", &[]);
    let leader = Running::start(command(&args).env("NETANVIL_API_TOKEN", EXAMPLE));
    let addr = leader.addr("leader API");
    assert_eq!(get(&addr, "/health", None), 200);
    assert_eq!(get(&addr, "/agents", None), 401);
}

/// The certificates of `scripts/gen-certs.sh`, which needs openssl.
#[test]
fn certificates_say_who_may_control_whom() {
    let dir = tempfile::tempdir().unwrap();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/gen-certs.sh");
    let made = Command::new(script)
        .arg(dir.path())
        .args(["agent.example", "192.0.2.1"])
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let (ca, results) = (path("ca.crt"), path("results"));
    let files = |prefix: &str, who: &str| {
        [
            ("ca", ca.clone()),
            ("cert", path(&format!("{who}.crt"))),
            ("key", path(&format!("{who}.key"))),
        ]
        .into_iter()
        .flat_map(|(what, path)| [format!("--{prefix}-{what}"), path])
        .collect::<Vec<_>>()
    };

    // To an agent that lets every certificate of the CA in.
    let agent = Running::start(
        command(&["agent", "--listen", "0", "--cores", "1"]).args(files("tls", "agent")),
    );
    let addr = agent.addr("agent");
    assert!(addr.starts_with("0.0.0.0:"));
    let worker = format!("localhost:{}", addr.rsplit(':').next().unwrap());
    let target = recording::http();
    let url = format!("http://{}/", target.addr);
    let run = |who: &str| {
        command(&["leader", "--workers", &worker, "--url", &url, "--rps", "50"])
            .args(["--duration", "1s"])
            .args(files("tls", who))
            .output()
            .unwrap()
    };
    assert!(!run("agent").status.success(), "one agent controls another");
    assert!(target.requests().is_empty());
    let output = run("leader");
    assert!(output.status.success(), "{output:?}");

    // To the API of a leader.
    let mut args = daemon(&results, "0", &["--api-trusted-san", "leader"]);
    let api = files("api-tls", "agent");
    args.extend(api.iter().map(String::as_str));
    let leader = Running::start(&mut command(&args));
    let addr = leader.addr("leader API");
    let port = addr.rsplit(':').next().unwrap();
    let read = |name: &str| std::fs::read(path(name)).unwrap();
    let see = |identity: Option<&str>| {
        let ca = reqwest::Certificate::from_pem(&read("ca.crt")).unwrap();
        let mut builder = reqwest::blocking::Client::builder()
            .no_proxy()
            .add_root_certificate(ca);
        if let Some(who) = identity {
            let pem = [read(&format!("{who}.crt")), read(&format!("{who}.key"))].concat();
            builder = builder.identity(reqwest::Identity::from_pem(&pem).unwrap());
        }
        let url = format!("https://localhost:{port}/tests");
        builder
            .build()
            .unwrap()
            .get(url)
            .send()
            .map(|a| a.status().as_u16())
    };
    assert_eq!(see(Some("leader")).unwrap(), 200);
    assert!(see(None).is_err());
}
