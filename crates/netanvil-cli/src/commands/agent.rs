use anyhow::{Context, Result};

use netanvil_agent::AgentServer;
use netanvil_core::isolation::{self, CoreLayout};

use crate::access::{announce, explain, AgentAccess, Exposure, Kind, MetricsAccess};
use crate::parsing::parse_millis;

#[allow(clippy::too_many_arguments)]
pub fn run(
    listen: String,
    node_id: Option<String>,
    cores: usize,
    metrics_port: Option<u16>,
    access: AgentAccess,
    metrics_access: MetricsAccess,
    exposure: Exposure,
    isolate_cpus: bool,
    max_plugin_memory: Option<u32>,
    max_plugin_load_timeout: &str,
    max_plugin_call_timeout: &str,
) -> Result<()> {
    let artifact_dir = exposure.artifact_dir()?;
    let metrics_token = metrics_access.load()?;
    let has_metrics_token = metrics_token.is_some();
    let access = access.load(exposure, metrics_token.clone())?;

    // Before auto-detecting cores: a previous --isolate-cpus run may have
    // confined PID 1, and therefore this process, to one housekeeping core.
    isolation::undo_inherited_shield();

    let cores = if cores == 0 {
        // Auto-detect: use the I/O worker count (available - 2 reserved for
        // timer + housekeeping), matching what the engine actually uses.
        // This is what gets reported via /info and used by the leader for
        // weight computation and semaphore sizing.
        isolation::default_worker_count()
    } else {
        cores
    };

    tracing::info!(
        cores,
        node_id = node_id.as_deref().unwrap_or("-"),
        version = crate::VERSION,
        "starting agent"
    );
    let mut server = AgentServer::with_access(&listen, cores, node_id, access.clone())
        .map_err(|e| explain(Kind::Agent, &listen, e))?;
    announce(Kind::Agent, &listen, server.local_addr()?, &access);

    if let Some(port) = metrics_port {
        let addr = server
            .serve_metrics(&port.to_string(), metrics_token)
            .context(format!("failed to serve metrics on port {port}"))?;
        MetricsAccess::announce(addr, has_metrics_token);
    }

    if let Some(dir) = artifact_dir {
        server.set_artifact_dir(dir);
    }

    let mut max = server.max_plugin_limits();
    max.memory_mb = max_plugin_memory.unwrap_or(max.memory_mb);
    max.load_timeout_ms = parse_millis("--max-plugin-load-timeout", max_plugin_load_timeout)?;
    max.call_timeout_ms = parse_millis("--max-plugin-call-timeout", max_plugin_call_timeout)?;
    tracing::info!(?max, "limits for plugins");
    server.set_max_plugin_limits(max);

    if isolate_cpus {
        // The engine uses the same layout for its threads.
        let layout = CoreLayout::new(&isolation::allowed_cpus(), cores);
        if let Some(misc_core) = layout.coordinator {
            let hot_cores = layout.hot_cpus();
            let shield = isolation::shield_hot_cores(&hot_cores, misc_core);
            tracing::info!(
                migrated = shield.migrated,
                skipped = shield.skipped,
                failed = shield.failed,
                ?hot_cores,
                misc_core,
                "shielded hot cores from system threads"
            );
        } else {
            tracing::debug!("skipping CPU isolation (not enough cores for dedicated housekeeping)");
        }
    }

    server.run().context("the agent cannot continue") // blocks until Ctrl+C
}
