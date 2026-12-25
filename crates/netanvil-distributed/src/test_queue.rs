//! Sequential test queue for the leader daemon.
//!
//! Maintains a queue of tests, executes them one at a time via
//! `DistributedCoordinator`, and stores results to the `ResultStore`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use netanvil_proto::cluster::TestRef;
use netanvil_proto::log::Log;
use netanvil_serve::{timestamp, Caller, Credentials, Permission, Refused, Who};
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
use crate::result_store::{in_excess, ResultStore, StoredTestEntry, StoredTestResult};
use crate::signal::HttpSignalPoller;
use crate::test_info::{plugin_sha256, TestId, TestInfo, TestStatus};

/// Shared state for the test queue, accessible from the HTTP server
/// and the scheduler.
///
/// Whatever changes a test needs to know the [`Caller`] who wants that, and checks
/// what they may do. A route only checks what somebody needs at least.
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
    /// `config` without secrets, which is stored. Without it, the test is not.
    to_store: Option<TestConfig>,
    number: u64,
}

impl QueueEntry {
    fn stored(&self, result: Option<StoredTestResult>) -> Option<StoredTestEntry> {
        Some(StoredTestEntry {
            info: self.info.clone(),
            config: self.to_store.clone()?,
            result,
            number: self.number,
        })
    }
}

/// What is left of a test that is only in memory.
struct Finished {
    info: TestInfo,
    config: Option<TestConfig>,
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
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotSent {
    #[error("the test is not running")]
    NotRunning,
    #[error("the test is ending and sends no more requests")]
    Ending,
    /// Not for this client.
    #[error("{}", .0.error)]
    NotAllowed(Refused),
}

impl From<Refused> for NotSent {
    fn from(refused: Refused) -> Self {
        Self::NotAllowed(refused)
    }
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
    /// Not from this client.
    #[error("{}", .0.error)]
    NotAllowed(Refused),
}

impl From<Refused> for EnqueueError {
    fn from(refused: Refused) -> Self {
        Self::NotAllowed(refused)
    }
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
                match checked(entry.config.clone(), &policy) {
                    Ok(config) => {
                        tracing::info!(test_id = %info.id, "the test is still queued");
                        pending.push_back(QueueEntry {
                            info,
                            config,
                            to_store: Some(entry.config),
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
            entry.info.completed_at = Some(timestamp(SystemTime::now()));
            entry.info.error = Some(error);
            entry.info.not_stored = save_final(&mut store, &entry).err().map(|e| e.why);
            if entry.info.not_stored.is_some() {
                unstored.push(Finished {
                    info: entry.info,
                    config: Some(entry.config),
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

    /// The state of all tests. If a request has panicked while it held this, all others
    /// go on: its mistake can only have damaged the test that it was about, and no
    /// client must be able to stop those of everybody else.
    fn lock(&self) -> MutexGuard<'_, QueueInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Enqueue a test that somebody has submitted, and to whom it then belongs. Fails
    /// without queueing anything when they may not do that, or when the test is not
    /// valid or cannot be stored.
    pub fn enqueue(&self, config: TestConfig, by: &Caller) -> Result<TestId, EnqueueError> {
        by.require(Permission::SubmitTest)?;
        if config.plugin.is_some() {
            by.require(Permission::SubmitPlugin)?;
        }
        let config = checked(config, &self.policy).map_err(EnqueueError::Invalid)?;
        // From here on, only the configuration in memory has them.
        let mut to_store = config.clone();
        to_store.withhold_secrets();
        self.enqueue_inner(config, Some((to_store, by)))
    }

    /// Enqueue a test of the user of this process, which is not stored and belongs to
    /// nobody but this process. Fails without queueing anything when it is not valid.
    pub fn enqueue_own(&self, config: TestConfig) -> Result<TestId, EnqueueError> {
        config
            .validate()
            .map_err(|e| EnqueueError::Invalid(e.to_string()))?;
        self.enqueue_inner(config, None)
    }

    fn enqueue_inner(
        &self,
        config: TestConfig,
        submitted: Option<(TestConfig, &Caller)>,
    ) -> Result<TestId, EnqueueError> {
        let mut inner = self.lock();
        let id = std::iter::repeat_with(TestId::generate)
            .find(|id| inner.info(id).is_none())
            .expect("endless");
        let (to_store, by) = submitted.unzip();
        let entry = QueueEntry {
            info: TestInfo {
                submitted_by: by.map(|by| by.who().clone()),
                plugin_sha256: to_store.as_ref().and_then(plugin_sha256),
                ..TestInfo::queued(id.clone(), config.summary())
            },
            config,
            to_store,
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
        self.lock().list()
    }

    /// Get info for a specific test.
    pub fn get_info(&self, id: &TestId) -> Option<TestInfo> {
        self.lock().info(id).cloned()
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
        let inner = self.lock();
        match inner.unstored(id) {
            Some(test) => Some(StoredTestEntry {
                info: test.info.clone(),
                config: test.config.clone()?,
                result: test.result.clone(),
                number: test.number,
            }),
            None => inner.store.load_entry(id),
        }
    }

    /// Get the result of a finished test.
    pub fn get_result(&self, id: &TestId) -> Option<StoredTestResult> {
        let inner = self.lock();
        match inner.unstored(id) {
            Some(test) => test.result.clone(),
            None => inner.store.load_entry(id)?.result,
        }
    }

    /// Get live progress for the currently running test.
    pub fn get_progress(&self, id: &TestId) -> Option<DistributedProgressUpdate> {
        let inner = self.lock();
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

    /// Pass a change to the running test, for somebody who may control it.
    fn change(
        &self,
        id: &TestId,
        by: &Caller,
        command: LeaderCommand,
        what: &str,
    ) -> Result<(), NotSent> {
        let mut inner = self.lock();
        inner.check_control(id, by)?;
        inner.send(id, command)?.changed(by.who(), what);
        Ok(())
    }

    /// Send a hold command to the currently running test.
    pub fn send_hold(&self, id: &TestId, rps: f64, by: &Caller) -> Result<(), NotSent> {
        let command = LeaderCommand::Hold(HoldCommand::Hold(rps));
        self.change(id, by, command, &format!("hold at {rps} requests/s"))
    }

    /// Send a release command to the currently running test.
    pub fn send_release(&self, id: &TestId, by: &Caller) -> Result<(), NotSent> {
        let command = LeaderCommand::Hold(HoldCommand::Release);
        self.change(id, by, command, "release")
    }

    /// Push an external signal to the currently running test, whosever that is.
    pub fn send_signal(
        &self,
        id: &TestId,
        name: String,
        value: f64,
        by: &Caller,
    ) -> Result<(), NotSent> {
        by.require(Permission::PushSignal)?;
        let command = LeaderCommand::Signal {
            name: name.clone(),
            value,
        };
        let mut inner = self.lock();
        inner.send(id, command)?.got_signal(by.who(), &name);
        Ok(())
    }

    /// Send a controller parameter update and wait for the response.
    pub async fn send_controller_update(
        &self,
        id: &TestId,
        action: String,
        params: serde_json::Value,
        by: &Caller,
    ) -> Result<Result<serde_json::Value, String>, NotSent> {
        self.lock().check_control(id, by)?;
        let what = format!("controller: {action} {params}");
        let command = |reply| LeaderCommand::UpdateController {
            action,
            params,
            reply,
        };
        let answer = self.request(id, command).await?;
        if answer.is_ok() {
            let mut inner = self.lock();
            if let Some(test) = inner.running_mut(id) {
                test.entry.info.changed(by.who(), &what);
            }
        }
        Ok(answer)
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
        self.lock().send(id, command(reply))?;
        // The coordinator answers at once, unless the test has just ended.
        answer.recv_async().await.map_err(|_| NotSent::Ending)
    }

    /// Cancel a queued or running test, for somebody who may control it. One whose load
    /// has ended by itself is not cancelled by the first call, as the client could not
    /// know that. The second call ends the wait for requests in flight.
    pub fn cancel(&self, id: &TestId, by: &Caller) -> Result<CancelResult, Refused> {
        self.end(id, None, by)
    }

    /// The same for somebody who knows whether the test still sends requests: `now`
    /// says whether to wait for those in flight. Calling it again changes nothing.
    pub fn stop(&self, id: &TestId, now: bool, by: &Caller) -> Result<CancelResult, Refused> {
        self.end(id, Some(now), by)
    }

    fn end(&self, id: &TestId, now: Option<bool>, by: &Caller) -> Result<CancelResult, Refused> {
        let mut inner = self.lock();
        inner.check_control(id, by)?;
        Ok(inner.cancel(id, now, Some(by.who())))
    }

    /// Cancel a test of this process, from [`enqueue_own`](Self::enqueue_own).
    pub fn cancel_own(&self, id: &TestId) -> CancelResult {
        self.end_own(id, None)
    }

    /// The same as [`stop`](Self::stop) for such a test.
    pub fn stop_own(&self, id: &TestId, now: bool) -> CancelResult {
        self.end_own(id, Some(now))
    }

    fn end_own(&self, id: &TestId, now: Option<bool>) -> CancelResult {
        let mut inner = self.lock();
        match inner.is_own(id) {
            true => inner.cancel(id, now, None),
            false => CancelResult::NotFound,
        }
    }

    /// Hold the rate of a running test of this process, or release it.
    pub fn hold_own(&self, id: &TestId, command: HoldCommand) -> Result<(), NotSent> {
        let mut inner = self.lock();
        match inner.is_own(id) {
            true => inner.send(id, LeaderCommand::Hold(command)).map(|_| ()),
            false => Err(NotSent::NotRunning),
        }
    }

    /// Let the scheduler end: the running test is cancelled, unless it only waits
    /// for its last requests, and those in the queue remain for the next leader.
    pub fn shut_down(&self) {
        let mut inner = self.lock();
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
        let leader_id = self.lock().store.leader_id().to_string();
        loop {
            let next = {
                let inner = self.lock();
                if inner.closing {
                    return;
                }
                let next = inner.pending.front();
                next.map(|e| (e.info.id.clone(), e.config.clone(), e.to_store.is_some()))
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
        let mut inner = self.lock();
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
        coordinator.set_unwanted(self.lock().store.unwanted().to_vec());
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
            let mut inner = self.lock();
            if inner.closing {
                return;
            }
            let Some(mut entry) = inner.take_first(&id) else {
                // Cancelled just now.
                return;
            };
            entry.info.status = TestStatus::Running;
            entry.info.started_at = Some(timestamp(SystemTime::now()));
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
        let mut inner = self.lock();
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
        if status == TestStatus::Completed {
            // Whoever wanted to stop it was too late.
            running.entry.info.stopped_by = None;
        }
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
    /// How many finished tests are kept that could not be stored.
    const UNSTORED: usize = 100;

    /// Take this test from the queue if it is the first one.
    fn take_first(&mut self, id: &TestId) -> Option<QueueEntry> {
        let is_first = self.pending.front().is_some_and(|e| e.info.id == *id);
        is_first.then(|| self.pending.pop_front())?
    }

    fn running(&self, id: &TestId) -> Option<&RunningTest> {
        self.running.as_ref().filter(|r| r.entry.info.id == *id)
    }

    fn running_mut(&mut self, id: &TestId) -> Option<&mut RunningTest> {
        self.running.as_mut().filter(|r| r.entry.info.id == *id)
    }

    /// Whether that is a test of this process, which is not over.
    fn is_own(&self, id: &TestId) -> bool {
        let waiting = self.pending.iter();
        let mut open = waiting.chain(self.running.iter().map(|r| &r.entry));
        open.any(|e| e.info.id == *id && e.to_store.is_none())
    }

    /// Whether somebody may control this test, if there is one.
    fn check_control(&self, id: &TestId, by: &Caller) -> Result<(), Refused> {
        let Some(info) = self.info(id) else {
            return Ok(());
        };
        by.require(info.needs(by.who())).map_err(|refused| {
            let whose = match &info.submitted_by {
                Some(who) => format!("{} has submitted this test", who.name),
                None => "this test belongs to nobody".into(),
            };
            Refused::new(refused.status, format!("{whose}: {}", refused.error))
        })
    }

    /// Pass something to the running test.
    fn send(&mut self, id: &TestId, command: LeaderCommand) -> Result<&mut TestInfo, NotSent> {
        let test = self.running_mut(id).ok_or(NotSent::NotRunning)?;
        if test.is_ending.load(Ordering::Relaxed) {
            return Err(NotSent::Ending);
        }
        let sent = test.commands.send(command);
        sent.map_err(|_| NotSent::Ending)?;
        Ok(&mut test.entry.info)
    }

    /// See [`TestQueue::cancel`] and, if `now` is given, [`TestQueue::stop`].
    fn cancel(&mut self, id: &TestId, now: Option<bool>, by: Option<&Who>) -> CancelResult {
        let position = self.pending.iter().position(|e| e.info.id == *id);
        if let Some(mut entry) = position.and_then(|p| self.pending.remove(p)) {
            entry.info.stopped_by = by.cloned();
            return match self.finish(entry, TestStatus::Cancelled, None, None) {
                Err(e) if e.can_run_again => CancelResult::NotForGood(e.why),
                _ => CancelResult::Cancelled,
            };
        }
        let running = self.running.as_mut();
        if let Some(running) = running.filter(|test| test.entry.info.id == *id) {
            let is_second = std::mem::replace(&mut running.was_cancelled, true);
            let now = now.unwrap_or(is_second);
            if now && !self.store.unwanted().contains(&id.0) {
                let mut ids = self.store.unwanted().to_vec();
                ids.push(id.0.clone());
                self.store.set_unwanted(ids);
            }
            let was_ending = running.is_ending.swap(true, Ordering::Relaxed);
            let _ = running.commands.send(match now {
                true => LeaderCommand::CancelNow,
                false => LeaderCommand::Cancel,
            });
            if was_ending && !now {
                return CancelResult::OnlyWaiting;
            }
            let stopped_by = &mut running.entry.info.stopped_by;
            *stopped_by = stopped_by.take().or(by.cloned());
            return CancelResult::Stopping;
        }
        match self.info(id) {
            Some(info) => CancelResult::AlreadyDone(info.status),
            None => CancelResult::NotFound,
        }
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

    fn info(&self, id: &TestId) -> Option<&TestInfo> {
        // As in `list`, the state in memory comes first.
        let running = self.running.iter().map(|r| &r.entry.info);
        let mut in_memory = running
            .chain(self.pending.iter().map(|e| &e.info))
            .chain(self.unstored.iter().map(|t| &t.info));
        in_memory
            .find(|i| i.id == *id)
            .or_else(|| self.store.info(id))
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
        info.completed_at = Some(timestamp(SystemTime::now()));
        info.error = error;
        let stored = match entry.stored(result.clone()) {
            Some(stored) => match save_final(&mut self.store, &stored) {
                Ok(()) => return Ok(()),
                Err(e) => Err(e),
            },
            None => Ok(()),
        };
        entry.info.not_stored = stored.as_ref().err().map(|e| e.why.clone());
        self.unstored.push(Finished {
            info: entry.info,
            config: entry.to_store,
            result,
            number: entry.number,
        });
        let old = in_excess(self.unstored.iter().map(|t| &t.info), Self::UNSTORED);
        self.unstored.retain(|t| !old.contains(&t.info.id));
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

fn checked(mut config: TestConfig, policy: &SubmissionPolicy) -> Result<TestConfig, String> {
    if config.lacks_secrets() {
        return Err(
            "the password or private key of this test was not stored; submit the test again".into(),
        );
    }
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

impl CancelResult {
    /// Whether the test ends earlier than it would have ended.
    pub fn cuts_off(&self) -> bool {
        match self {
            Self::Cancelled | Self::NotForGood(_) | Self::Stopping => true,
            Self::OnlyWaiting | Self::AlreadyDone(_) | Self::NotFound => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use netanvil_certs::testing::machine;
    use netanvil_serve::{Kind, Port};

    use super::*;
    use crate::result_store::tests::distributed;

    fn config() -> TestConfig {
        TestConfig {
            targets: vec!["http://127.0.0.1:1/".into()],
            ..Default::default()
        }
    }

    #[test]
    fn a_mistake_in_one_request_does_not_stop_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let of_request = queue.clone();
        let request = std::thread::spawn(move || {
            let _state = of_request.lock();
            panic!("a mistake");
        });
        request.join().unwrap_err();
        let id = queue.enqueue_own(config()).unwrap();
        assert_eq!(queue.cancel_own(&id), CancelResult::Cancelled);
    }

    /// A queue with a test that is running. Its load may be over already.
    fn with_running(is_ending: bool) -> (TestQueue, TestId) {
        let dir = tempfile::tempdir().unwrap();
        // It is a test of this process, so nothing of it is stored.
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let id = queue.enqueue_own(config()).unwrap();
        let mut inner = queue.lock();
        inner.running = Some(RunningTest {
            entry: inner.take_first(&id).unwrap(),
            progress: Arc::default(),
            commands: flume::unbounded().0,
            is_ending: Arc::new(is_ending.into()),
            was_cancelled: false,
        });
        drop(inner);
        (queue, id)
    }

    fn operator(name: &str) -> Caller {
        machine().caller(Port::LeaderServer, Kind::Operator, name)
    }

    /// Nothing can be stored, for example because the disk is full.
    #[test]
    fn nobody_pushes_out_the_unstored_results_of_others() {
        let dir = tempfile::tempdir().unwrap();
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let test = serde_json::json!({
            "targets": ["http://127.0.0.1:1/"],
            "duration": "1s",
            "rate": { "type": "Static", "rps": 1.0 },
        });
        let submit = |by: &Caller| {
            let test = serde_json::from_value(test.clone()).unwrap();
            queue.enqueue(test, by).unwrap()
        };
        let olga = operator("olga");
        let of_olga = submit(&olga);
        let ann = machine().caller(Port::LeaderServer, Kind::Submitter, "ann");
        let of_ann: Vec<_> = (0..=QueueInner::UNSTORED).map(|_| submit(&ann)).collect();
        std::fs::remove_dir_all(dir.path()).unwrap();
        for (id, by) in [(&of_olga, &olga)]
            .into_iter()
            .chain(of_ann.iter().map(|id| (id, &ann)))
        {
            assert_eq!(queue.cancel(id, by), Ok(CancelResult::Cancelled));
        }
        let is_there = |id| queue.get_info(id).is_some();
        assert!(is_there(&of_olga));
        let left: Vec<_> = of_ann.iter().map(is_there).collect();
        let expected = (0..=QueueInner::UNSTORED).map(|i| i > 1);
        assert_eq!(left, expected.collect::<Vec<_>>());
    }

    /// Somebody may want to stop a test at the moment when it ends by itself.
    #[test]
    fn whoever_is_too_late_has_not_stopped_a_test() {
        for (cancelled, status) in [
            (false, TestStatus::Completed),
            (true, TestStatus::Cancelled),
        ] {
            let (queue, id) = with_running(false);
            let cancel = queue.cancel(&id, &operator("olga"));
            assert_eq!(cancel, Ok(CancelResult::Stopping));
            queue.record_outcome(Ok(DistributedTestResult {
                cancelled,
                ..distributed()
            }));
            let info = queue.get_info(&id).unwrap();
            assert_eq!(info.status, status);
            assert_eq!(info.stopped_by.is_some(), cancelled);
            let again = queue.cancel(&id, &operator("olga")).unwrap();
            assert_eq!(again, CancelResult::AlreadyDone(status));
            assert!(!again.cuts_off());
        }
    }

    /// The first one after the end of the load has not stopped anything, but the second
    /// one has ended the wait for the last requests.
    #[test]
    fn whoever_ends_the_wait_has_stopped_a_test() {
        let [ann, bob] = ["ann", "bob"].map(operator);
        let (queue, id) = with_running(true);
        for (by, result, stopped_by) in [
            (&ann, CancelResult::OnlyWaiting, None),
            (&bob, CancelResult::Stopping, Some(&bob)),
            (&ann, CancelResult::Stopping, Some(&bob)),
        ] {
            assert_eq!(result.cuts_off(), stopped_by.is_some());
            assert_eq!(queue.cancel(&id, by), Ok(result));
            let info = queue.get_info(&id).unwrap();
            assert_eq!(info.stopped_by.as_ref(), stopped_by.map(Caller::who));
        }
    }
}
