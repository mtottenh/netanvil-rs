use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context};

use netanvil_distributed::{
    CancelResult, LeaderMetricsState, LeaderServer, QueueConfig, ResultStore, TestQueue, TestStatus,
};
use netanvil_proto::live::About;
use netanvil_proto::log::Log;
use netanvil_serve::{Access, Credentials, Port};
use netanvil_types::{TestConfig, TestSpec};

use crate::access::{self, Certificates, ClusterFiles};
use crate::commands::signals::Signals;
use crate::dashboard::remote::{self, Here};
use crate::dashboard::View;
use crate::output::{self, Failure, OutputArgs, Progress};

/// Signals that end a leader at once, with and without the view.
const ENDS: [i32; 2] = [libc::SIGHUP, libc::SIGQUIT];
/// How often to look for something new.
const POLL: Duration = Duration::from_millis(250);

pub fn run(
    workers: Vec<String>,
    spec: TestSpec,
    output: OutputArgs,
    certs: Option<PathBuf>,
    files: ClusterFiles,
    metrics_port: Option<u16>,
    // Only for the dashboard, which is wanted if this is there.
    log: Option<Arc<Log>>,
) -> Result<ExitCode, Failure> {
    let summary = spec.summary();
    let Checked {
        config,
        credentials,
        metrics,
    } = check(spec, certs, files, metrics_port)?;

    tracing::info!(
        agents = workers.len(),
        version = crate::VERSION,
        "starting distributed test: {summary}"
    );

    // Before the test, so that it does not run unobserved.
    let metrics = metrics
        .map(|(port, access)| super::listen_for_metrics(Port::Test, port, access))
        .transpose()?;

    // --- Run through the same TestQueue/scheduler path as daemon mode ---

    let leader_metrics = LeaderMetricsState::new();

    // Single tokio runtime for scheduler + optional metrics + progress polling.
    // Agents end the test if they do not hear from here for too long.
    let _responsive = netanvil_core::priority::stay_responsive();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to create tokio runtime")?;
    // From here on, signals cannot leave the directory behind.
    let mut signals = rt.block_on(async { Signals::new() })?;

    // Temporary result store (one-shot mode doesn't persist to disk).
    let tmp_dir = tempfile::tempdir().context("failed to create temp dir for results")?;
    let store = ResultStore::open(tmp_dir.path(), 1).context("failed to open temp result store")?;

    let mut queue = TestQueue::new(store);
    if let Some(log) = &log {
        queue = queue.for_watchers(log.clone());
    }
    let about = About::new(&config, None, true);
    let test_id = queue
        .enqueue_config(config, summary)
        .map_err(anyhow::Error::from)?;

    let scheduler_queue = queue.clone();
    let queue_config = QueueConfig {
        workers,
        credentials,
        // The test has its own.
        external_metrics: None,
        agents: Arc::new(Mutex::new(Vec::new())),
        leader_metrics: leader_metrics.clone(),
    };

    let (cancelled_queue, cancelled_id) = (queue.clone(), test_id.clone());

    // Clone for use after the async block.
    let result_queue = queue.clone();
    let result_test_id = test_id.clone();

    let shown = log.and_then(|log| remote::show(about, &ENDS, log));
    let (view, teller) = shown.unzip();
    let view = RefCell::new(view);
    let is_covered = || view.borrow().as_ref().is_some_and(View::is_open);

    let was_interrupted = Cell::new(false);
    let interrupted_once = &was_interrupted;
    let abandoned = rt.block_on(async {
        let scheduler = scheduler_queue.run_scheduler(queue_config);
        tokio::pin!(scheduler);

        // Optional Prometheus metrics server.
        let metrics_future = async {
            if let Some(service) = metrics {
                let served = LeaderServer::new(leader_metrics).serve(service).await;
                tracing::warn!(?served, "metrics are no longer available");
            }
            std::future::pending::<()>().await;
        };
        tokio::pin!(metrics_future);

        // Progress polling loop.
        let mut shown = Progress::new();
        let progress_poll = async {
            loop {
                tokio::time::sleep(POLL).await;

                let info = queue.get_info(&test_id);
                let status = info.as_ref().map(|i| i.status);

                if let Some(progress) = queue.get_progress(&test_id).filter(|_| !is_covered()) {
                    let line = format!(
                        "  [{:.1}s] {:.0} RPS target | {} requests | {} errors | {} nodes",
                        progress.elapsed.as_secs_f64(),
                        progress.target_rps,
                        progress.counts.requests,
                        progress.counts.errors,
                        progress.active_nodes,
                    );
                    shown.show(progress.elapsed, line);
                }

                if status.is_some_and(|s| s.is_final()) {
                    break;
                }
            }
        };

        let watched = async {
            let leader = Here {
                queue: queue.clone(),
                id: test_id.clone(),
            };
            match teller {
                Some(teller) => teller.serve(&leader, POLL).await,
                None => std::future::pending().await,
            }
        };

        // The test then ends like any other, with a result. With the view, Ctrl-C is not
        // among these signals.
        let interrupted = async {
            signals.next().await;
            // Whoever sends one may not wait for long before the next, which nobody can
            // handle.
            drop(view.take());
            match cancelled_queue.cancel_own(&cancelled_id) {
                CancelResult::OnlyWaiting => tracing::warn!(
                    "the test is over, waiting for its last requests; to leave at once without a \
                     result, interrupt this again"
                ),
                _ => {
                    interrupted_once.set(true);
                    tracing::warn!(
                        "stopping the agents; to leave at once, interrupt this again: the agents \
                         then stop when they notice that this leader is gone"
                    );
                }
            }
            signals.next().await;
        };

        // Run all concurrently; progress_poll completes when test finishes.
        let abandoned = tokio::select! {
            _ = &mut scheduler => false,
            _ = &mut metrics_future => false,
            _ = progress_poll => false,
            _ = watched => true,
            _ = interrupted => true,
        };
        let has_line = !is_covered();
        drop(view.take());
        if has_line {
            shown.end();
        }
        abandoned
    });
    let info = result_queue.get_info(&result_test_id);
    let result = result_queue.get_result(&result_test_id);
    if let Err(e) = tmp_dir.close() {
        tracing::warn!("cannot remove temporary files: {e}");
    }
    signals.stop();
    if abandoned {
        return Err(anyhow!("interrupted; the agents may still be busy for a while").into());
    }

    let info = info.context("the test is not known any more")?;
    let error = info.error.map(|e| anyhow!("the test failed: {e}"));
    let error = match error {
        // Whoever stopped the test needs to know what else went wrong.
        Some(error) if was_interrupted.get() => {
            Some(anyhow!("the test was stopped by a signal; {error}"))
        }
        None if info.status == TestStatus::Cancelled => Some(match was_interrupted.get() {
            true => anyhow!("the test was stopped by a signal"),
            false => anyhow!("the test was stopped before its end"),
        }),
        error => error,
    };
    let error = match error {
        Some(error) if info.invalid => return Err(Failure::usage(error)),
        error => error,
    };
    // A test that lost an agent has a result, too.
    let Some(result) = result else {
        let error = error.unwrap_or_else(|| anyhow!("the test ended without a result"));
        return Err(error.into());
    };
    let verdict = result
        .verdict
        .clone()
        .context("the result was not judged")?;
    output::finish(&result, &verdict, error, output.format)
}

/// A test that can be handed to the agents.
pub(crate) struct Checked {
    pub config: TestConfig,
    /// Of the leader.
    pub credentials: Credentials,
    /// Where to offer metrics, if anybody wants them.
    pub metrics: Option<(u16, Access)>,
}

/// What can be checked before any agent is contacted.
pub(crate) fn check(
    spec: TestSpec,
    certs: Option<PathBuf>,
    files: ClusterFiles,
    metrics_port: Option<u16>,
) -> Result<Checked, Failure> {
    let config = spec.into_config().map_err(Failure::usage)?;
    config.validate().map_err(Failure::usage)?;
    super::check_signals(&config, false).map_err(Failure::usage)?;

    let certificates = || {
        access::refuse_tokens(&[access::AGENT_TOKEN, access::METRICS_TOKEN])?;
        let certificates = Certificates::new(certs)?;
        let credentials = certificates.leader(files)?;
        let metrics = match metrics_port {
            Some(port) => {
                let what = "the metrics of the leader (--metrics-port)";
                Some((port, certificates.of_a_test(what)?))
            }
            None => None,
        };
        anyhow::Ok((credentials, metrics))
    };
    let (credentials, metrics) = certificates().map_err(Failure::usage)?;
    Ok(Checked {
        config,
        credentials,
        metrics,
    })
}
