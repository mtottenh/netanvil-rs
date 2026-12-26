pub mod agent;
pub mod certs;
pub mod leader;
pub mod leader_server;
pub mod login;
pub mod signals;
pub mod test;
pub mod users;
pub mod watch;

use anyhow::Context;
use netanvil_serve::{Access, Port, Service};
use netanvil_types::parse::format_duration;
use netanvil_types::{RateConfig, TestConfig};

/// Listen on `--metrics-port` of a leader.
fn listen_for_metrics(leader: Port, port: u16, access: Access) -> anyhow::Result<Service> {
    let service = Service::bind_metrics(leader, &port.to_string(), access)
        .with_context(|| format!("cannot listen on --metrics-port {port}"))?;
    tracing::info!(addr = %service.local_addr()?, "metrics listening");
    Ok(service)
}

/// Point out parts of the test that never happen.
fn warn_about_schedule(config: &TestConfig) {
    let RateConfig::Step { steps } = &config.rate else {
        return;
    };
    let end = config.duration;
    let late = steps.iter().filter(|(start, _)| *start >= end);
    let late: Vec<_> = late.map(|(start, _)| format_duration(*start)).collect();
    if !late.is_empty() {
        tracing::warn!(
            "the test ends after {}, so these steps never happen: {}",
            format_duration(end),
            late.join(", ")
        );
    }
}

/// Fail if the rate depends on a signal that nothing can provide. `has_api` is
/// whether others can send one while the test runs.
fn check_signals(config: &TestConfig, has_api: bool) -> anyhow::Result<()> {
    let (measured, used) = (config.measured_signals(), config.used_signals());
    if let Some(name) = used.iter().find(|name| !measured.contains(name)) {
        if has_api {
            tracing::warn!("the signal external:{name} has to be sent to the control API");
        } else {
            let known = match &measured[..] {
                [] => "there is no --response-signal and no --external-metrics-url".into(),
                measured => format!("the only signals are: {}", measured.join(", ")),
            };
            anyhow::bail!("nothing provides the signal external:{name}: {known}");
        }
    }
    for name in measured.iter().filter(|name| !used.contains(name)) {
        tracing::warn!("the signal {name} is only shown, as no limit or setpoint is about it");
    }
    Ok(())
}
