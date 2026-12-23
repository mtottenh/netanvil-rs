use std::io::IsTerminal;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};

use netanvil_distributed::{LeaderMetricsState, LeaderServer, QueueConfig, ResultStore, TestQueue};
use netanvil_types::{ConnectionConfig, InFlightCap, SchedulerConfig, TestConfig};

use crate::access::{AgentCredentials, MetricsAccess};
use crate::parsing::*;
use crate::target_args::TargetArgs;

#[allow(clippy::too_many_arguments)]
pub fn run(
    workers: Vec<String>,
    url: Vec<String>,
    plugin: Option<String>,
    plugin_type: String,
    method: String,
    rps: f64,
    duration: String,
    rate_mode: String,
    steps: Option<String>,
    pid_metric: String,
    pid_target: f64,
    pid_kp: Option<f64>,
    pid_ki: Option<f64>,
    pid_kd: Option<f64>,
    pid_min_rps: f64,
    pid_max_rps: f64,
    pid_constraints: Vec<String>,
    pid_autotune_duration: String,
    cores: usize,
    timeout: String,
    drain_timeout: Option<String>,
    max_in_flight: InFlightCap,
    headers: Vec<String>,
    error_threshold: u16,
    external_metrics_url: Option<String>,
    external_metrics_field: Option<String>,
    agents: AgentCredentials,
    http_version: String,
    response_signals: Vec<String>,
    payload: Option<String>,
    payload_hex: Option<String>,
    payload_file: Option<String>,
    framing: String,
    no_response: bool,
    mode: String,
    request_size: Option<String>,
    response_size: Option<String>,
    dns_domains: Option<String>,
    dns_query_type: String,
    ramp_warmup: String,
    ramp_multiplier: f64,
    ramp_max_errors: f64,
    baseline_floor: f64,
    latency_limit: Option<f64>,
    error_rate_limit: Option<f64>,
    latency_setpoint: Option<f64>,
    rate_config: Option<String>,
    metrics_port: Option<u16>,
    metrics_access: MetricsAccess,
    output: String,
    health_sample_rate: f64,
    control_trace: Option<String>,
    target: TargetArgs,
    allow_unencrypted_target_key: bool,
) -> Result<()> {
    let output_format =
        crate::output::OutputFormat::parse(&output).map_err(|e| anyhow::anyhow!(e))?;
    let duration = parse_duration(&duration).context("invalid --duration")?;
    let timeout = parse_duration(&timeout).context("invalid --timeout")?;
    let drain_timeout = drain_timeout
        .map(|t| parse_duration(&t))
        .transpose()
        .context("invalid --drain-timeout")?;
    let autotune_dur =
        parse_duration(&pid_autotune_duration).context("invalid --pid-autotune-duration")?;
    let ramp_warmup_dur = parse_duration(&ramp_warmup).context("invalid --ramp-warmup")?;
    let http_version = parse_http_version(&http_version).context("invalid --http-version")?;
    let headers: Vec<(String, String)> = headers
        .iter()
        .map(|h| parse_header(h))
        .collect::<Result<_>>()?;
    let rate = build_rate_config(
        &rate_mode,
        rps,
        steps.as_deref(),
        &PidArgs {
            metric: &pid_metric,
            target: pid_target,
            kp: pid_kp,
            ki: pid_ki,
            kd: pid_kd,
            min_rps: pid_min_rps,
            max_rps: pid_max_rps,
            constraints: &pid_constraints,
            autotune_duration: autotune_dur,
        },
        &RampArgs {
            warmup_duration: ramp_warmup_dur,
            latency_multiplier: ramp_multiplier,
            max_error_rate: ramp_max_errors,
            baseline_floor_ms: baseline_floor,
        },
        &AdaptiveShortcutArgs {
            latency_limit_ms: latency_limit,
            error_rate_limit_pct: error_rate_limit,
            latency_setpoint_ms: latency_setpoint,
            config_file: rate_config.clone(),
        },
    )?;

    // Embedded in the configuration so that agents can load it.
    let plugin_config = plugin
        .as_deref()
        .map(|path| load_plugin(path, &plugin_type))
        .transpose()?;

    let protocol = build_protocol_config(
        &url,
        &ProtocolArgs {
            payload: payload.as_deref(),
            payload_hex: payload_hex.as_deref(),
            payload_file: payload_file.as_deref(),
            framing: &framing,
            delimiter: None,
            no_response,
            mode: &mode,
            request_size: request_size.as_deref(),
            response_size: response_size.as_deref(),
            latency_us: None,
            error_rate: None,
            dns_domains: dns_domains.as_deref(),
            dns_query_type: &dns_query_type,
            udp: None,
        },
    )?;

    let mut config = TestConfig {
        targets: url,
        method,
        duration,
        rate,
        scheduler: SchedulerConfig::ConstantRate,
        headers,
        num_cores: cores,
        connections: ConnectionConfig {
            request_timeout: timeout,
            max_in_flight_per_core: max_in_flight,
            ..Default::default()
        },
        drain_timeout,
        control_interval: Duration::from_secs(3),
        error_status_threshold: error_threshold,
        external_metrics_url: external_metrics_url.clone(),
        external_metrics_field: external_metrics_field.clone(),
        bandwidth_limit_bps: None,
        http_version,
        plugin: plugin_config,
        protocol,
        response_signal_headers: parse_response_signals(&response_signals)?,
        health_sample_rate,
        control_trace,
        ..Default::default()
    };
    target.apply(&mut config)?;

    let metrics_token = metrics_access.load()?;
    let (tls, token) = agents.load(&workers, metrics_token.as_ref())?;
    let is_open = tls.is_none() && token.is_none();
    if !allow_unencrypted_target_key {
        netanvil_distributed::check_secrets(&config, tls.is_some()).map_err(|e| {
            anyhow::anyhow!(
                "{e}, where anyone on the network can read it. Encrypt the connections to the \
                 agents with --tls-ca, --tls-cert and --tls-key, or accept the risk with \
                 --allow-unencrypted-target-key"
            )
        })?;
    }

    let summary = format!(
        "{} {:.0} RPS, {:.0}s, {} target(s)",
        rate_mode,
        rps,
        config.duration.as_secs_f64(),
        config.targets.len(),
    );

    tracing::info!(
        agents = workers.len(),
        targets = config.targets.len(),
        rps,
        duration = config.duration.as_secs_f64(),
        plugin = plugin.as_deref().unwrap_or("none"),
        version = crate::VERSION,
        "starting distributed test"
    );

    // Before the test, so that it does not run unobserved.
    let metrics = metrics_port
        .map(|port| MetricsAccess::listen(port, metrics_token))
        .transpose()?;

    // --- Run through the same TestQueue/scheduler path as daemon mode ---

    let leader_metrics = LeaderMetricsState::new();

    // Temporary result store (one-shot mode doesn't persist to disk).
    let tmp_dir = tempfile::tempdir().context("failed to create temp dir for results")?;
    let store = ResultStore::open(tmp_dir.path(), 1).context("failed to open temp result store")?;

    let queue = TestQueue::new(store);
    let test_id = queue
        .enqueue_config(config, summary)
        .map_err(anyhow::Error::from)?;

    let scheduler_queue = queue.clone();
    let queue_config = QueueConfig {
        workers,
        tls,
        token,
        allow_unencrypted_target_key,
        external_metrics_url,
        external_metrics_field,
        agents: Arc::new(Mutex::new(Vec::new())),
        leader_metrics: leader_metrics.clone(),
    };

    // Clone for use after the async block.
    let result_queue = queue.clone();
    let result_test_id = test_id.clone();

    // Single tokio runtime for scheduler + optional metrics + progress polling.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to create tokio runtime")?;

    rt.block_on(async move {
        let scheduler = scheduler_queue.run_scheduler(queue_config);
        tokio::pin!(scheduler);

        // Optional Prometheus metrics server.
        let metrics_future = async {
            if let Some(service) = metrics {
                let served = LeaderServer::new(leader_metrics).serve(service).await;
                tracing::warn!(?served, "metrics are no longer available");
            }
            std::future::pending::<()>().await;
        };
        tokio::pin!(metrics_future);

        // Progress polling loop.
        let is_tty = std::io::stderr().is_terminal();
        let mut last_log_elapsed = Duration::ZERO;
        let progress_poll = async {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;

                let info = queue.get_info(&test_id);
                let status = info.as_ref().map(|i| i.status);

                if let Some(progress) = queue.get_progress(&test_id) {
                    if is_tty {
                        eprint!(
                            "\r  [{:.1}s] {:.0} RPS target | {} requests | {} errors | {} nodes",
                            progress.elapsed.as_secs_f64(),
                            progress.target_rps,
                            progress.counts.requests,
                            progress.counts.errors,
                            progress.active_nodes,
                        );
                    } else if progress.elapsed.saturating_sub(last_log_elapsed)
                        >= Duration::from_secs(1)
                    {
                        last_log_elapsed = progress.elapsed;
                        tracing::info!(
                            elapsed_secs = format!("{:.1}", progress.elapsed.as_secs_f64()),
                            target_rps = format!("{:.0}", progress.target_rps),
                            total_requests = progress.counts.requests,
                            total_errors = progress.counts.errors,
                            active_nodes = progress.active_nodes,
                            "test progress",
                        );
                    }
                }

                if status.is_some_and(|s| s.is_final()) {
                    break;
                }
            }
        };

        // Run all concurrently; progress_poll completes when test finishes.
        tokio::select! {
            _ = &mut scheduler => {},
            _ = &mut metrics_future => {},
            _ = progress_poll => {},
        }
    });

    if std::io::stderr().is_terminal() {
        eprintln!(); // newline after progress
    }

    // A test that lost an agent has a result, too.
    if let Some(result) = result_queue.get_result(&result_test_id) {
        crate::output::print_stored_results(&result, output_format);
    }
    if let Some(error) = result_queue
        .get_info(&result_test_id)
        .and_then(|info| info.error)
    {
        if is_open && error.to_lowercase().contains("connection refused") {
            anyhow::bail!(
                "the test failed: {error}\n\
                 Agents that were started without a token or certificates only accept leaders on \
                 the same machine. Start them with --agent-token-file, and this leader as well."
            );
        }
        anyhow::bail!("the test failed: {error}");
    }

    Ok(())
}
