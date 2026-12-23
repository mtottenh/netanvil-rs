use std::cell::Cell;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context};

use netanvil_distributed::{
    LeaderMetricsState, LeaderServer, QueueConfig, ResultStore, TestQueue, TestStatus,
};
use netanvil_serve::Token;
use netanvil_types::{TestConfig, TestSpec, TlsConfig};
use tokio::signal::unix::{signal, Signal, SignalKind};

use crate::access::{AgentCredentials, MetricsAccess};
use crate::output::{self, Failure, OutputArgs, Progress};

pub fn run(
    workers: Vec<String>,
    spec: TestSpec,
    output: OutputArgs,
    agents: AgentCredentials,
    allow_unencrypted_target_key: bool,
    metrics_port: Option<u16>,
    metrics_access: MetricsAccess,
) -> Result<ExitCode, Failure> {
    let summary = spec.summary();
    let Checked {
        config,
        tls,
        token,
        metrics_token,
    } = check(
        spec,
        &workers,
        agents,
        allow_unencrypted_target_key,
        metrics_port,
        metrics_access,
    )?;
    let is_open = tls.is_none() && token.is_none();

    tracing::info!(
        agents = workers.len(),
        version = crate::VERSION,
        "starting distributed test: {summary}"
    );

    // Before the test, so that it does not run unobserved.
    let metrics = metrics_port
        .map(|port| MetricsAccess::listen(port, metrics_token))
        .transpose()?;

    // --- Run through the same TestQueue/scheduler path as daemon mode ---

    let leader_metrics = LeaderMetricsState::new();

    // Single tokio runtime for scheduler + optional metrics + progress polling.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to create tokio runtime")?;
    // From here on, signals cannot leave the directory behind.
    let mut signals = rt.block_on(async { Signals::new() })?;

    // Temporary result store (one-shot mode doesn't persist to disk).
    let tmp_dir = tempfile::tempdir().context("failed to create temp dir for results")?;
    let store = ResultStore::open(tmp_dir.path(), 1).context("failed to open temp result store")?;

    let queue = TestQueue::new(store);
    let test_id = queue
        .enqueue_config(config, summary)
        .map_err(anyhow::Error::from)?;

    let scheduler_queue = queue.clone();
    let queue_config = QueueConfig {
        workers,
        tls,
        token,
        allow_unencrypted_target_key,
        // The test has its own.
        external_metrics_url: None,
        external_metrics_field: None,
        agents: Arc::new(Mutex::new(Vec::new())),
        leader_metrics: leader_metrics.clone(),
    };

    let (cancelled_queue, cancelled_id) = (queue.clone(), test_id.clone());

    // Clone for use after the async block.
    let result_queue = queue.clone();
    let result_test_id = test_id.clone();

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
                tokio::time::sleep(Duration::from_millis(250)).await;

                let info = queue.get_info(&test_id);
                let status = info.as_ref().map(|i| i.status);

                if let Some(progress) = queue.get_progress(&test_id) {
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

        // The test then ends like any other, with a result.
        let interrupted = async {
            signals.next().await;
            interrupted_once.set(true);
            tracing::warn!(
                "stopping the agents; to leave at once, interrupt this again: the agents then \
                 stop when they notice that this leader is gone"
            );
            cancelled_queue.cancel(&cancelled_id);
            signals.next().await;
        };

        // Run all concurrently; progress_poll completes when test finishes.
        let abandoned = tokio::select! {
            _ = &mut scheduler => false,
            _ = &mut metrics_future => false,
            _ = progress_poll => false,
            _ = interrupted => true,
        };
        shown.end();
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
    let error = info.error.map(|error| explain(&error, is_open));
    let error = match error {
        // Whoever stopped the test needs to know what else went wrong.
        Some(error) if was_interrupted.get() => {
            Some(anyhow!("the test was stopped by a signal; {error}"))
        }
        None if info.status == TestStatus::Cancelled => {
            Some(anyhow!("the test was stopped by a signal"))
        }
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
    pub tls: Option<TlsConfig>,
    pub token: Option<Token>,
    pub metrics_token: Option<Token>,
}

/// What can be checked before any agent is contacted.
pub(crate) fn check(
    spec: TestSpec,
    workers: &[String],
    agents: AgentCredentials,
    allow_unencrypted_target_key: bool,
    metrics_port: Option<u16>,
    metrics_access: MetricsAccess,
) -> Result<Checked, Failure> {
    let config = spec.into_config().map_err(Failure::usage)?;
    config.validate().map_err(Failure::usage)?;
    super::check_signals(&config, false).map_err(Failure::usage)?;

    metrics_access
        .check_used(metrics_port)
        .map_err(Failure::usage)?;
    let metrics_token = metrics_access.load().map_err(Failure::usage)?;
    let (tls, token) = agents
        .load(workers, metrics_token.as_ref())
        .map_err(Failure::usage)?;
    if !allow_unencrypted_target_key {
        netanvil_distributed::check_secrets(&config, tls.is_some()).map_err(|e| {
            Failure::usage(anyhow!(
                "{e}, where anyone on the network can read it. Encrypt the connections to the \
                 agents with --tls-ca, --tls-cert and --tls-key, or accept the risk with \
                 --allow-unencrypted-target-key"
            ))
        })?;
    }
    Ok(Checked {
        config,
        tls,
        token,
        metrics_token,
    })
}

/// What asks this program to end: Ctrl-C and `kill`.
struct Signals([Signal; 2]);

impl Signals {
    fn new() -> anyhow::Result<Self> {
        let of = |kind| signal(kind).context("cannot wait for signals");
        Ok(Self([
            of(SignalKind::interrupt())?,
            of(SignalKind::terminate())?,
        ]))
    }

    async fn next(&mut self) {
        let [interrupt, terminate] = &mut self.0;
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
    }

    /// Lets signals end this program again. Tokio keeps its handlers for good,
    /// so without this, nobody could interrupt a write that blocks.
    fn stop(self) {
        for signal in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: the default action runs no code of this program. Tokio
            // does not need its handler, as nothing waits for signals any more.
            unsafe { libc::signal(signal, libc::SIG_DFL) };
        }
    }
}

/// `is_open` is whether the agents were contacted without any credentials.
fn explain(error: &str, is_open: bool) -> anyhow::Error {
    if is_open && error.to_lowercase().contains("connection refused") {
        return anyhow!(
            "the test failed: {error}\n\
             Agents that were started without a token or certificates only accept leaders on \
             the same machine. Start them with --agent-token-file, and this leader as well."
        );
    }
    anyhow!("the test failed: {error}")
}
