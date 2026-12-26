use std::cell::RefCell;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Context;

use netanvil_api::{document, Commands, ControlServer, SharedState, TestSide};
use netanvil_core::WorkerCommand;
use netanvil_proto::log::Log;
use netanvil_runner::{Hooks, Machine};
use netanvil_serve::{Access, Measurement};
use netanvil_types::{
    MetricsSource, NetAnvilError, PluginType, ProtocolConfig, RateConfig, TestConfig,
};

use crate::access::{self, Certificates};
use crate::commands::signals::{Interrupts, Nth};
use crate::cpu_args::CpuArgs;
use crate::dashboard::{local, View};
use crate::output::{self, note, Failure, OutputArgs, Progress};
use crate::parsing::format_bandwidth;
use crate::report::ProgressLine;

pub fn run(
    config: TestConfig,
    cpus: CpuArgs,
    output: OutputArgs,
    api_port: Option<u16>,
    certs: Option<PathBuf>,
    // Only for the dashboard, which is wanted if this is there.
    log: Option<Arc<Log>>,
) -> Result<ExitCode, Failure> {
    let (config, api) = check(config, api_port, certs)?;
    cpus.apply(config.cores).map_err(Failure::usage)?;
    let interrupts = Interrupts::start(
        output.format,
        "interrupted; the test ended at once, without a result",
    )?;
    describe(&config);

    let criteria = config.criteria.clone();
    let state = SharedState::new();
    state.set_test(&config);
    if matches!(&config.plugin, Some(plugin) if plugin.plugin_type == PluginType::Js) {
        // The script belongs to the user of this process.
        netanvil_runner::allow_js_plugins().map_err(Failure::usage)?;
    }
    // The view needs some of it.
    let seen = log.is_some().then(|| config.clone());
    if seen.is_some() {
        // Before the test looks how many connections it can have.
        netanvil_dashboard::open_files();
    }
    let load = config.planned_load();
    // The API only starts once there is a test.
    let machine = Machine::this().reserve_files(api.as_ref().map_or(0, |_| ControlServer::FILES));
    let test = netanvil_runner::prepare_on(&machine, config, load).map_err(|e| match e {
        // For example a plugin with a syntax error.
        NetAnvilError::Config(_) => Failure::usage(e),
        _ => anyhow::Error::from(e).into(),
    })?;
    state.set_target_changes(test.target_changes());

    let (hooks, commands) = match api {
        Some((port, access)) => serve(port, access, state.clone())?,
        None => {
            let (commands, received) = flume::unbounded();
            // These are only for signals and the view.
            let hooks = Hooks::new().commands(received).keep_in_flight_limit();
            (hooks, Commands::new(commands))
        }
    };
    let mut hooks = hooks.on_drain(interrupts.on_drain());
    let stop = commands.clone();
    interrupts.test_starts(move |nth| {
        // Nobody receives it if the test has just ended.
        let _ = stop.send(match nth {
            Nth::First => WorkerCommand::Stop,
            Nth::Second => WorkerCommand::StopNow,
        });
        true
    });
    let mut shown = None;
    if let Some((config, log)) = seen.zip(log) {
        (shown, hooks) = local::show(&config, commands, log, hooks);
    }
    let (view, teller) = shown.unzip();
    let progress = Rc::new(RefCell::new(Progress::new()));
    let shown = progress.clone();
    let hooks = hooks.on_progress(move |update| {
        state.update_from_progress(update);
        if teller.as_ref().is_some_and(|teller| teller.tell(update)) {
            return;
        }
        let line = ProgressLine(update);
        shown.borrow_mut().show(update.elapsed, line);
    });

    let result = {
        let _measurement = Measurement::begin();
        test.run(hooks)
    };
    let has_line = !view.as_ref().is_some_and(View::is_open);
    // Before signals end this program again, which would leave the view on the terminal.
    drop(view);
    let was_stopped = interrupts.end();
    if has_line {
        progress.borrow().end();
    }
    let by_signal = "the test was stopped by a signal";
    let result = result.map_err(|e| match e {
        // For example an event log that cannot be created.
        NetAnvilError::Config(_) => Failure::usage(e),
        _ if was_stopped => anyhow::Error::from(e).context(by_signal).into(),
        _ => anyhow::Error::from(e).context("load test failed").into(),
    })?;
    let verdict = result.judge(&criteria);
    let error = result.incomplete.clone().map(anyhow::Error::msg);
    let error = match was_stopped {
        true => Some(match error {
            Some(error) => error.context(by_signal),
            None => anyhow::anyhow!(by_signal),
        }),
        false => error,
    };
    output::finish(document(&result, None, Some(verdict)), error, output.format)
}

/// What can be checked before anything is started. Also returns what the control API
/// needs, if there is one.
pub(crate) fn check(
    config: TestConfig,
    api_port: Option<u16>,
    certs: Option<PathBuf>,
) -> Result<(TestConfig, Option<(u16, Access)>), Failure> {
    // Below, an error would not name the option.
    if let Some(source) = &config.external_metrics {
        MetricsSource::parse_for_node(&source.url)
            .map_err(|e| Failure::usage(anyhow::anyhow!("--external-metrics-url: {e}")))?;
    }
    config.validate().map_err(Failure::usage)?;
    super::warn_about_schedule(&config);
    super::check_signals(&config, api_port.is_some()).map_err(Failure::usage)?;
    let api = |port| {
        access::refuse_tokens(&[access::API_TOKEN])?;
        let access = Certificates::new(certs)?.of_a_test("the control API (--api-port)")?;
        anyhow::Ok((port, access))
    };
    let api = api_port.map(api).transpose().map_err(Failure::usage)?;
    Ok((config, api))
}

/// Offer the control API while the test runs. Also returns where to send commands.
fn serve(port: u16, access: Access, state: SharedState) -> Result<(Hooks, Commands), Failure> {
    let (server, test) = ControlServer::new(&port.to_string(), access, state)
        .context(format!("failed to start API server on port {port}"))?;
    let addr = server.local_addr().context("no address for the API")?;
    let sender = server.commands();
    let _server_handle = server.spawn();
    tracing::info!(%addr, "control API listening");
    let TestSide {
        commands,
        on_drain,
        pushed_signals,
    } = test;
    let hooks = Hooks::new()
        .commands(commands)
        .on_drain(on_drain)
        .pushed_signals(pushed_signals);
    Ok((hooks, sender))
}

/// Say what is about to happen.
fn describe(config: &TestConfig) {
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

    let http = config.protocol.http();
    let bw_desc = match http.and_then(|http| http.bandwidth) {
        Some(bps) => format!(", bandwidth: {}", format_bandwidth(bps)),
        None => String::new(),
    };
    note(format_args!(
        "Running load test: {} target(s), {rate_desc}, {:?} duration, {} cores{bw_desc}\n",
        config.targets.len(),
        config.duration,
        match config.cores {
            0 => "auto".to_string(),
            cores => cores.to_string(),
        },
    ));

    if let Some(protocol) = describe_protocol(&config.protocol) {
        note(format_args!("  protocol: {protocol}\n"));
    }
    if let Some(log) = &config.event_log {
        note(format_args!(
            "  event log: {} (sample rate: {:.0}%)\n",
            log.output_dir,
            log.sample_rate * 100.0
        ));
    }
    if let Some(path) = &config.control_trace {
        note(format_args!("  control trace: {path}\n"));
    }
}

/// `None` for HTTP, which needs no mention.
fn describe_protocol(protocol: &ProtocolConfig) -> Option<String> {
    Some(match protocol {
        ProtocolConfig::Http(_) => return None,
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
        ProtocolConfig::Redis(redis) => format!("Redis, command: {}", redis.command),
    })
}
