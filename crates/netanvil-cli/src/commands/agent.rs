use anyhow::{Context, Result};

use netanvil_agent::AgentServer;
use netanvil_core::isolation::{self, CoreLayout};

use crate::parsing::parse_millis;

/// Parse a listen address string into a bind address.
/// Accepts either a bare port ("9090") or addr:port ("10.0.0.2:9090").
fn parse_listen_addr(listen: &str) -> String {
    if listen.contains(':') {
        listen.to_string()
    } else {
        format!("0.0.0.0:{listen}")
    }
}

pub fn run(
    listen: String,
    node_id: Option<String>,
    cores: usize,
    tls_ca: Option<String>,
    tls_cert: Option<String>,
    tls_key: Option<String>,
    metrics_port: Option<u16>,
    trusted_san: Vec<String>,
    isolate_cpus: bool,
    max_plugin_memory: Option<u32>,
    max_plugin_load_timeout: &str,
    max_plugin_call_timeout: &str,
) -> Result<()> {
    let bind_addr = parse_listen_addr(&listen);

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

    let mut server = if let (Some(ca), Some(cert), Some(key)) = (tls_ca, tls_cert, tls_key) {
        let tls = netanvil_types::TlsConfig {
            ca_cert: ca,
            cert,
            key,
        };
        tracing::info!(addr = %bind_addr, cores, node_id = node_id.as_deref().unwrap_or("-"), version = crate::VERSION, "starting agent (mTLS)");
        AgentServer::with_tls(&bind_addr, cores, node_id, &tls)
            .context(format!("failed to start mTLS agent on {bind_addr}"))?
    } else {
        tracing::info!(addr = %bind_addr, cores, node_id = node_id.as_deref().unwrap_or("-"), version = crate::VERSION, "starting agent (plain HTTP)");
        AgentServer::new(&bind_addr, cores, node_id)
            .context(format!("failed to start agent on {bind_addr}"))?
    };

    if let Some(port) = metrics_port {
        server
            .set_metrics_port(port)
            .context(format!("failed to serve metrics on port {port}"))?;
    }

    if !trusted_san.is_empty() {
        server.set_trusted_sans(trusted_san);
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

    server.run(); // blocks until Ctrl+C

    Ok(())
}
