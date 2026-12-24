use std::time::Duration;

use anyhow::{anyhow, Context};

use netanvil_agent::AgentServer;
use netanvil_core::isolation;
use netanvil_core::placement::{self, CpuClaim};

use crate::access::{announce, explain, AgentAccess, Exposure, Kind, MetricsAccess};
use crate::cpu_args::CpuArgs;
use crate::output::Failure;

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
    max_plugin_memory: Option<u32>,
    max_plugin_load_timeout: Duration,
    max_plugin_call_timeout: Duration,
) -> Result<(), Failure> {
    let artifact_dir = exposure.artifact_dir()?;
    let metrics_token = metrics_access.load()?;
    let has_metrics_token = metrics_token.is_some();
    let access = access.load(exposure, metrics_token.clone())?;

    // Before auto-detecting cores: a previous --isolate-cpus run may have
    // confined PID 1, and therefore this process, to one housekeeping core.
    isolation::undo_inherited_shield();
    let has_layout = cpus.is_given();
    cpus.apply(cores).map_err(Failure::usage)?;

    let cores = if cores == 0 {
        // Auto-detect: use the I/O worker count, matching what the engine
        // actually uses.
        // This is what gets reported via /info and used by the leader for
        // weight computation and semaphore sizing.
        placement::default_worker_count()
    } else {
        cores
    };

    // What a test with this many workers is going to get. Each claims its own.
    let cpus = CpuClaim::new(cores).map_err(anyhow::Error::from)?;
    tracing::info!("{}", cpus.describe());
    let misc_core = cpus.layout().coordinator;
    if isolate_cpus && misc_core.is_none() {
        let problem = "there is no CPU for the coordinator, where everything else would go";
        if has_layout {
            let error = anyhow!("--isolate-cpus has no effect with this --cpu-layout: {problem}");
            return Err(Failure::usage(error));
        }
        tracing::warn!("not isolating CPUs: {problem}");
    }

    tracing::info!(
        cores,
        node_id = node_id.as_deref().unwrap_or("-"),
        version = crate::VERSION,
        "starting agent"
    );
    let mut server = AgentServer::with_access(&listen, cores, node_id, access.clone())
        .map_err(|e| explain(Kind::Agent, &listen, e))?;
    let addr = server.local_addr().context("no address for the agent")?;
    announce(Kind::Agent, &listen, addr, &access);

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
    let millis = |time: Duration| u64::try_from(time.as_millis()).map_err(Failure::usage);
    max.load_timeout_ms = millis(max_plugin_load_timeout)?;
    max.call_timeout_ms = millis(max_plugin_call_timeout)?;
    tracing::info!(?max, "limits for plugins");
    server.set_max_plugin_limits(max);

    if let Some(misc_core) = misc_core.filter(|_| isolate_cpus) {
        // The engine uses the same layout for its threads.
        let hot_cores = cpus.hot_cpus();
        let shield = isolation::shield_hot_cores(&hot_cores, misc_core);
        tracing::info!(
            migrated = shield.migrated,
            skipped = shield.skipped,
            failed = shield.failed,
            %hot_cores,
            %misc_core,
            "shielded hot cores from system threads"
        );
    }
    drop(cpus);

    // Blocks until Ctrl+C.
    Ok(server.run().context("the agent cannot continue")?)
}
