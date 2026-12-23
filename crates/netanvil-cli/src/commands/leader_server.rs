use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};

use netanvil_distributed::{
    LeaderApiState, LeaderMetricsState, LeaderServer, QueueConfig, ResultStore, TestQueue,
};
use netanvil_serve::Service;
use netanvil_types::SubmissionPolicy;

use crate::access::{
    announce, explain, AgentCredentials, ApiAccess, Exposure, Kind, MetricsAccess,
};

#[allow(clippy::too_many_arguments)]
pub fn run(
    listen: String,
    workers: Vec<String>,
    results_dir: String,
    max_results: usize,
    metrics_port: Option<u16>,
    metrics_access: MetricsAccess,
    agents: AgentCredentials,
    access: ApiAccess,
    exposure: Exposure,
    no_submitted_metrics_url: bool,
    external_metrics_url: Option<String>,
    external_metrics_field: Option<String>,
) -> Result<()> {
    let artifact_dir = exposure.artifact_dir()?;
    let metrics_token = metrics_access.load()?;
    let access = access.load(exposure, metrics_token.clone())?;
    let (tls, token) = agents.load(&workers, metrics_token.as_ref())?;

    tracing::info!(
        listen = %listen,
        workers = workers.len(),
        results_dir = %results_dir,
        max_results,
        metrics_port = metrics_port.map(|p| p.to_string()).unwrap_or_else(|| "none".into()),
        mtls = tls.is_some(),
        token = token.is_some(),
        version = crate::VERSION,
        "starting leader daemon"
    );

    // Nothing else is touched if somebody else could use the leader.
    let api =
        Service::bind(&listen, access.clone()).map_err(|e| explain(Kind::LeaderApi, &listen, e))?;
    let metrics = metrics_port
        .map(|port| MetricsAccess::listen(port, metrics_token))
        .transpose()?;
    announce(Kind::LeaderApi, &listen, api.local_addr()?, &access);

    // Open result store.
    let store = ResultStore::open(&results_dir, max_results)
        .context(format!("failed to open results directory: {results_dir}"))?;

    let loaded = store.list();
    tracing::info!(stored_tests = loaded.len(), "loaded test history from disk");

    // Create test queue.
    let policy = SubmissionPolicy::for_leader(artifact_dir, !no_submitted_metrics_url);
    let queue = TestQueue::with_policy(store, policy);

    // Shared metrics state — used by both the dedicated metrics server
    // and the API server's /metrics/prometheus endpoint.
    let leader_metrics = LeaderMetricsState::new();

    // Shared API state.
    let state = Arc::new(LeaderApiState {
        queue: queue.clone(),
        agents: Arc::new(Mutex::new(Vec::new())),
        leader_metrics: leader_metrics.clone(),
    });

    let queue_config = QueueConfig {
        workers: workers.clone(),
        tls,
        token,
        allow_unencrypted_target_key: false,
        external_metrics_url,
        external_metrics_field,
        agents: state.agents.clone(),
        leader_metrics: leader_metrics.clone(),
    };

    // Single tokio runtime for the entire control plane.
    // All async components (API server, test scheduler, metrics server)
    // run cooperatively on one thread via select! — no Send required.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to create tokio runtime")?;

    rt.block_on(async move {
        let scheduler = queue.run_scheduler(queue_config);
        let api = netanvil_distributed::leader_api::serve(api, state);

        if let Some(service) = metrics {
            let metrics = LeaderServer::new(leader_metrics).serve(service);
            tokio::select! {
                _ = scheduler => {},
                result = api => { result.context("leader API server failed")?; },
                result = metrics => { result.context("metrics server failed")?; },
            }
        } else {
            tokio::select! {
                _ = scheduler => {},
                result = api => { result.context("leader API server failed")?; },
            }
        }

        Ok(())
    })
}
