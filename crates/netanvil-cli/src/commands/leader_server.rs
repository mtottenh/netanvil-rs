use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Context};

use netanvil_distributed::{
    LeaderApiState, LeaderMetricsState, LeaderServer, QueueConfig, ResultStore, TestQueue,
};
use netanvil_proto::log::Log;
use netanvil_serve::{Audit, HealthPort, Port, Service};
use netanvil_types::{MetricsSource, SubmissionPolicy};

use crate::access::{self, ApiFiles, Certificates, ClusterFiles, Exposure};
use crate::commands::signals::Signals;
use crate::output::Failure;

#[allow(clippy::too_many_arguments)]
pub fn run(
    listen: String,
    workers: Vec<String>,
    results_dir: String,
    max_results: usize,
    audit_log: Option<PathBuf>,
    metrics_port: Option<u16>,
    certs: Option<PathBuf>,
    files: ClusterFiles,
    api_files: ApiFiles,
    exposure: Exposure,
    no_submitted_metrics_url: bool,
    external_metrics: Option<MetricsSource>,
    // For whoever watches a test.
    log: Option<Arc<Log>>,
) -> Result<(), Failure> {
    let health_listen = exposure.health_listen;
    let settings = || {
        let artifact_dir = exposure.artifact_dir()?;
        access::refuse_tokens(&[
            access::AGENT_TOKEN,
            access::API_TOKEN,
            access::METRICS_TOKEN,
        ])?;
        let certificates = Certificates::new(certs)?;
        let access = certificates.leader_api(api_files, exposure)?;
        anyhow::Ok((artifact_dir, access, certificates.leader(files)?))
    };
    let (artifact_dir, access, tls) = settings().map_err(Failure::usage)?;

    tracing::info!(
        listen = %listen,
        workers = workers.len(),
        results_dir = %results_dir,
        max_results,
        metrics_port = metrics_port.map(|p| p.to_string()).unwrap_or_else(|| "none".into()),
        version = crate::VERSION,
        "starting leader daemon"
    );

    // Nothing else is touched if another one is running already.
    let mut api = Service::bind(Port::LeaderServer, &listen, access.clone())
        .with_context(|| format!("cannot listen on {listen}"))?;
    let mut metrics = metrics_port
        .map(|port| super::listen_for_metrics(Port::LeaderServer, port, access))
        .transpose()?;
    let health = health_listen
        .map(|addr| {
            let port = HealthPort::bind(addr);
            port.with_context(|| format!("cannot listen on --health-listen {addr}"))
        })
        .transpose()?;
    let api_addr = api.local_addr().context("no address for the API")?;
    tracing::info!(addr = %api_addr, "leader API listening");
    if let Some(port) = &health {
        let addr = port
            .local_addr()
            .context("no address for the health port")?;
        tracing::info!(%addr, "health listening");
    }

    // Open result store.
    let store = ResultStore::open(&results_dir, max_results)
        .context(format!("failed to open results directory: {results_dir}"))?;

    let loaded = store.list();
    tracing::info!(stored_tests = loaded.len(), "loaded test history from disk");

    // Without a record of who does what, there is no leader for several people.
    let audit_log = audit_log.unwrap_or_else(|| Path::new(&results_dir).join("audit.jsonl"));
    let audit = Audit::to(audit_log.clone())
        .with_context(|| format!("cannot write the audit log {}", audit_log.display()))?;
    for service in [&mut api].into_iter().chain(&mut metrics) {
        service.set_audit(audit.clone());
    }

    // Create test queue.
    let policy = SubmissionPolicy::for_leader(artifact_dir, !no_submitted_metrics_url);
    let mut queue = TestQueue::with_policy(store, policy);
    if let Some(log) = log {
        queue = queue.for_watchers(log);
    }

    // Shared metrics state — used by both the dedicated metrics server
    // and the API server's /metrics/prometheus endpoint.
    let leader_metrics = LeaderMetricsState::new(tls.clone());

    // Shared API state.
    let state = Arc::new(LeaderApiState {
        queue: queue.clone(),
        leader_metrics: leader_metrics.clone(),
    });

    let queue_config = QueueConfig {
        workers: workers.clone(),
        tls,
        external_metrics,
        leader_metrics: leader_metrics.clone(),
    };

    // Two threads: one runs the tests, and this one answers clients. Agents end a test if
    // they do not hear from the first one for too long, so it does nothing for others.
    let _responsive = netanvil_core::priority::stay_responsive();
    let scheduler = queue
        .run_on_own_thread(queue_config)
        .context("cannot start the thread that runs the tests")?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        // They work on large bodies, which can wait.
        .on_thread_start(netanvil_core::priority::be_ordinary)
        .build()
        .context("failed to create tokio runtime")?;

    let ended = rt.block_on(async move {
        let mut signals = Signals::new()?;
        let api = netanvil_distributed::leader_api::serve(api, state);
        let metrics = async {
            match metrics {
                Some(service) => LeaderServer::new(leader_metrics).serve(service).await,
                None => std::future::pending().await,
            }
        };
        let health = async {
            match health {
                // If it hangs, there is no answer. A restart would not help against
                // anything else, such as agents that cannot be reached.
                Some(port) => port.serve(|| true).await,
                None => std::future::pending().await,
            }
        };
        let interrupted = async {
            signals.next().await;
            tracing::warn!(
                "ending; a running test is cancelled, unless it only waits for its last \
                 requests, and its result is stored. To leave at once, interrupt this \
                 again: the agents then stop when they notice that this leader is gone"
            );
            queue.shut_down();
            signals.next().await;
        };
        tokio::select! {
            ended = scheduler => ended.map_err(|_| {
                anyhow!(
                    "the thread \"netanvil-tests\", which runs the tests, has ended because of a \
                     mistake in this program: its last message is above"
                )
            }),
            result = api => result.context("leader API server failed"),
            result = metrics => result.context("metrics server failed"),
            result = health => result.context("health port failed"),
            _ = interrupted => Err(anyhow!("interrupted; the agents may still be busy for a while")),
        }
    });
    Ok(ended?)
}
