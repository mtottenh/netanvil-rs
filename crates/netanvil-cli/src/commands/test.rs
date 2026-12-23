use std::time::Duration;

use anyhow::{bail, Context, Result};

use netanvil_api::{ControlServer, SharedState};
use netanvil_core::report::ProgressLine;
use netanvil_runner::Hooks;
use netanvil_serve::Access;
use netanvil_types::{
    ConnectionConfig, EventLogOutput, InFlightCap, ProtocolConfig, RateConfig, TestConfig,
};

use crate::access::{warn_unencrypted, ApiToken};
use crate::output;
use crate::parsing::*;
use crate::target_args::TargetArgs;

#[allow(clippy::too_many_arguments)]
pub fn run(
    url: Vec<String>,
    plugin: PluginArgs,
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
    scheduler: String,
    cores: usize,
    timeout: Option<String>,
    drain_timeout: Option<String>,
    max_in_flight: InFlightCap,
    headers: Vec<String>,
    error_threshold: u16,
    pid_constraints: Vec<String>,
    pid_autotune_duration: String,
    connection_policy: String,
    persistent_ratio: f64,
    conn_lifetime: Option<String>,
    output: String,
    api_port: Option<u16>,
    api_token: ApiToken,
    http_version: String,
    bandwidth: Option<String>,
    response_signals: Vec<String>,
    payload: Option<String>,
    payload_hex: Option<String>,
    payload_file: Option<String>,
    framing: String,
    delimiter: String,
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
    event_log_dir: Option<String>,
    event_sample_rate: f64,
    health_sample_rate: f64,
    control_trace: Option<String>,
    latency_us: Option<u32>,
    error_rate: Option<u32>,
    udp: UdpArgs,
    target: TargetArgs,
) -> Result<()> {
    let duration = parse_duration(&duration).context("invalid --duration")?;
    let timeout = request_timeout(timeout.as_deref(), &url)?;
    let drain_timeout = drain_timeout
        .as_deref()
        .map(parse_duration)
        .transpose()
        .context("invalid --drain-timeout")?;
    let bandwidth_bps = bandwidth
        .as_deref()
        .map(parse_bandwidth)
        .transpose()
        .context("invalid --bandwidth")?;
    let http_version = parse_http_version(&http_version).context("invalid --http-version")?;
    let autotune_dur =
        parse_duration(&pid_autotune_duration).context("invalid --pid-autotune-duration")?;
    let scheduler = parse_scheduler(&scheduler).context("invalid --scheduler")?;
    let ramp_warmup_dur = parse_duration(&ramp_warmup).context("invalid --ramp-warmup")?;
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

    let conn_policy = parse_connection_policy(
        &connection_policy,
        persistent_ratio,
        conn_lifetime.as_deref(),
    )?;

    let protocol = build_protocol_config(
        &url,
        &ProtocolArgs {
            payload: payload.as_deref(),
            payload_hex: payload_hex.as_deref(),
            payload_file: payload_file.as_deref(),
            framing: &framing,
            delimiter: Some(&delimiter),
            no_response,
            mode: &mode,
            request_size: request_size.as_deref(),
            response_size: response_size.as_deref(),
            latency_us,
            error_rate,
            dns_domains: dns_domains.as_deref(),
            dns_query_type: &dns_query_type,
            udp: Some(&udp),
        },
    )?;
    let plugin = plugin.load()?;
    // The script belongs to the user of this process.
    #[cfg(feature = "v8")]
    netanvil_runner::allow_js_plugins();

    let mut config = TestConfig {
        targets: url,
        method,
        duration,
        rate,
        scheduler,
        headers,
        num_cores: cores,
        connections: ConnectionConfig {
            request_timeout: timeout,
            connection_policy: conn_policy,
            max_in_flight_per_core: max_in_flight,
            ..Default::default()
        },
        drain_timeout,
        control_interval: Duration::from_secs(3),
        error_status_threshold: error_threshold,
        bandwidth_limit_bps: bandwidth_bps,
        http_version,
        response_signal_headers: parse_response_signals(&response_signals)?,
        plugin,
        protocol,
        event_log: event_log_dir.map(|output_dir| EventLogOutput {
            output_dir,
            sample_rate: event_sample_rate,
        }),
        health_sample_rate,
        control_trace,
        ..Default::default()
    };
    target.apply(&mut config)?;

    let rate_desc = match &config.rate {
        RateConfig::Static { rps } => format!("{rps} RPS (static)"),
        RateConfig::Step { steps } => format!("{} steps", steps.len()),
        RateConfig::Adaptive {
            bounds,
            constraints,
            warmup,
            initial_rps,
            ..
        } => {
            if let Some(w) = warmup {
                format!(
                    "{:.0} RPS warmup (adaptive, {:.0}-{:.0} RPS, {} constraints)",
                    w.rps,
                    bounds.min_rps,
                    bounds.max_rps,
                    constraints.len()
                )
            } else {
                format!(
                    "{:.0} RPS initial (adaptive, {:.0}-{:.0} RPS, {} constraints)",
                    initial_rps.unwrap_or(bounds.min_rps),
                    bounds.min_rps,
                    bounds.max_rps,
                    constraints.len()
                )
            }
        }
    };

    let bw_desc = match bandwidth_bps {
        Some(bps) => format!(", bandwidth: {}", format_bandwidth(bps)),
        None => String::new(),
    };
    eprintln!(
        "Running load test: {} target(s), {rate_desc}, {:?} duration, {} cores{bw_desc}",
        config.targets.len(),
        duration,
        if cores == 0 {
            "auto".to_string()
        } else {
            cores.to_string()
        },
    );

    if let Some(protocol) = &config.protocol {
        eprintln!("  protocol: {}", describe_protocol(protocol));
    }
    if let Some(log) = &config.event_log {
        eprintln!(
            "  event log: {} (sample rate: {:.0}%)",
            log.output_dir,
            log.sample_rate * 100.0
        );
    }
    if let Some(path) = &config.control_trace {
        eprintln!("  control trace: {path}");
    }

    let state = SharedState::new();
    state.set_protocol(config.protocol_kind());
    let test = netanvil_runner::prepare(config)?;

    let mut hooks = Hooks::new();
    if let Some(port) = api_port {
        let (command_tx, command_rx) = flume::unbounded();
        let access = Access {
            token: api_token.load()?,
            ..Default::default()
        };
        let has_token = access.is_protected();
        let server = ControlServer::new(&port.to_string(), access, state.clone(), command_tx)
            .context(format!("failed to start API server on port {port}"))?;
        let addr = server.local_addr()?;
        let _server_handle = server.spawn();
        tracing::info!(%addr, "control API listening");
        if has_token {
            // This API has no certificates.
            let what = format!("Clients send the token to {addr}");
            warn_unencrypted(&what, "no token and an SSH tunnel to this machine");
        }
        if addr.ip().is_loopback() {
            tracing::info!(
                "only programs on this machine can use the control API; with a token \
                 (--api-token-file), others can, too"
            );
        }

        let signals = state.clone();
        hooks = hooks
            .commands(command_rx)
            .pushed_signals(move || signals.pushed_signals());
    }
    let hooks = hooks.on_progress(move |update| {
        state.update_from_progress(update);
        eprint!("\r{}", ProgressLine::new(update));
    });

    let result = test.run(hooks).context("load test failed")?;

    eprintln!(); // newline after progress

    let output_format = output::OutputFormat::parse(&output).map_err(|e| anyhow::anyhow!(e))?;
    output::print_results(&result, output_format);
    check_complete(result.stuck_threads)
}

/// The result has been printed, but scripts must not take it for a good one.
fn check_complete(stuck_threads: usize) -> Result<()> {
    if stuck_threads > 0 {
        bail!("{stuck_threads} threads did not stop, so the result is incomplete");
    }
    Ok(())
}

fn describe_protocol(protocol: &ProtocolConfig) -> String {
    match protocol {
        ProtocolConfig::Tcp(tcp) => format!(
            "TCP, mode: {}, payload: {} bytes, request_size: {:?}, response_size: {:?}",
            tcp.mode,
            tcp.payload.len(),
            tcp.request_size,
            tcp.response_size
        ),
        ProtocolConfig::Udp(udp) => format!(
            "UDP, {} byte payload, response: {}, matching: {:?}",
            udp.payload.len(),
            udp.expect_response,
            udp.matching
        ),
        ProtocolConfig::Dns(dns) => format!(
            "DNS, query_type: {}, domains: {}",
            dns.query_type,
            dns.domains.len()
        ),
        ProtocolConfig::Redis(_) => "Redis".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_incomplete_result_is_a_failure() {
        assert!(check_complete(0).is_ok());
        let error = check_complete(2).unwrap_err().to_string();
        assert!(error.starts_with("2 threads did not stop"), "{error}");
    }
}
