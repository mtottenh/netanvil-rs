use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context};

use netanvil_certs::files;
use netanvil_distributed::{
    LeaderApiState, LeaderMetricsState, LeaderServer, QueueConfig, ResultStore, TestQueue,
};
use netanvil_proto::log::Log;
use netanvil_serve::{Access, Audit, ClientTls, HealthPort, Port, ServerTls, Service};
use netanvil_types::{MetricsSource, SubmissionPolicy};

use crate::access::{self, ApiFiles, Certificates, ClusterFiles, DaemonFiles, Exposure};
use crate::commands::signals::Signals;
use crate::output::Failure;

#[allow(clippy::too_many_arguments)]
pub fn run(
    listen: String,
    workers: Vec<String>,
    daemon: DaemonFiles,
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
    let settings = || {
        let artifact_dir = exposure.artifact_dir()?;
        access::refuse_tokens(&[
            access::AGENT_TOKEN,
            access::API_TOKEN,
            access::METRICS_TOKEN,
        ])?;
        let certificates = Certificates::new(certs)?;
        let api_files = certificates.api(api_files)?;
        let tls = certificates.leader(files)?;
        daemon.check()?;
        anyhow::Ok((artifact_dir, api_files, tls))
    };
    let (artifact_dir, api_files, tls) = settings().map_err(Failure::usage)?;

    let results = daemon.results();
    let results_dir = results.display();
    files::create_dir_all(results).context("cannot create --results-dir")?;
    // The CA for users is in it.
    files::check_dir(results).context(
        "cannot use --results-dir, where only the user of the daemon may change anything. In a \
         volume of a container, name a directory that does not exist yet. It stays as it is if a \
         pod has fsGroupChangePolicy: OnRootMismatch",
    )?;
    // Until this process ends. Before that, nothing in it may be touched.
    let _ours = daemon.occupy(&listen)?;
    // Without a record of who does what, there is no leader for several people.
    let audit_log = audit_log.unwrap_or_else(|| results.join("audit.jsonl"));
    let audit = Audit::to(audit_log.clone())
        .with_context(|| format!("cannot write the audit log {}", audit_log.display()))?;
    let entrance = daemon.entrance(&api_files, audit.clone());
    let entrance = entrance.map_err(Failure::usage)?;
    let needs_restart = {
        let (entrance, tls) = (entrance.clone(), tls.clone());
        move || needs_restart(&*entrance, &*tls)
    };
    let health_listen = exposure.health_listen;
    let access = Access {
        tls: entrance.clone(),
        allowed_hosts: exposure.allowed_host,
    };

    tracing::info!(
        listen = %listen,
        workers = workers.len(),
        results_dir = %results_dir,
        max_results,
        metrics_port = metrics_port.map(|p| p.to_string()).unwrap_or_else(|| "none".into()),
        version = crate::VERSION,
        "starting leader daemon"
    );

    // No test is touched if another one is running already.
    let mut api = Service::bind(Port::LeaderServer, &listen, access.clone())
        .with_context(|| format!("cannot listen on {listen}"))?;
    api.set_door(entrance);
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
    let store = ResultStore::open(results, max_results)
        .with_context(|| format!("failed to open results directory: {results_dir}"))?;

    let loaded = store.list();
    tracing::info!(stored_tests = loaded.len(), "loaded test history from disk");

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
                Some(port) => port.serve(move || !needs_restart()).await,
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
    // Somebody may be logging in, which is written down. But a disk that does not answer
    // holds up nothing.
    rt.shutdown_timeout(LAST_WORK);
    Ok(ended?)
}

/// How long the daemon waits for what still has to be written at its end.
const LAST_WORK: Duration = Duration::from_secs(5);

/// Whether nothing else helps. If the daemon hangs, it cannot say so. A restart is of no use
/// against anything else, such as agents that cannot be reached, or a disk that does not
/// answer.
fn needs_restart(api: &dyn ServerTls, leader: &dyn ClientTls) -> bool {
    api.needs_restart() || leader.needs_restart()
}

#[cfg(test)]
mod tests {
    use netanvil_certs::testing::Machine;
    use netanvil_serve::Kind;

    use super::*;

    #[test]
    fn a_leader_needs_a_restart_if_nobody_looks_at_its_certificates_any_more() {
        let machine = Machine::new();
        let api = || machine.server(Kind::Server);
        let leader = || machine.client(Kind::Leader, Kind::Agent);
        let ((good_api, bad_api), (good_leader, bad_leader)) =
            ((api(), api()), (leader(), leader()));
        assert!(!needs_restart(&*bad_api, &*bad_leader));
        // There is no such time, so whoever asks for it panics.
        machine.wait(Duration::MAX);
        std::thread::scope(|threads| {
            let looks = [
                threads.spawn(|| bad_api.refresh()),
                threads.spawn(|| bad_leader.refresh()),
            ];
            for look in looks {
                look.join().unwrap_err();
            }
        });
        assert!(!needs_restart(&*good_api, &*good_leader));
        assert!(needs_restart(&*bad_api, &*good_leader));
        assert!(needs_restart(&*good_api, &*bad_leader));
    }
}
