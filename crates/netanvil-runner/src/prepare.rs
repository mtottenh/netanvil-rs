//! Choosing and checking the components of a test.

use netanvil_core::{
    EventRecorderFactory, GenericGeneratorFactory, GenericTestBuilder, GenericTransformerFactory,
    HealthCounters, TestResult,
};
use netanvil_http::{HttpExecutor, Observe, ObserveConfig, SendObserveConfig};
use netanvil_plugin::PluginSpec;
use netanvil_types::target::Targets;
use netanvil_types::{
    EventLogOutput, NetAnvilError, Protocol, ProtocolConfig, RequestExecutor, RequestGenerator,
    RequestTransformer, Result, TestConfig,
};

use crate::plugin::{self, LoadFailure};
use crate::Hooks;

/// A test that is ready to run.
pub struct PreparedTest {
    start: Box<dyn FnOnce(Hooks) -> Result<TestResult> + Send>,
}

impl PreparedTest {
    /// Run the test, blocking until it completes.
    pub fn run(self, hooks: Hooks) -> Result<TestResult> {
        (self.start)(hooks)
    }
}

/// Check a configuration and load everything the test needs.
///
/// Blocks on DNS and on reading files.
pub fn prepare(config: TestConfig) -> Result<PreparedTest> {
    config.validate()?;
    tracing::debug!(
        protocol = %config.protocol_kind(),
        scheduler = ?config.scheduler,
        connections = ?config.connections,
        "preparing test"
    );
    let failure = LoadFailure::default();
    let test = assemble_for_protocol(config, &failure)?;
    Ok(PreparedTest {
        start: Box::new(move |hooks| {
            let result = test.run(hooks)?;
            failure.check()?;
            Ok(result)
        }),
    })
}

fn assemble_for_protocol(config: TestConfig, failure: &LoadFailure) -> Result<PreparedTest> {
    let timeout = config.connections.request_timeout;
    match config.protocol.clone() {
        None => prepare_http(config, failure),
        Some(ProtocolConfig::Tcp(tcp)) => {
            let options = tcp.clone();
            let native = move |targets| {
                let mut generator = netanvil_tcp::SimpleTcpGenerator::new(
                    targets,
                    tcp.payload.clone(),
                    tcp.framing.clone(),
                    tcp.expect_response,
                )
                .with_mode(tcp.mode)
                .with_request_size_dist(tcp.request_size.clone())
                .with_response_size_dist(tcp.response_size.clone());
                if let Some(us) = tcp.latency_us {
                    generator = generator.with_latency_us(us);
                }
                if let Some(rate) = tcp.error_rate {
                    generator = generator.with_error_rate(rate);
                }
                generator
            };
            let (max_connections, max_total_connections) = connection_limits(&config);
            let executor_config = netanvil_tcp::TcpConfig {
                request_timeout: timeout,
                max_connections,
                max_total_connections,
                policy: config.connections.connection_policy.clone(),
                ..Default::default()
            };
            prepare_socket(
                config,
                options,
                native,
                || netanvil_tcp::TcpNoopTransformer,
                move || netanvil_tcp::TcpExecutor::with_config(executor_config.clone()),
                failure,
            )
        }
        Some(ProtocolConfig::Udp(udp)) => {
            let options = udp.clone();
            let executor_config = netanvil_udp::UdpConfig {
                request_timeout: timeout,
                matching: udp.matching,
                max_sockets: udp
                    .max_sockets
                    .unwrap_or_else(|| netanvil_net::socket_budget(workers(&config))),
                loss_timeout: udp.loss_timeout,
                ..Default::default()
            };
            prepare_socket(
                config,
                options,
                move |targets| {
                    netanvil_udp::SimpleUdpGenerator::new(
                        targets,
                        udp.payload.clone(),
                        udp.expect_response,
                    )
                },
                || netanvil_udp::UdpNoopTransformer,
                move || netanvil_udp::UdpExecutor::with_config(executor_config.clone()),
                failure,
            )
        }
        Some(ProtocolConfig::Dns(dns)) => {
            let options = dns.clone();
            prepare_socket(
                config,
                options,
                move |targets| {
                    netanvil_dns::SimpleDnsGenerator::new(
                        targets,
                        dns.domains.clone(),
                        dns.query_type,
                        dns.recursion,
                    )
                },
                || netanvil_dns::DnsNoopTransformer,
                move || netanvil_dns::DnsExecutor::with_timeout(timeout),
                failure,
            )
        }
        Some(ProtocolConfig::Redis(redis)) => {
            let options = redis.clone();
            let (max_connections, max_total_connections) = connection_limits(&config);
            let executor_config = netanvil_redis::RedisConfig {
                request_timeout: timeout,
                password: redis.password.clone(),
                db: redis.db,
                max_connections,
                max_total_connections,
                ..Default::default()
            };
            prepare_socket(
                config,
                options,
                move |targets| {
                    netanvil_redis::SimpleRedisGenerator::new(
                        targets,
                        redis.command.clone(),
                        redis.args.clone(),
                    )
                },
                || netanvil_redis::RedisNoopTransformer,
                move || netanvil_redis::RedisExecutor::with_config(executor_config.clone()),
                failure,
            )
        }
    }
}

/// The workers are pinned by the time they create their executors, and cannot
/// tell any more how many of them share the limits of the process.
fn workers(config: &TestConfig) -> usize {
    netanvil_core::isolation::worker_count(config.num_cores)
}

/// Connections per core: to each target, and in total.
fn connection_limits(config: &TestConfig) -> (usize, usize) {
    let per_target = config.connections.max_connections_per_core;
    let total = netanvil_net::connection_budget(workers(config));
    if per_target > total {
        tracing::warn!(
            "max_connections_per_core is {per_target}, but the limit on open files only allows \
             {total} connections per core; raise it with ulimit -n"
        );
    }
    (per_target, total)
}

/// Assemble a TCP, UDP, DNS or Redis test. `options` are the defaults for
/// what a plugin leaves out; without a plugin, `native` makes the generator.
fn prepare_socket<S, G, T, E>(
    mut config: TestConfig,
    options: S::Config,
    native: impl Fn(Vec<std::net::SocketAddr>) -> G + Send + Sync + 'static,
    transformer: impl Fn() -> T + Send + Sync + 'static,
    executor: impl Fn() -> E + Send + Sync + 'static,
    failure: &LoadFailure,
) -> Result<PreparedTest>
where
    S: PluginSpec,
    G: RequestGenerator<Spec = S> + 'static,
    T: RequestTransformer<Spec = S> + 'static,
    E: RequestExecutor<Spec = S> + 'static,
{
    // The threshold classifies HTTP status codes. These protocols report
    // failures as errors and have no such codes.
    config.error_status_threshold = 0;

    let generators: GenericGeneratorFactory<S> = match &config.plugin {
        Some(plugin) => plugin::factory::<S>(plugin, &config.targets, options, failure)?,
        None => {
            let targets = Targets::resolve(config.targets.clone(), S::PROTOCOL)?;
            Box::new(move |_| Box::new(native(targets.addrs().to_vec())))
        }
    };
    assemble(
        config,
        move |_| executor(),
        generators,
        Box::new(move |_| Box::new(transformer())),
    )
}

fn prepare_http(config: TestConfig, failure: &LoadFailure) -> Result<PreparedTest> {
    let generators = match &config.plugin {
        Some(plugin) => plugin::http_factory(plugin, &config.targets, failure)?,
        None => {
            let method = config
                .method
                .parse()
                .map_err(|_| invalid(format!("invalid HTTP method '{}'", config.method)))?;
            netanvil_http::generator_factory(config.targets.clone(), method)
        }
    };
    let transformers = netanvil_http::transformer_factory(
        config.headers.clone(),
        config.connections.connection_policy.clone(),
    );

    let tls = config.tls_client.clone();
    let version = config.http_version;
    if let Some(tls) = &tls {
        netanvil_http::build_tls_connector(tls, version)
            .map_err(|e| invalid(format!("tls_client: {e}")))?;
    }
    let bandwidth = config.bandwidth_limit_bps;
    let timeout = config.connections.request_timeout;
    let dns_mode = config.connections.dns_mode.clone();
    let sample_rate = config.health_sample_rate;

    if sample_rate > 0.0 {
        if !netanvil_http::is_health_sampling_supported() {
            return Err(invalid(
                "health sampling requires kernel >= 6.0 with io_uring URING_CMD support",
            ));
        }
        let executor = move |health: Option<HealthCounters>| {
            let health = health.expect("the engine provides counters when sampling is on");
            let observe = Observe(SendObserveConfig::new(ObserveConfig {
                sample_rate,
                worker_cpu: 0,
                counters: health.affinity,
                tcp_health: health.tcp_health,
            }));
            HttpExecutor::with_connection_config_wrapped(
                tls.as_ref(),
                bandwidth,
                timeout,
                false,
                dns_mode.clone(),
                version,
                observe,
            )
            .expect("the TLS configuration was checked")
        };
        assemble(config, executor, generators, transformers)
    } else {
        let executor = move |_| {
            HttpExecutor::with_connection_config(
                tls.as_ref(),
                bandwidth,
                timeout,
                false,
                dns_mode.clone(),
                version,
            )
            .expect("the TLS configuration was checked")
        };
        assemble(config, executor, generators, transformers)
    }
}

/// The last step, common to every protocol.
fn assemble<E, F>(
    config: TestConfig,
    executor: F,
    generators: GenericGeneratorFactory<E::Spec>,
    transformers: GenericTransformerFactory<E::Spec>,
) -> Result<PreparedTest>
where
    E: RequestExecutor + 'static,
    F: Fn(Option<HealthCounters>) -> E + Send + Sync + 'static,
{
    let protocol = config.protocol_kind();
    if let Some(log) = &config.event_log {
        std::fs::create_dir_all(&log.output_dir).map_err(|e| {
            invalid(format!(
                "cannot create event log directory '{}': {e}",
                log.output_dir
            ))
        })?;
    }

    Ok(PreparedTest {
        start: Box::new(move |hooks| {
            let recorder = hooks.event_recorder.or_else(|| {
                let log = config.event_log.as_ref()?;
                Some(event_log(log, protocol, config.error_status_threshold))
            });
            let mut builder = GenericTestBuilder::new(config, executor, generators, transformers);
            if let Some(callback) = hooks.on_progress {
                builder = builder.on_progress(callback);
            }
            if let Some(commands) = hooks.commands {
                builder = builder.external_commands(commands);
            }
            if let Some(source) = hooks.pushed_signals {
                builder = builder.pushed_signal_source(source);
            }
            if let Some(factory) = recorder {
                builder = builder.event_recorder_factory(factory);
            }
            if let Some(tx) = hooks.ready {
                builder = builder.ready_signal(tx);
            }
            builder.run()
        }),
    })
}

/// Created when the test starts because timestamps are relative to an anchor.
fn event_log(
    log: &EventLogOutput,
    protocol: Protocol,
    error_status_threshold: u16,
) -> EventRecorderFactory {
    netanvil_events::EventSchemaBuilder::new(protocol.name())
        .with_errors(error_status_threshold)
        .with_all()
        .sample_rate(log.sample_rate)
        .build()
        .into_factory(log.output_dir.clone(), netanvil_events::TimeAnchor::now())
}

fn invalid(message: impl Into<String>) -> NetAnvilError {
    NetAnvilError::Config(message.into())
}
