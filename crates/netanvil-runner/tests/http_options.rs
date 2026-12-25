//! Every option of an HTTP test must reach the client, and what the client
//! learns must reach the metrics, plugins and recorders.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use netanvil_core::{EventRecorderFactory, WorkerCommand};
use netanvil_runner::{prepare, run, Hooks};
use netanvil_test_servers::recording;
use netanvil_types::{
    ClientError, ConnectionConfig, ConnectionPolicy, CountDistribution, DnsMode, EventRecorder,
    ExecutionError, ExecutionResult, PluginConfig, PluginType, RateConfig, ResponseSignalConfig,
    TestConfig, TlsClientConfig,
};

fn config(target: impl Into<String>) -> TestConfig {
    TestConfig {
        targets: vec![target.into()],
        duration: Duration::from_secs(1),
        rate: RateConfig::Static { rps: 20.0 },
        num_cores: 1,
        control_interval: Duration::from_secs(1),
        ..Default::default()
    }
}

/// Answers every request with `response`.
fn canned(response: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut request = [0; 4096];
                while matches!(stream.read(&mut request), Ok(n) if n > 0) {
                    let _ = stream.write_all(response.as_bytes());
                }
            });
        }
    });
    url
}

type Results = Arc<Mutex<Vec<ExecutionResult>>>;

/// Keeps every result.
struct Keep(Results);

impl EventRecorder for Keep {
    fn record(&self, result: &ExecutionResult, _warmup: bool) {
        self.0.lock().unwrap().push(result.clone());
    }

    fn flush(&self) {}
}

/// Run the test and return the results of all requests.
fn results(config: TestConfig) -> Vec<ExecutionResult> {
    let all = Results::default();
    let shared = all.clone();
    let recorder: EventRecorderFactory = Box::new(move |_| Box::new(Keep(shared.clone())));
    run(config, Hooks::new().event_recorder(recorder)).unwrap();
    let all = std::mem::take(&mut *all.lock().unwrap());
    assert!(!all.is_empty(), "no requests completed");
    all
}

const RESPONSE: &str = "HTTP/1.1 200 OK\r\nX-Load: 42.5\r\nX-Cache: HIT\r\nX-Other: 1\r\n\
                        Content-MD5: 5d41402abc4b2a76b9719d911017c592\r\n\
                        Content-Length: 5\r\n\r\nhello";

#[test]
fn response_signals_reach_the_controller() {
    let (tx, rx) = flume::unbounded();
    let signal = ResponseSignalConfig {
        header: "x-LOAD".into(),
        signal_name: Some("load".into()),
        aggregation: Default::default(),
    };
    let config = TestConfig {
        response_signal_headers: vec![signal],
        ..config(canned(RESPONSE))
    };
    let hooks = Hooks::new().on_progress(move |update| {
        let _ = tx.send(update.window.external_signals.clone());
    });
    run(config, hooks).unwrap();
    let seen: Vec<_> = rx.drain().flatten().collect();
    assert!(seen.contains(&("load".to_string(), 42.5)), "{seen:?}");
}

#[test]
fn only_what_the_metrics_need_is_captured() {
    let url = canned(RESPONSE);
    let captured = |config: TestConfig| {
        let result = results(config).pop().unwrap();
        let headers = result.response_headers.unwrap_or_default();
        let names: Vec<String> = headers.into_iter().map(|(name, _)| name).collect();
        (names.join(","), result.response_body.is_some())
    };
    assert_eq!(captured(config(&url)), ("".into(), false));
    let tracked = TestConfig {
        // The second is the same header and must not count twice.
        tracked_response_headers: vec!["X-Cache".into(), "x-cache".into()],
        ..config(&url)
    };
    assert_eq!(captured(tracked), ("x-cache".into(), false));
    let md5 = TestConfig {
        md5_check_enabled: true,
        ..config(&url)
    };
    assert_eq!(captured(md5), ("content-md5".into(), true));
}

#[test]
fn plugins_receive_the_whole_response() {
    let server = recording::http();
    let target = canned(RESPONSE);
    let script = format!(
        "local seen = 'nothing'
        function generate(ctx)
            return {{ method = 'GET', url = seen == 'nothing' and '{target}' or 'http://{}/' .. seen }}
        end
        function response_config() return {{ headers = true, body = true }} end
        function on_response(r)
            if r.body == 'hello' then
                seen = r.status .. '-' .. r.headers['x-cache'] .. '-' .. r.body
            end
        end",
        server.addr
    );
    let config = TestConfig {
        targets: vec![],
        plugin: Some(PluginConfig {
            plugin_type: PluginType::Lua,
            source: script.into(),
            limits: Default::default(),
        }),
        ..config("")
    };
    run(config, Hooks::default()).unwrap();
    assert_eq!(server.distinct(), ["GET /200-HIT-hello HTTP/1.1"]);
}

#[test]
fn plugins_can_get_all_values_of_a_header() {
    let server = recording::http();
    let target = canned(
        "HTTP/1.1 200 OK\r\nSet-Cookie: a=1\r\nX-Other: 1\r\nSet-Cookie: b=2\r\n\
         Content-Length: 0\r\n\r\n",
    );
    let script = format!(
        "local seen
        function generate(ctx)
            return {{ url = seen and 'http://{}/' .. seen or '{target}' }}
        end
        function response_config() return {{ headers = 'list' }} end
        function on_response(r)
            local cookies = {{}}
            for _, header in ipairs(r.headers) do
                if header[1] == 'set-cookie' then table.insert(cookies, header[2]) end
            end
            seen = seen or table.concat(cookies, '-')
        end",
        server.addr
    );
    let config = TestConfig {
        targets: vec![],
        plugin: Some(PluginConfig {
            plugin_type: PluginType::Lua,
            source: script.into(),
            limits: Default::default(),
        }),
        ..config("")
    };
    run(config, Hooks::default()).unwrap();
    assert_eq!(server.distinct(), ["GET /a=1-b=2 HTTP/1.1"]);
}

#[test]
fn headers_can_be_set_during_a_test_that_began_without() {
    for policy in [ConnectionPolicy::KeepAlive, ConnectionPolicy::AlwaysNew] {
        let server = recording::http_with_headers();
        let (tx, rx) = flume::unbounded();
        let hooks = Hooks::new().commands(rx).on_progress(move |_| {
            let headers = vec![("X-New".to_string(), "1".to_string())];
            let _ = tx.send(WorkerCommand::UpdateMetadata(headers));
        });
        let mut config = config(format!("http://{}/", server.addr));
        config.connections.connection_policy = policy;
        config.duration = Duration::from_secs(3);
        run(config, hooks).unwrap();
        let requests = server.distinct();
        assert!(!requests[0].contains("x-new") || !requests[1].contains("x-new"));
        assert!(
            requests.iter().any(|r| r.contains("\nx-new: 1")),
            "{requests:?}"
        );
    }
}

#[test]
fn connection_options_take_effect() {
    let with = |target: &str, connections| TestConfig {
        connections,
        ..config(target)
    };
    let server = recording::http();
    let url = format!("http://{}/", server.addr);
    let sent = results(with(
        &url,
        ConnectionConfig {
            connection_policy: ConnectionPolicy::NoReuse,
            ..Default::default()
        },
    ));
    assert_eq!(server.connections(), sent.len());

    let server = recording::http();
    let sent = results(with(
        &format!("http://{}/", server.addr),
        ConnectionConfig {
            connection_policy: ConnectionPolicy::Mixed {
                persistent_ratio: 1.0,
                connection_lifetime: Some(CountDistribution::Fixed(3)),
            },
            // One at a time, so that only the last can carry fewer.
            max_connections_per_core: Some(1),
            ..Default::default()
        },
    ));
    assert!(sent.len() > 3, "{}", sent.len());
    assert_eq!(server.connections(), sent.len().div_ceil(3));

    // All requests queue for the only connection, which is never answered.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let silent_addr = silent.local_addr().unwrap();
    let sent = results(with(
        &format!("http://{silent_addr}/"),
        ConnectionConfig {
            max_connections_per_core: Some(1),
            request_timeout: Some(Duration::from_millis(400)),
            ..Default::default()
        },
    ));
    let is_exhausted = |r: &&ExecutionResult| {
        let error = r.error.as_ref().unwrap();
        matches!(
            error,
            ExecutionError::Client(ClientError::PoolExhausted { limit: 1 })
        )
    };
    assert!(sent.iter().filter(is_exhausted).count() > 0, "{sent:?}");

    let sent = results(with(
        &format!("https://{silent_addr}/"),
        ConnectionConfig {
            connect_timeout: Duration::from_millis(200),
            ..Default::default()
        },
    ));
    let error = sent[0].error.as_ref().unwrap();
    assert!(
        matches!(error, ExecutionError::TimedOut(e) if e.contains("not finished after 200ms")),
        "{error:?}"
    );

    let sent = results(with(
        &url,
        ConnectionConfig {
            dns_mode: Some(DnsMode::V6),
            ..Default::default()
        },
    ));
    let error = sent[0].error.as_ref().unwrap().to_string();
    assert!(error.contains("no IPv6 address"), "{error}");
}

#[test]
fn unusable_tls_settings_are_rejected_before_the_start() {
    let bad_ca = TlsClientConfig {
        ca_cert: Some("/does/not/exist.pem".into()),
        ..Default::default()
    };
    // One target with TLS is enough.
    for (targets, expected) in [
        (&["https"][..], "CA certificate: neither PEM"),
        (&["http", "https"], "CA certificate: neither PEM"),
        (&["http"], "tls_client has no effect"),
    ] {
        let url = |scheme: &&str| format!("{scheme}://127.0.0.1:1/");
        let config = TestConfig {
            tls_client: Some(bad_ca.clone()),
            targets: targets.iter().map(url).collect(),
            ..config(url(&"http"))
        };
        let error = prepare(config).err().unwrap().to_string();
        // Not the value itself, which may be a key given by mistake.
        assert!(error.contains(expected), "{error}");
        assert!(!error.contains("not/exist"), "{error}");
    }
}

#[test]
fn health_sampling_reports_the_state_of_connections() {
    let config = TestConfig {
        health_sample_rate: 1.0,
        ..config(canned(RESPONSE))
    };
    let result = run(config, Hooks::default()).unwrap();
    assert!(result.total_requests > 0);
    assert_eq!(result.total_errors, 0, "{:?}", result.counts);
    assert!(result.saturation.tcp_rtt_mean_ms > 0.0);
}
