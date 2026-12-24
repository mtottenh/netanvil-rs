//! Sequential test queue for the leader daemon.
//!
//! Maintains a queue of test specs, executes them one at a time via
//! `DistributedCoordinator`, and stores results to the `ResultStore`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use netanvil_proto::cluster::TestRef;
use netanvil_proto::log::Log;
use netanvil_serve::Credentials;
use netanvil_types::{
    ControllerView, HoldCommand, MetricsSource, NetAnvilError, SubmissionPolicy, TestConfig,
};

use crate::client::HttpNodeClient;
use crate::coordinator::{
    AgentStatus, DistributedCoordinator, DistributedProgressUpdate, DistributedTestResult,
    LeaderCommand, NodeStatus,
};
use crate::leader_server::LeaderMetricsState;
use crate::live::{Live, News, Question};
use crate::result_store::{ResultStore, StoredTestEntry, StoredTestResult};
use crate::signal::HttpSignalPoller;
use crate::test_info::{format_timestamp, TestId, TestInfo, TestSpec, TestStatus};

/// Shared state for the test queue, accessible from the HTTP server
/// and the scheduler.
#[derive(Clone)]
pub struct TestQueue {
    inner: Arc<Mutex<QueueInner>>,
    /// Tells the scheduler that there is something to do.
    changed: Arc<tokio::sync::Notify>,
    policy: Arc<SubmissionPolicy>,
    /// For those who watch a test.
    live: Option<Live>,
}

struct QueueInner {
    /// Tests waiting to run.
    pending: VecDeque<QueueEntry>,
    /// Currently running test (at most one).
    running: Option<RunningTest>,
    /// Finished tests that are not in the store, or not in their latest state.
    unstored: Vec<Finished>,
    store: ResultStore,
    next_number: u64,
    /// No more tests are started.
    closing: bool,
}

/// A test that is not finished.
struct QueueEntry {
    info: TestInfo,
    config: TestConfig,
    /// What is stored, without secrets. Tests without a spec are not stored.
    spec: Option<TestSpec>,
    number: u64,
}

impl QueueEntry {
    fn stored(&self, result: Option<StoredTestResult>) -> Option<StoredTestEntry> {
        Some(StoredTestEntry {
            info: self.info.clone(),
            spec: self.spec.clone()?,
            result,
            number: self.number,
        })
    }
}

/// What is left of a test that is only in memory.
struct Finished {
    info: TestInfo,
    spec: Option<TestSpec>,
    result: Option<StoredTestResult>,
    number: u64,
}

struct RunningTest {
    entry: QueueEntry,
    /// Live progress from the coordinator.
    progress: Arc<Mutex<Option<DistributedProgressUpdate>>>,
    commands: flume::Sender<LeaderCommand>,
    /// It generates no more load, or was cancelled. Changes come too late.
    is_ending: Arc<AtomicBool>,
    /// A client has cancelled it, before the end of its load or after.
    was_cancelled: bool,
}

/// Why a command was not passed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NotSent {
    #[error("the test is not running")]
    NotRunning,
    #[error("the test is ending and sends no more requests")]
    Ending,
}

/// Configuration for the test queue scheduler.
pub struct QueueConfig {
    /// Agent addresses for the distributed coordinator.
    pub workers: Vec<String>,
    /// For connections to the agents, with certificates on both sides.
    pub credentials: Credentials,
    /// External metrics for tests that do not have their own.
    pub external_metrics: Option<MetricsSource>,
    /// Shared agent list, updated while tests run.
    pub agents: Arc<Mutex<Vec<AgentStatus>>>,
    /// Leader Prometheus metrics state (updated by progress callback).
    pub leader_metrics: LeaderMetricsState,
}

/// Why a test was not queued.
#[derive(Debug, thiserror::Error)]
pub enum EnqueueError {
    #[error("{0}")]
    Invalid(String),
    #[error("cannot store the test: {0}")]
    Storage(#[from] std::io::Error),
}

/// How a test ended.
type Outcome = Result<DistributedTestResult, NetAnvilError>;

impl TestQueue {
    /// Create a new test queue backed by the given result store. Continues with
    /// the tests that were queued when the leader last ended.
    pub fn new(store: ResultStore) -> Self {
        Self::with_policy(store, SubmissionPolicy::for_leader(None, true))
    }

    /// Same, but `policy` decides which tests are accepted by
    /// [`enqueue`](Self::enqueue).
    pub fn with_policy(mut store: ResultStore, policy: SubmissionPolicy) -> Self {
        let (mut pending, mut unstored) = (VecDeque::new(), Vec::new());
        for info in store.list().into_iter().filter(|i| !i.status.is_final()) {
            let Some(mut entry) = store.load_entry(&info.id) else {
                continue;
            };
            let error = if entry.info.status == TestStatus::Queued {
                match checked_config(entry.spec.clone(), &policy) {
                    Ok(config) => {
                        tracing::info!(test_id = %info.id, "the test is still queued");
                        pending.push_back(QueueEntry {
                            info,
                            config,
                            spec: Some(entry.spec),
                            number: entry.number,
                        });
                        continue;
                    }
                    Err(e) => e,
                }
            } else {
                "the leader ended while the test was running, or could not store its result".into()
            };
            tracing::warn!(test_id = %info.id, "the test has failed: {error}");
            entry.info.status = TestStatus::Failed;
            entry.info.completed_at = Some(format_timestamp(SystemTime::now()));
            entry.info.error = Some(error);
            entry.info.not_stored = save_final(&mut store, &entry).err().map(|e| e.why);
            if entry.info.not_stored.is_some() {
                unstored.push(Finished {
                    info: entry.info,
                    spec: Some(entry.spec),
                    result: None,
                    number: entry.number,
                });
            }
        }
        let queue = Self {
            inner: Arc::new(Mutex::new(QueueInner {
                pending,
                running: None,
                unstored,
                next_number: store.next_number(),
                closing: false,
                store,
            })),
            changed: Arc::default(),
            policy: Arc::new(policy),
            live: None,
        };
        queue.changed.notify_one();
        queue
    }

    /// Let somebody [`look`](Self::look) at the running test. `log` is what this process
    /// says.
    pub fn for_watchers(mut self, log: Arc<Log>) -> Self {
        self.live = Some(Live::new(log));
        self
    }

    /// Enqueue a test from a `TestSpec` (API path). Fails without queueing
    /// anything when the spec is not a valid test or cannot be stored.
    pub fn enqueue(&self, mut spec: TestSpec) -> Result<TestId, EnqueueError> {
        let config = checked_config(spec.clone(), &self.policy).map_err(EnqueueError::Invalid)?;
        // From here on, only the configuration in memory has them.
        spec.withhold_secrets();
        let summary = spec.summary();
        self.enqueue_inner(config, Some(spec), summary)
    }

    /// Enqueue a test from a pre-built `TestConfig` (one-shot CLI path).
    /// Fails without queueing anything when the configuration is not valid.
    pub fn enqueue_config(
        &self,
        config: TestConfig,
        summary: String,
    ) -> Result<TestId, EnqueueError> {
        config
            .validate()
            .map_err(|e| EnqueueError::Invalid(e.to_string()))?;
        self.enqueue_inner(config, None, summary)
    }

    fn enqueue_inner(
        &self,
        config: TestConfig,
        spec: Option<TestSpec>,
        config_summary: String,
    ) -> Result<TestId, EnqueueError> {
        let mut inner = self.inner.lock().unwrap();
        let id = std::iter::repeat_with(TestId::generate)
            .find(|id| inner.info(id).is_none())
            .expect("endless");
        let entry = QueueEntry {
            info: TestInfo {
                id: id.clone(),
                status: TestStatus::Queued,
                created_at: format_timestamp(SystemTime::now()),
                started_at: None,
                completed_at: None,
                config_summary,
                error: None,
                invalid: false,
                not_stored: None,
            },
            config,
            spec,
            number: inner.next_number,
        };
        // First, so that a test which the client knows of is never forgotten.
        if let Some(stored) = entry.stored(None) {
            inner.store.save(&stored)?;
        }
        inner.next_number += 1;
        inner.pending.push_back(entry);
        self.changed.notify_one();
        Ok(id)
    }

    /// List all tests (finished, running, queued).
    pub fn list(&self) -> Vec<TestInfo> {
        self.inner.lock().unwrap().list()
    }

    /// Get info for a specific test.
    pub fn get_info(&self, id: &TestId) -> Option<TestInfo> {
        self.inner.lock().unwrap().info(id)
    }

    /// Get a finished test, whether it could be stored or not. `None` as long as
    /// it has not finished.
    pub fn get_finished(&self, id: &TestId) -> Option<(TestInfo, Option<StoredTestResult>)> {
        let info = self.get_info(id).filter(|i| i.status.is_final())?;
        Some((info, self.get_result(id)))
    }

    /// Get everything that is stored about a test, or would be if that had not
    /// failed.
    pub fn get_entry(&self, id: &TestId) -> Option<StoredTestEntry> {
        let inner = self.inner.lock().unwrap();
        match inner.unstored(id) {
            Some(test) => Some(StoredTestEntry {
                info: test.info.clone(),
                spec: test.spec.clone()?,
                result: test.result.clone(),
                number: test.number,
            }),
            None => inner.store.load_entry(id),
        }
    }

    /// Get the result of a finished test.
    pub fn get_result(&self, id: &TestId) -> Option<StoredTestResult> {
        let inner = self.inner.lock().unwrap();
        match inner.unstored(id) {
            Some(test) => test.result.clone(),
            None => inner.store.load_entry(id)?.result,
        }
    }

    /// Get live progress for the currently running test.
    pub fn get_progress(&self, id: &TestId) -> Option<DistributedProgressUpdate> {
        let inner = self.inner.lock().unwrap();
        let progress = inner.running(id)?.progress.lock().unwrap().clone();
        progress
    }

    /// What is new about a test for somebody who watches it, and how it is. `None` if
    /// there is no such test.
    pub fn look(&self, id: &TestId, question: &Question) -> Option<(TestInfo, News)> {
        // Before the news, so that those about a test that is over are the last ones.
        let info = self.get_info(id)?;
        let news = self.live.as_ref().map(|live| live.look(id, question));
        Some((info, news.unwrap_or_default()))
    }

    fn send(&self, id: &TestId, command: LeaderCommand) -> Result<(), NotSent> {
        let inner = self.inner.lock().unwrap();
        let test = inner.running(id).ok_or(NotSent::NotRunning)?;
        if test.is_ending.load(Ordering::Relaxed) {
            return Err(NotSent::Ending);
        }
        test.commands.send(command).map_err(|_| NotSent::Ending)
    }

    /// Send a hold command to the currently running test.
    pub fn send_hold(&self, id: &TestId, rps: f64) -> Result<(), NotSent> {
        self.send(id, LeaderCommand::Hold(HoldCommand::Hold(rps)))
    }

    /// Send a release command to the currently running test.
    pub fn send_release(&self, id: &TestId) -> Result<(), NotSent> {
        self.send(id, LeaderCommand::Hold(HoldCommand::Release))
    }

    /// Push an external signal to the currently running test.
    pub fn send_signal(&self, id: &TestId, name: String, value: f64) -> Result<(), NotSent> {
        self.send(id, LeaderCommand::Signal { name, value })
    }

    /// Send a controller parameter update and wait for the response.
    pub async fn send_controller_update(
        &self,
        id: &TestId,
        action: String,
        params: serde_json::Value,
    ) -> Result<Result<serde_json::Value, String>, NotSent> {
        self.request(id, |reply| LeaderCommand::UpdateController {
            action,
            params,
            reply,
        })
        .await
    }

    /// Request controller introspection info.
    pub async fn get_controller_info(
        &self,
        id: &TestId,
    ) -> Result<Result<ControllerView, String>, NotSent> {
        self.request(id, |reply| LeaderCommand::DescribeController { reply })
            .await
    }

    async fn request<T>(
        &self,
        id: &TestId,
        command: impl FnOnce(flume::Sender<Result<T, String>>) -> LeaderCommand,
    ) -> Result<Result<T, String>, NotSent> {
        let (reply, answer) = flume::bounded(1);
        self.send(id, command(reply))?;
        // The coordinator answers at once, unless the test has just ended.
        answer.recv_async().await.map_err(|_| NotSent::Ending)
    }

    /// Cancel a queued or running test. One whose load has ended by itself is not
    /// cancelled by the first call, as the client could not know that. The second
    /// call ends the wait for requests in flight.
    pub fn cancel(&self, id: &TestId) -> CancelResult {
        self.end(id, None)
    }

    /// The same for somebody who knows whether the test still sends requests: `now`
    /// says whether to wait for those in flight. Calling it again changes nothing.
    pub fn stop(&self, id: &TestId, now: bool) -> CancelResult {
        self.end(id, Some(now))
    }

    fn end(&self, id: &TestId, now: Option<bool>) -> CancelResult {
        let inner = &mut *self.inner.lock().unwrap();
        let position = inner.pending.iter().position(|e| e.info.id == *id);
        if let Some(entry) = position.and_then(|p| inner.pending.remove(p)) {
            return match inner.finish(entry, TestStatus::Cancelled, None, None) {
                Err(e) if e.can_run_again => CancelResult::NotForGood(e.why),
                _ => CancelResult::Cancelled,
            };
        }
        let running = inner.running.as_mut();
        if let Some(running) = running.filter(|test| test.entry.info.id == *id) {
            let is_second = std::mem::replace(&mut running.was_cancelled, true);
            let now = now.unwrap_or(is_second);
            if now && !inner.store.unwanted().contains(&id.0) {
                let mut ids = inner.store.unwanted().to_vec();
                ids.push(id.0.clone());
                inner.store.set_unwanted(ids);
            }
            let was_ending = running.is_ending.swap(true, Ordering::Relaxed);
            let _ = running.commands.send(match now {
                true => LeaderCommand::CancelNow,
                false => LeaderCommand::Cancel,
            });
            return match was_ending && !now {
                true => CancelResult::OnlyWaiting,
                false => CancelResult::Stopping,
            };
        }
        match inner.info(id) {
            Some(info) => CancelResult::AlreadyDone(info.status),
            None => CancelResult::NotFound,
        }
    }

    /// Let the scheduler end: the running test is cancelled, unless it only waits
    /// for its last requests, and those in the queue remain for the next leader.
    pub fn shut_down(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.closing = true;
        if let Some(running) = &inner.running {
            let _ = running.commands.send(LeaderCommand::Cancel);
        }
        self.changed.notify_one();
    }

    /// Run the scheduler loop. Processes queued tests one at a time, on the same
    /// runtime as the API server. Returns after [`shut_down`](Self::shut_down),
    /// when no test is running and the last one is stored.
    pub async fn run_scheduler(&self, config: QueueConfig) {
        // The same after a restart, so that agents which are still busy with a
        // test of this leader can be freed.
        let leader_id = self.inner.lock().unwrap().store.leader_id().to_string();
        loop {
            let next = {
                let inner = self.inner.lock().unwrap();
                if inner.closing {
                    return;
                }
                let next = inner.pending.front();
                next.map(|e| (e.info.id.clone(), e.config.clone(), e.spec.is_some()))
            };
            match next {
                Some((id, mut test, submitted)) => {
                    let artifacts = match submitted {
                        true => self.policy.create_artifacts(&mut test).map(Some),
                        false => Ok(None),
                    };
                    match artifacts {
                        Ok(_artifacts) => {
                            let run = self.run_test(id, submitted, test, &config, &leader_id);
                            run.await
                        }
                        Err(e) => self.fail_first(&id, e.to_string()),
                    }
                }
                None => self.changed.notified().await,
            }
        }
    }

    /// The first test in the queue cannot be run.
    fn fail_first(&self, id: &TestId, error: String) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner.take_first(id) {
            let _ = inner.finish(entry, TestStatus::Failed, None, Some(error));
        }
    }

    /// Run the first test in the queue.
    async fn run_test(
        &self,
        id: TestId,
        submitted: bool,
        own: TestConfig,
        config: &QueueConfig,
        leader_id: &str,
    ) {
        tracing::info!(test_id = %id, "starting queued test");
        let mut coordinator = match HttpNodeClient::new(config.credentials.clone()) {
            Ok(client) => {
                let test = TestRef {
                    test_id: id.0.clone(),
                    leader_id: leader_id.into(),
                };
                let workers = config.workers.clone();
                DistributedCoordinator::new(client, workers, own.clone(), test)
            }
            Err(e) => return self.fail_first(&id, e),
        };
        if let Some(live) = &self.live {
            coordinator.set_live(live.clone());
        }
        let metrics = own.external_metrics.clone();
        let metrics = metrics.or(config.external_metrics.clone());
        if let Some(source) = metrics {
            coordinator.set_signal_source(HttpSignalPoller::new(source).into_source());
        }
        coordinator.set_agents(config.agents.clone());
        coordinator.set_unwanted(self.inner.lock().unwrap().store.unwanted().to_vec());
        let progress = Arc::new(Mutex::new(None));
        let (latest, leader_metrics) = (progress.clone(), config.leader_metrics.clone());
        coordinator.on_progress(move |update| {
            *latest.lock().unwrap() = Some(update.clone());
            leader_metrics.update(update);
        });
        let is_ending = Arc::new(AtomicBool::new(false));
        let ended = is_ending.clone();
        coordinator.on_load_ended(move || ended.store(true, Ordering::Relaxed));

        {
            // In one step, so that everybody always finds the test in one state.
            let mut inner = self.inner.lock().unwrap();
            if inner.closing {
                return;
            }
            let Some(mut entry) = inner.take_first(&id) else {
                // Cancelled just now.
                return;
            };
            entry.info.status = TestStatus::Running;
            entry.info.started_at = Some(format_timestamp(SystemTime::now()));
            // Before anything happens: after a crash, this test must not be
            // mistaken for one that can still be run.
            if let Some(Err(e)) = entry.stored(None).map(|s| inner.store.save(&s)) {
                let error = format!("not started, as that could not be stored: {e}");
                let _ = inner.finish(entry, TestStatus::Failed, None, Some(error));
                return;
            }
            inner.running = Some(RunningTest {
                entry,
                progress,
                commands: coordinator.commands(),
                is_ending,
                was_cancelled: false,
            });
        }
        if let Some(live) = &self.live {
            live.begin(&id, submitted, &own);
        }
        let outcome = coordinator.run().await;
        config.leader_metrics.test_ended();
        if let Some(live) = &self.live {
            live.end(outcome.as_ref().map_or(&[], |result| &result.nodes));
        }
        self.record_outcome(outcome);
    }

    /// Record how the running test ended.
    fn record_outcome(&self, outcome: Outcome) {
        let mut inner = self.inner.lock().unwrap();
        let Some(mut running) = inner.running.take() else {
            return;
        };
        if let Ok(result) = &outcome {
            let unwanted = still_unwanted(inner.store.unwanted(), &running.entry.info.id, result);
            inner.store.set_unwanted(unwanted);
        }
        let criteria = &running.entry.config.criteria;
        let (status, result, error) = match outcome {
            Ok(r) => {
                let status = match &r.error {
                    _ if r.cancelled => TestStatus::Cancelled,
                    Some(_) => TestStatus::Failed,
                    None => TestStatus::Completed,
                };
                (
                    status,
                    Some(StoredTestResult::from_distributed(&r, criteria)),
                    r.error,
                )
            }
            Err(e) => {
                running.entry.info.invalid = matches!(e, NetAnvilError::Config(_));
                let why = match e {
                    // Those of the agents say so already.
                    NetAnvilError::Config(why) => why,
                    e => e.to_string(),
                };
                (TestStatus::Failed, None, Some(why))
            }
        };
        let error = match error {
            Some(error) if inner.closing => Some(format!("the leader was ended; {error}")),
            None if inner.closing && status == TestStatus::Cancelled => {
                Some("the leader was ended".into())
            }
            error => error,
        };
        let _ = inner.finish(running.entry, status, result, error);
    }
}

/// The unwanted tests with which an agent can still be busy after this one.
fn still_unwanted(
    unwanted: &[String],
    latest: &TestId,
    result: &DistributedTestResult,
) -> Vec<String> {
    // It has then ended the earlier ones on every agent.
    let has_begun = !result.cancelled || result.counts.requests > 0;
    let has_lost = result.nodes.iter().any(|n| n.status == NodeStatus::Lost);
    let is_left = |id: &&String| match **id == latest.0 {
        true => has_lost,
        false => !has_begun,
    };
    unwanted.iter().filter(is_left).cloned().collect()
}

impl QueueInner {
    /// Take this test from the queue if it is the first one.
    fn take_first(&mut self, id: &TestId) -> Option<QueueEntry> {
        let is_first = self.pending.front().is_some_and(|e| e.info.id == *id);
        is_first.then(|| self.pending.pop_front())?
    }

    fn running(&self, id: &TestId) -> Option<&RunningTest> {
        self.running.as_ref().filter(|r| r.entry.info.id == *id)
    }

    fn unstored(&self, id: &TestId) -> Option<&Finished> {
        self.unstored.iter().find(|t| t.info.id == *id)
    }

    fn list(&self) -> Vec<TestInfo> {
        // The state in memory is newer than the stored one.
        let running = self.running.iter().map(|r| &r.entry.info);
        let mut tests: Vec<TestInfo> = running
            .chain(self.pending.iter().map(|e| &e.info))
            .chain(self.unstored.iter().map(|t| &t.info))
            .cloned()
            .collect();
        let mut all = self.store.list();
        for test in &mut all {
            if let Some(pos) = tests.iter().position(|t| t.id == test.id) {
                *test = tests.remove(pos);
            }
        }
        all.append(&mut tests);
        all
    }

    fn info(&self, id: &TestId) -> Option<TestInfo> {
        self.list().into_iter().find(|i| i.id == *id)
    }

    /// The test is over, whether that could be stored or not. What could not be
    /// stored is known until the leader ends.
    fn finish(
        &mut self,
        mut entry: QueueEntry,
        status: TestStatus,
        result: Option<StoredTestResult>,
        error: Option<String>,
    ) -> Result<(), NotStored> {
        let info = &mut entry.info;
        match (&error, &result) {
            (Some(error), _) => tracing::error!(test_id = %info.id, %status, "test ended: {error}"),
            (None, Some(r)) => tracing::info!(
                test_id = %info.id,
                %status,
                total_requests = r.total_requests,
                total_errors = r.total_errors,
                "test ended"
            ),
            (None, None) => tracing::info!(test_id = %info.id, %status, "test ended"),
        }
        info.status = status;
        info.completed_at = Some(format_timestamp(SystemTime::now()));
        info.error = error;
        let stored = match entry.stored(result.clone()) {
            Some(stored) => match save_final(&mut self.store, &stored) {
                Ok(()) => return Ok(()),
                Err(e) => Err(e),
            },
            None => Ok(()),
        };
        entry.info.not_stored = stored.as_ref().err().map(|e| e.why.clone());
        const KEPT: usize = 100;
        if self.unstored.len() >= KEPT {
            self.unstored.remove(0);
        }
        self.unstored.push(Finished {
            info: entry.info,
            spec: entry.spec,
            result,
            number: entry.number,
        });
        stored
    }
}

/// The final state of a test could not be stored.
struct NotStored {
    why: String,
    /// The disk still says that the test is queued.
    can_run_again: bool,
}

/// Store a finished test. If that fails, for example because the disk is full,
/// it is at least made sure that the next leader does not run the test again.
/// Removing a file needs no space.
fn save_final(store: &mut ResultStore, entry: &StoredTestEntry) -> Result<(), NotStored> {
    let id = &entry.info.id;
    let Err(e) = store.save(entry) else {
        return Ok(());
    };
    let (why, can_run_again) = match store.forget_queued(id) {
        Ok(()) => (e.to_string(), false),
        Err(also) => (
            format!(
                "{e}; the leader will run this test when it is started again, as its file \
                 cannot be removed: {also}"
            ),
            true,
        ),
    };
    tracing::error!(test_id = %id, "cannot store how the test ended: {why}");
    Err(NotStored { why, can_run_again })
}

fn checked_config(mut spec: TestSpec, policy: &SubmissionPolicy) -> Result<TestConfig, String> {
    if spec.lacks_secrets() {
        return Err(
            "the password or private key of this test was not stored; submit the test again".into(),
        );
    }
    let config = spec.into_config().map_err(|e| e.to_string())?;
    config.validate().map_err(|e| e.to_string())?;
    policy.check(&config).map_err(|e| e.to_string())?;
    Ok(config)
}

/// Result of attempting to cancel a test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelResult {
    /// Test was queued and has been removed.
    Cancelled,
    /// Same, but only until the leader is started again, for this reason.
    NotForGood(String),
    /// Test is running; stop signal sent (will complete shortly).
    Stopping,
    /// The test generates no more load and only waits for its last requests. It
    /// ends as if nobody had tried to cancel it, unless that is repeated.
    OnlyWaiting,
    /// Test has already ended, like this.
    AlreadyDone(TestStatus),
    /// No test with this ID.
    NotFound,
}
