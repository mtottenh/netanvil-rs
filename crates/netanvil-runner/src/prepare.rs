//! Choosing and checking the components of a test.

use std::cell::OnceCell;
use std::path::Path;
use std::rc::Rc;

use http::HeaderName;
use netanvil_core::placement::CoreLayout;
use netanvil_core::{
    EventRecorderFactory, GenericGeneratorFactory, GenericTestBuilder, GenericTransformerFactory,
    HealthCounters, KeepEventRecords, LayoutCallback, TestResult,
};
use netanvil_http::{Capture, CaptureHeaders, HttpConfig, HttpExecutorFactory, ObserveConfig};
use netanvil_net::ConnectOptions;
use netanvil_plugin::PluginSpec;
use netanvil_types::kinds::is_encrypted;
use netanvil_types::target::{TargetChanges, Targets};
use netanvil_types::{
    ConnectionConfig, ConnectionPolicy, DnsProtocolConfig, EventLogOutput, HttpProtocolConfig,
    NetAnvilError, PlannedLoad, Protocol, ProtocolConfig, RedisProtocolConfig, RequestExecutor,
    RequestGenerator, RequestTransformer, Result, TcpProtocolConfig, TcpTestMode, TestConfig,
    TlsClientConfig, UdpProtocolConfig, ValueDistribution,
};

use crate::machine::Machine;
use crate::plugin::{self, Generators};
use crate::preflight;
use crate::servers::Destinations;
use crate::watch::Watch;
use crate::Hooks;

type Start = Box<dyn FnOnce(Hooks, LayoutCallback) -> Result<TestResult> + Send>;

/// The components of a test, whatever its protocol is.
struct Assembled {
    start: Start,
    target_changes: TargetChanges,
}

/// A test that is ready to run.
pub struct PreparedTest {
    start: Start,
    target_changes: TargetChanges,
    /// What the machine may not be able to do.
    warnings: Vec<String>,
    machine: Machine,
    /// Missing if they are up to a plugin.
    destinations: Option<Destinations>,
}

impl PreparedTest {
    /// Limits of the machine that the test may run into. They have been logged,
    /// and will be part of the result.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Whether the command to change the targets has an effect on this test. To be
    /// checked before it is sent, because nobody answers it.
    pub fn target_changes(&self) -> TargetChanges {
        self.target_changes.clone()
    }

    /// Run the test, blocking until it completes.
    pub fn run(self, mut hooks: Hooks) -> Result<TestResult> {
        let watch = Rc::new(OnceCell::new());
        let started = watch.clone();
        let machine = self.machine.clone();
        let callback = hooks.on_layout.take();
        let on_layout = move |layout: &CoreLayout| {
            let _ = started.set(Watch::start(machine, layout));
            if let Some(callback) = callback {
                callback(layout);
            }
        };
        let mut result = (self.start)(hooks, Box::new(on_layout))?;
        result.warnings = self.warnings;
        if let Some(watch) = watch.get() {
            let found = watch.finish(self.destinations.as_ref(), &result);
            found.iter().for_each(|w| tracing::warn!("{w}"));
            result.warnings.extend(found);
        }
        Ok(result)
    }
}

/// Check a configuration and load everything the test needs.
///
/// Blocks on DNS and on reading files.
pub fn prepare(config: TestConfig) -> Result<PreparedTest> {
    let load = config.planned_load();
    prepare_on(&Machine::this(), config, load)
}

/// Like [`prepare`], on a certain machine and for a node that is going to have
/// this load. That is not in the configuration if a leader decides about it.
pub fn prepare_on(
    machine: &Machine,
    config: TestConfig,
    load: PlannedLoad,
) -> Result<PreparedTest> {
    config.validate()?;
    // Every test passes here. Without `..`, so that a new option needs somebody who acts
    // on it: here, or in the part of the program that is named.
    let TestConfig {
        // In `assemble_for_protocol`, and what they need in `preflight`.
        targets: _,
        protocol: _,
        plugin: _,
        timeout: _,
        // The engine, which has a worker on each core.
        cores: _,
        duration: _,
        scheduler: _,
        max_in_flight: _,
        control_interval: _,
        warmup: _,
        drain_timeout: _,
        spin: _,
        // Its rate controller, and its limits.
        rate: _,
        control_trace: _,
        max_requests: _,
        max_errors: _,
        max_refused: _,
        max_bytes: _,
        // The collectors of `assemble`.
        event_log: _,
        // Whoever polls is given to the engine by the caller.
        external_metrics,
        // They are about the result, so whoever shows it compares them.
        criteria: _,
    } = &config;
    if let Some(source) = external_metrics {
        // Not part of the validation, as a leader does the polling itself and
        // can do more.
        source.url_for_node()?;
    }
    tracing::debug!(
        protocol = %config.protocol.kind(),
        scheduler = ?config.scheduler,
        connections = ?config.protocol.connections(),
        ?load,
        "preparing test"
    );
    let destinations = Destinations::of(&config);
    let workers = workers(&config);
    let warnings = preflight::check(&config, workers, load, destinations.as_ref(), machine)?;
    warnings.iter().for_each(|w| tracing::warn!("{w}"));
    let Assembled {
        start,
        target_changes,
    } = assemble_for_protocol(machine, config)?;
    Ok(PreparedTest {
        start,
        target_changes,
        warnings,
        machine: machine.clone(),
        destinations,
    })
}

/// UDP sockets per worker, if the configuration has no limit.
fn socket_budget(machine: &Machine, config: &TestConfig) -> usize {
    let ports = machine.local_ports().map(|ports| ports.available());
    netanvil_net::socket_budget(workers(config), ports)
}

fn assemble_for_protocol(machine: &Machine, config: TestConfig) -> Result<Assembled> {
    let timeout = config.request_timeout();
    match config.protocol.clone() {
        ProtocolConfig::Http(http) => prepare_http(config, http),
        ProtocolConfig::Tcp(options) => {
            let no_replies = no_tcp_replies(&options);
            // Without `..`, here and below, so that a new option cannot be forgotten.
            let TcpProtocolConfig {
                mode,
                payload,
                framing,
                request_size,
                response_size,
                expect_response,
                max_response_bytes,
                latency_us,
                error_rate,
                connections,
            } = options.clone();
            let native = move |targets| {
                let mut generator = netanvil_tcp::SimpleTcpGenerator::new(
                    targets,
                    payload.clone(),
                    framing.clone(),
                    expect_response,
                )
                .with_response_max_bytes(max_response_bytes)
                .with_mode(mode)
                .with_request_size_dist(request_size.clone())
                .with_response_size_dist(response_size.clone());
                if let Some(us) = latency_us {
                    generator = generator.with_latency_us(us);
                }
                if let Some(rate) = error_rate {
                    generator = generator.with_error_rate(rate);
                }
                generator
            };
            let (max_connections, max_total_connections) = connection_limits(&config);
            let (policy, connect) = connection_options(connections);
            let executor_config = netanvil_tcp::TcpConfig {
                request_timeout: timeout,
                max_connections,
                max_total_connections,
                policy,
                connect,
                ..Default::default()
            };
            prepare_socket(
                config,
                options,
                no_replies,
                native,
                || netanvil_tcp::TcpNoopTransformer,
                move |keep_response_bodies| {
                    netanvil_tcp::TcpExecutor::with_config(netanvil_tcp::TcpConfig {
                        keep_response_bodies,
                        ..executor_config.clone()
                    })
                },
            )
        }
        ProtocolConfig::Udp(options) => {
            let UdpProtocolConfig {
                payload,
                expect_response,
                matching,
                // With its default, see below.
                max_sockets: _,
                loss_timeout,
            } = options.clone();
            let no_replies = (!expect_response).then(|| NO_RESPONSE.to_string());
            let executor_config = netanvil_udp::UdpConfig {
                request_timeout: timeout,
                matching,
                max_sockets: udp_sockets(machine, &config, &options),
                loss_timeout,
                ..Default::default()
            };
            prepare_socket(
                config,
                options,
                no_replies,
                move |targets| {
                    netanvil_udp::SimpleUdpGenerator::new(targets, payload.clone(), expect_response)
                },
                || netanvil_udp::UdpNoopTransformer,
                move |keep_response_bodies| {
                    netanvil_udp::UdpExecutor::with_config(netanvil_udp::UdpConfig {
                        keep_response_bodies,
                        ..executor_config.clone()
                    })
                },
            )
        }
        ProtocolConfig::Dns(options) => {
            let DnsProtocolConfig {
                domains,
                query_type,
                recursion,
            } = options.clone();
            let executor_config = netanvil_dns::DnsConfig {
                request_timeout: timeout,
                max_sockets: socket_budget(machine, &config),
                ..Default::default()
            };
            prepare_socket(
                config,
                options,
                None,
                move |targets| {
                    netanvil_dns::SimpleDnsGenerator::new(
                        targets,
                        domains.clone(),
                        query_type,
                        recursion,
                    )
                },
                || netanvil_dns::DnsNoopTransformer,
                move |keep_response_bodies| {
                    netanvil_dns::DnsExecutor::with_config(netanvil_dns::DnsConfig {
                        keep_response_bodies,
                        ..executor_config.clone()
                    })
                },
            )
        }
        ProtocolConfig::Redis(options) => {
            let RedisProtocolConfig {
                password,
                db,
                command,
                args,
                connections,
            } = options.clone();
            let (max_connections, max_total_connections) = connection_limits(&config);
            let (policy, connect) = connection_options(connections);
            let executor_config = netanvil_redis::RedisConfig {
                request_timeout: timeout,
                password,
                db,
                max_connections,
                max_total_connections,
                policy,
                connect,
                ..Default::default()
            };
            prepare_socket(
                config,
                options,
                None,
                move |targets| {
                    netanvil_redis::SimpleRedisGenerator::new(
                        targets,
                        command.clone(),
                        args.clone(),
                    )
                },
                || netanvil_redis::RedisNoopTransformer,
                move |keep_response_bodies| {
                    netanvil_redis::RedisExecutor::with_config(netanvil_redis::RedisConfig {
                        keep_response_bodies,
                        ..executor_config.clone()
                    })
                },
            )
        }
    }
}

const NO_RESPONSE: &str = "nothing waits for them (--no-response)";

/// Why a TCP test never gets a reply as a whole.
fn no_tcp_replies(tcp: &TcpProtocolConfig) -> Option<String> {
    match tcp.mode {
        TcpTestMode::Echo => (!tcp.expect_response).then(|| NO_RESPONSE.into()),
        TcpTestMode::RR | TcpTestMode::CRR => {
            let empty = matches!(tcp.response_size, ValueDistribution::Fixed(0));
            empty.then(|| "they have none with a response size of 0".into())
        }
        mode @ (TcpTestMode::Sink | TcpTestMode::Source | TcpTestMode::Bidir) => {
            Some(format!("there are no single responses in {mode} mode"))
        }
    }
}

/// The workers are pinned by the time they create their executors, and cannot
/// tell any more how many of them share the limits of the process.
fn workers(config: &TestConfig) -> usize {
    netanvil_core::placement::worker_count(config.cores)
}

/// UDP sockets per worker.
fn udp_sockets(machine: &Machine, config: &TestConfig, udp: &UdpProtocolConfig) -> usize {
    let configured = udp.max_sockets;
    configured.unwrap_or_else(|| socket_budget(machine, config))
}

/// Connections per core: to each target, and in total.
pub(crate) fn connection_limits(config: &TestConfig) -> (usize, usize) {
    (
        config.max_connections(),
        netanvil_net::connection_budget(workers(config)),
    )
}

/// How long TCP and Redis connections are used, and how they are opened.
fn connection_options(connections: ConnectionConfig) -> (ConnectionPolicy, ConnectOptions) {
    let ConnectionConfig {
        // With its default, see above.
        max_connections: _,
        connection_policy,
        tcp_fast_open,
    } = connections;
    let connect = ConnectOptions {
        fast_open: tcp_fast_open,
        ..Default::default()
    };
    (connection_policy, connect)
}

/// Assemble a TCP, UDP, DNS or Redis test. `options` are the defaults for
/// what a plugin leaves out; without a plugin, `native` makes the generator.
/// The argument of `executor` is whether a plugin needs the bodies of responses.
/// `no_replies` is the reason if there can never be any.
fn prepare_socket<S, G, T, E>(
    config: TestConfig,
    options: S::Config,
    no_replies: Option<String>,
    native: impl Fn(Vec<std::net::SocketAddr>) -> G + Send + Sync + 'static,
    transformer: impl Fn() -> T + Send + Sync + 'static,
    executor: impl Fn(bool) -> E + Send + Sync + 'static,
) -> Result<Assembled>
where
    S: PluginSpec,
    G: RequestGenerator<Spec = S> + 'static,
    T: RequestTransformer<Spec = S> + 'static,
    E: RequestExecutor<Spec = S> + 'static,
{
    let mut keep_bodies = false;
    let generators = match &config.plugin {
        Some(plugin) => {
            let generators = plugin::factory::<S>(plugin, &config.targets, options)?;
            keep_bodies = generators.wants_response_bodies;
            if let (true, Some(why)) = (keep_bodies, no_replies) {
                return Err(invalid(format!(
                    "the plugin asks for the bodies of responses, but {why}; \
                     remove 'body' from response_config()"
                )));
            }
            generators
        }
        None => {
            let targets = Targets::resolve(config.targets.clone(), S::PROTOCOL)?;
            Generators::native(Box::new(move |_| {
                Box::new(native(targets.addrs().to_vec()))
            }))
        }
    };
    assemble(
        config,
        move |_| executor(keep_bodies),
        generators,
        Box::new(move |_| Box::new(transformer())),
    )
}

/// `policy` is the one of the connections that use these settings.
fn tls_settings(configured: Option<TlsClientConfig>, policy: &ConnectionPolicy) -> TlsClientConfig {
    let mut tls = configured.unwrap_or_default();
    // These policies are there to measure what a new client costs the server.
    // Resumed handshakes skip most of that.
    tls.disable_session_resumption |= matches!(
        policy,
        ConnectionPolicy::AlwaysNew | ConnectionPolicy::NoReuse
    );
    tls
}

fn prepare_http(config: TestConfig, options: HttpProtocolConfig) -> Result<Assembled> {
    let mut capture = capture_for_metrics(&options);
    // Without `..`, so that a new option cannot be forgotten here.
    let HttpProtocolConfig {
        method,
        headers,
        body,
        http_version,
        connect_timeout,
        connections,
        dns_mode,
        tls_client,
        bandwidth,
        health_sample_rate,
        // These tell the metrics collectors what to look at.
        error_threshold: _,
        tracked_response_headers: _,
        check_md5: _,
        response_signal_headers: _,
    } = options;
    let ConnectionConfig {
        // With its default, see below.
        max_connections: _,
        connection_policy,
        tcp_fast_open,
    } = connections;
    let generators = match &config.plugin {
        Some(plugin) => {
            let generators = plugin::http_factory(plugin, &config.targets)?;
            capture_for_plugin(
                &mut capture,
                generators.wants_responses,
                generators.wants_response_bodies,
            );
            generators
        }
        None => {
            let method = method
                .parse()
                .map_err(|_| invalid(format!("invalid HTTP method '{method}'")))?;
            let body = body.map(|body| body.0.into());
            let targets = config.targets.clone();
            Generators::native(netanvil_http::generator_factory(targets, method, body))
        }
    };
    let transformers = netanvil_http::transformer_factory(headers);

    // A plugin may request https:// URLs that are not among the targets. If
    // the system has no trusted roots, only those requests fail.
    let uses_tls = tls_client.is_some() || config.targets.iter().any(|t| is_encrypted(t));
    let executors = HttpExecutorFactory::new(HttpConfig {
        request_timeout: config.request_timeout(),
        connect_timeout,
        max_connections: config.max_connections(),
        tls: tls_settings(tls_client, &connection_policy),
        connection_policy,
        dns_mode,
        tcp_fast_open,
        http_version,
        bandwidth_bps: bandwidth,
        capture,
    });
    if uses_tls {
        executors
            .require_tls()
            .map_err(|e| invalid(format!("TLS settings for the target: {e}")))?;
    }

    let executor = move |health: Option<HealthCounters>| {
        executors.executor(health.map(|counters| ObserveConfig {
            sample_rate: health_sample_rate,
            counters,
        }))
    };
    assemble(config, executor, generators, transformers)
}

/// The parts of responses that the metrics collectors look at.
fn capture_for_metrics(http: &HttpProtocolConfig) -> Capture {
    let signals = http.response_signal_headers.iter().map(|s| &s.header);
    let tracked = http.tracked_response_headers.iter();
    let mut names: Vec<_> = signals
        .chain(tracked)
        .map(|name| name.parse().expect("checked by validate()"))
        .collect();
    if http.check_md5 {
        names.push(CONTENT_MD5);
    }
    // A header that is asked for twice must not be counted twice.
    names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    names.dedup();
    Capture {
        headers: if names.is_empty() {
            CaptureHeaders::None
        } else {
            CaptureHeaders::Named(names)
        },
        body: http.check_md5,
    }
}

/// Add what a plugin looks at. Bodies cost a copy, so only if it asks for them.
fn capture_for_plugin(capture: &mut Capture, wants_responses: bool, wants_bodies: bool) {
    if wants_responses {
        capture.headers = CaptureHeaders::All;
    }
    capture.body |= wants_bodies;
}

const CONTENT_MD5: HeaderName = HeaderName::from_static("content-md5");

/// The last step, common to every protocol.
fn assemble<E, F>(
    config: TestConfig,
    executor: F,
    generators: Generators<GenericGeneratorFactory<E::Spec>>,
    transformers: GenericTransformerFactory<E::Spec>,
) -> Result<Assembled>
where
    E: RequestExecutor + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
{
    let protocol = config.protocol.kind();
    if let Some(log) = &config.event_log {
        prepare_log_dir(&log.output_dir)?;
    }

    let Generators {
        factory: generators,
        target_changes,
        ..
    } = generators;
    let start: Start = Box::new(move |hooks, on_layout| {
        // The other protocols have no status codes.
        let threshold = config
            .protocol
            .http()
            .map_or(0, |http| http.error_threshold);
        let log = config.event_log.clone();
        let mut builder = GenericTestBuilder::new(config, executor, generators, transformers)
            .on_layout(on_layout);
        if let Some(callback) = hooks.on_progress {
            builder = builder.on_progress(callback);
        }
        if let Some(commands) = hooks.commands {
            builder = builder.external_commands(commands);
        }
        if hooks.keep_in_flight_limit {
            builder = builder.keep_in_flight_limit();
        }
        if let Some(observer) = hooks.workers_observer {
            builder = builder.watch_workers(observer);
        }
        if let Some(source) = hooks.pushed_signals {
            builder = builder.pushed_signal_source(source);
        }
        if let Some(factory) = hooks.event_recorder {
            builder = builder.event_recorder_factory(factory);
        } else if let Some(log) = log {
            builder = builder.open_event_recorders(Box::new(move |cores| {
                event_log(&log, protocol, threshold, cores)
            }));
        }
        if let Some(tx) = hooks.ready {
            builder = builder.ready_signal(tx);
        }
        if let Some(rx) = hooks.start_gate {
            builder = builder.start_gate(rx);
        }
        if let Some(permit) = hooks.send_permit {
            builder = builder.send_permit(permit);
        }
        if let Some(callback) = hooks.on_window {
            builder = builder.on_window(callback);
        }
        let on_drain = hooks.on_drain;
        builder = builder.on_drain(|| on_drain.into_iter().for_each(|callback| callback()));
        builder.run()
    });
    Ok(Assembled {
        start,
        target_changes,
    })
}

/// Create the directory of the event log, which must not have one yet.
fn prepare_log_dir(dir: &str) -> Result<()> {
    std::fs::create_dir_all(dir)
        .map_err(|e| invalid(format!("cannot create event log directory '{dir}': {e}")))?;
    let existing = netanvil_events::existing_log(Path::new(dir))
        .map_err(|e| invalid(format!("cannot read event log directory '{dir}': {e}")))?;
    match existing {
        None => Ok(()),
        Some(file) => Err(invalid(format!(
            "event log directory '{dir}' already has the log of a test ({}); \
             use another directory, or move or remove its events_core_*.arrow files",
            file.to_string_lossy()
        ))),
    }
}

/// Created when the test starts because timestamps are relative to an anchor.
fn event_log(
    log: &EventLogOutput,
    protocol: Protocol,
    error_threshold: u16,
    cores: usize,
) -> Result<(EventRecorderFactory, KeepEventRecords)> {
    netanvil_events::EventSchemaBuilder::new(protocol.name())
        .with_errors(error_threshold)
        .with_all()
        .sample_rate(log.sample_rate)
        .build()
        .into_factory(
            log.output_dir.clone(),
            netanvil_events::TimeAnchor::now(),
            cores,
        )
        .map(|(factory, files)| {
            let keep: KeepEventRecords = Box::new(move || files.keep());
            (factory, keep)
        })
        .map_err(|e| {
            // Another test may have been faster.
            let has_a_log = prepare_log_dir(&log.output_dir).err();
            has_a_log.unwrap_or_else(|| invalid(format!("cannot create the event log: {e}")))
        })
}

fn invalid(message: impl Into<String>) -> NetAnvilError {
    NetAnvilError::Config(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_are_only_kept_for_those_who_need_them() {
        for (md5, asks) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut capture = capture_for_metrics(&HttpProtocolConfig {
                check_md5: md5,
                ..Default::default()
            });
            capture_for_plugin(&mut capture, true, asks);
            assert_eq!(capture.body, md5 || asks);
            assert!(matches!(capture.headers, CaptureHeaders::All));
        }
    }

    #[test]
    fn policies_that_open_a_connection_per_request_do_full_handshakes() {
        let resumes = |policy: ConnectionPolicy, disable_session_resumption| {
            let configured = TlsClientConfig {
                disable_session_resumption,
                ..Default::default()
            };
            !tls_settings(Some(configured), &policy).disable_session_resumption
        };
        assert!(resumes(ConnectionPolicy::KeepAlive, false));
        assert!(!resumes(ConnectionPolicy::KeepAlive, true));
        assert!(!resumes(ConnectionPolicy::AlwaysNew, false));
        assert!(!resumes(ConnectionPolicy::NoReuse, false));
    }
}
