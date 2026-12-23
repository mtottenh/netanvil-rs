use anyhow::{Context, Result};

use netanvil_agent::AgentServer;
use netanvil_core::isolation;
use netanvil_core::placement::{self, CpuClaim};
use netanvil_topology::format_cpu_list;

use crate::access::{announce, explain, AgentAccess, Exposure, Kind, MetricsAccess};
use crate::cpu_args::CpuArgs;

#[allow(clippy::too_many_arguments)]
pub fn run(
    listen: String,
    node_id: Option<String>,
    cores: usize,
    metrics_port: Option<u16>,
    access: AgentAccess,
    metrics_access: MetricsAccess,
    exposure: Exposure,
    cpus: CpuArgs,
    isolate_cpus: bool,
) -> Result<()> {
    let artifact_dir = exposure.artifact_dir()?;
    let metrics_token = metrics_access.load()?;
    let has_metrics_token = metrics_token.is_some();
    let access = access.load(exposure, metrics_token.clone())?;

    // Before auto-detecting cores: a previous --isolate-cpus run may have
    // confined PID 1, and therefore this process, to one housekeeping core.
    isolation::undo_inherited_shield();
    cpus.apply()?;

    let cores = if cores == 0 {
        // Auto-detect: use the I/O worker count, matching what the engine
        // actually uses.
        // This is what gets reported via /info and used by the leader for
        // weight computation and semaphore sizing.
        placement::default_worker_count()
    } else {
        cores
    };

    // What a test with this many workers gets, see below. Tests claim their own.
    let cpus = CpuClaim::new(cores)?;
    tracing::info!("{}", cpus.describe());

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

    if isolate_cpus {
        // The engine uses the same layout for its threads.
        if let Some(misc_core) = cpus.layout().coordinator {
            let hot_cores = cpus.hot_cpus();
            let shield = isolation::shield_hot_cores(&hot_cores, misc_core);
            tracing::info!(
                migrated = shield.migrated,
                skipped = shield.skipped,
                failed = shield.failed,
                hot_cores = format_cpu_list(&hot_cores),
                %misc_core,
                "shielded hot cores from system threads"
            );
        } else {
            tracing::warn!("not isolating CPUs: the CPU layout has none for the coordinator");
        }
    }
    drop(cpus);

    server.run().context("the agent cannot continue") // blocks until Ctrl+C
}
