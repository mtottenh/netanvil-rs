//! Sequential test queue for the leader daemon.
//!
//! Maintains a queue of tests, executes them one at a time via
//! `DistributedCoordinator`, and stores results to the `ResultStore`.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use axum::http::StatusCode;
use netanvil_proto::cluster::{LastUse, TestRef};
use netanvil_proto::log::Log;
use netanvil_proto::{LiveView, ResultDocument};
use netanvil_serve::{
    shortened, timestamp, Caller, ClientTls, JsonSize, Permission, Refused, Who, MAX_BODY_BYTES,
    MAX_VALUES,
};
use netanvil_types::text::printable;
use netanvil_types::{
    ControllerView, HoldCommand, MetricsSource, NetAnvilError, SignalName, SignalStore,
    SubmissionPolicy, TestConfig,
};
use tokio::sync::oneshot::Receiver;

use crate::agents::{look_after, Memory, LOOK_AGAIN};
use crate::client::{HttpNodeClient, NodeClient};
use crate::coordinator::{
    longest, DistributedCoordinator, DistributedTestResult, LeaderCommand, NodeStatus,
};
use crate::leader_server::LeaderMetricsState;
use crate::live::{Live, News, Question};
use crate::result_store::{entry_json, in_excess, Files, ResultStore, StoredTestEntry};
use crate::signal::HttpSignalPoller;
use crate::test_info::{plugin_sha256, TestId, TestInfo, TestStatus};
use crate::tests_by_id::TestsById;

/// Shared state for the test queue, accessible from the HTTP server
/// and the scheduler.
///
/// Whatever changes a test needs to know the [`Caller`] who wants that, and checks
/// what they may do. A route only checks what somebody needs at least.
///
/// Nobody has to wait long for the state of the tests: files are read and written without
/// holding it, as those of large tests take a while. So whoever calls a method that does
/// that waits itself. In a service, that must not be the thread that answers others:
/// [`enqueue`](Self::enqueue), [`store_new`](Self::store_new), [`cancel`](Self::cancel),
/// [`get_entry`](Self::get_entry), [`get_result`](Self::get_result) and
/// [`get_finished`](Self::get_finished).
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
    pending: TestsById<Turn, QueueEntry>,
    /// Tests that are about to wait as well, once they are stored. Nobody hears of them
    /// before, but no other one can have the same ID.
    arriving: HashMap<TestId, Option<Arriving>>,
    /// Currently running test (at most one).
    running: Option<RunningTest>,
    /// Finished tests that are not in the store, or not in their latest state.
    unstored: Vec<Finished>,
    store: ResultStore,
    next_number: u64,
    /// No more tests are started.
    closing: bool,
}

/// When a test runs: first those that have waited since before the leader was started, in
/// their order, and then all others by their number.
type Turn = (u64, usize);

/// Whose test is being stored, and how much memory it takes.
struct Arriving {
    of: Who,
    memory: u64,
}

/// An ID that no other test gets while this is there.
struct Reserved {
    queue: TestQueue,
    id: TestId,
}

impl Drop for Reserved {
    fn drop(&mut self) {
        self.queue.lock().arriving.remove(&self.id);
    }
}

/// A test that is not finished.
#[derive(Clone)]
struct QueueEntry {
    info: TestInfo,
    /// Shared, because to copy a large one takes long and the queue is locked then.
    config: Arc<TestConfig>,
    /// How large it is on the disk. `None` for a test that is not stored.
    bytes: Option<u64>,
    /// About how much memory it takes. 0 for a test that is not stored.
    memory: u64,
    number: u64,
}

impl QueueEntry {
    /// What has to be in its file. That is no place for secrets. This can take long.
    fn to_store(&self, result: Option<ResultDocument>) -> StoredTestEntry {
        let mut config = TestConfig::clone(&self.config);
        config.withhold_secrets();
        StoredTestEntry {
            info: self.info.clone(),
            config,
            result,
            number: self.number,
            ended: None,
        }
    }
}

/// A test that is stored, but not accepted yet. It does not run, and nobody else sees it. If
/// this is dropped, it is forgotten, which takes a while if it is large.
pub struct StoredTest {
    /// Until it is in the queue.
    entry: Option<QueueEntry>,
    files: Files,
    /// Goes after the file.
    reserved: Reserved,
}

impl StoredTest {
    /// Let it run after those that were stored before it.
    pub fn enqueue(mut self) -> Result<TestId, EnqueueError> {
        // First, so that a test which the client knows of is never forgotten.
        self.files.accept(&self.reserved.id)?;
        let entry = self.entry.take().expect("only this takes it");
        let queue = &self.reserved.queue;
        let mut inner = queue.lock();
        inner
            .store
            .has_written_new(entry.info.clone(), entry.number);
        Ok(queue.push(&mut inner, entry))
    }
}

impl Drop for StoredTest {
    fn drop(&mut self) {
        if self.entry.is_none() {
            return;
        }
        let id = &self.reserved.id;
        if let Err(e) = self.files.take_back(id) {
            tracing::error!(
                test_id = %id,
                "a test was not accepted, but its file cannot be removed. If that is still there \
                 when the leader is started again, the test can run: {e}"
            );
        }
    }
}

/// What is left of a test that is only in memory.
struct Finished {
    info: TestInfo,
    /// `None` if it is large, or not known to be missing on the disk.
    config: Option<TestConfig>,
    result: Option<ResultDocument>,
    number: u64,
    /// See [`QueueEntry::bytes`].
    bytes: Option<u64>,
}

struct RunningTest {
    entry: QueueEntry,
    /// Live progress from the coordinator.
    progress: Arc<Mutex<Option<LiveView>>>,
    commands: flume::Sender<LeaderCommand>,
    /// What its coordinator knows of them, or will know when it gets the commands.
    signals: SignalStore,
    /// It generates no more load, or was cancelled. Changes come too late.
    is_ending: Arc<AtomicBool>,
    /// A client has cancelled it, before the end of its load or after.
    was_cancelled: bool,
    /// Its rate is held, or will be when it gets the commands.
    is_held: bool,
}

/// Why a command was not passed on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotSent {
    #[error("the test is not running")]
    NotRunning,
    #[error("the test is ending and sends no more requests")]
    Ending,
    /// Not for this client, or not now.
    #[error("{}", .0.error)]
    Refused(Refused),
}

impl From<Refused> for NotSent {
    fn from(refused: Refused) -> Self {
        Self::Refused(refused)
    }
}

/// How much earlier or later an agent can seem to have been used than it was, by two
/// clocks.
const CLOCK_ERROR: Duration = Duration::from_secs(60);

/// Configuration for the test queue scheduler.
pub struct QueueConfig {
    /// Agent addresses for the distributed coordinator.
    pub workers: Vec<String>,
    /// The certificate of this leader, and the agents that it believes.
    pub tls: Arc<dyn ClientTls>,
    /// External metrics for tests that do not have their own.
    pub external_metrics: Option<MetricsSource>,
    /// What others can see of the agents and of the running test.
    pub leader_metrics: LeaderMetricsState,
}

/// Why a test was not queued.
#[derive(Debug, thiserror::Error)]
pub enum EnqueueError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    TooLarge(String),
    #[error("{0}")]
    TooMuch(String),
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

impl From<EnqueueError> for Refused {
    fn from(e: EnqueueError) -> Self {
        let status = match e {
            EnqueueError::NotAllowed(refused) => return refused,
            EnqueueError::Invalid(e) => return Self::invalid(format!("invalid test: {e}")),
            EnqueueError::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            EnqueueError::TooMuch(_) => StatusCode::TOO_MANY_REQUESTS,
            EnqueueError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self::new(status, e.to_string())
    }
}

/// So much more than the test is in a request to an agent, at most.
const MORE_BYTES: usize = 4096;
const MORE_VALUES: usize = 100;

/// Whether agents can run a test of this size. It is not the one that was submitted, as all
/// defaults are there. Otherwise, this would only be known when it is its turn.
fn check_size(test: &JsonSize, targets: usize) -> Result<(), String> {
    if targets > TestQueue::MAX_TARGETS {
        return Err(format!(
            "agents would not get ready for this test in time: it has {targets} targets, and no \
             more than {} are possible",
            TestQueue::MAX_TARGETS
        ));
    }

    let of_what = [
        ("bytes", test.bytes, MAX_BODY_BYTES - MORE_BYTES),
        ("values", test.values(), MAX_VALUES - MORE_VALUES),
    ];
    let too_many = of_what.into_iter().find(|(_, there, most)| there > most);
    too_many.map_or(Ok(()), |(what, there, most)| {
        Err(format!(
            "agents would refuse this test: with all defaults, it has {there} {what}, and no more \
             than {most} are possible"
        ))
    })
}

/// About how much memory a test takes that has this size as JSON.
fn memory(test: &JsonSize) -> u64 {
    // For a list of short texts, which takes the most.
    const OF_A_VALUE: usize = 60;
    (test.bytes + OF_A_VALUE * test.values()) as u64
}

/// How a test ended.
type Outcome = Result<DistributedTestResult, NetAnvilError>;

impl TestQueue {
    /// How much memory the waiting tests of one person can take together. One test can
    /// always wait. The documentation gives this, and is tested with it.
    pub const MAX_WAITING_MEMORY: u64 = 128 * 1024 * 1024;

    /// How many targets a test can have. An agent looks at each of them before it is ready,
    /// for which there is a limit. With so many, it has several times as long as it needs.
    pub const MAX_TARGETS: usize = 500_000;

    /// How many of them there can be. Those that have waited since before the leader was
    /// started stay in any case.
    pub const MAX_WAITING_TESTS: usize = 1000;

    /// Create a new test queue backed by the given result store. Continues with
    /// the tests that were queued when the leader last ended.
    pub fn new(store: ResultStore) -> Self {
        Self::with_policy(store, SubmissionPolicy::for_leader(None, true))
    }

    /// Same, but `policy` decides which tests are accepted by
    /// [`enqueue`](Self::enqueue).
    pub fn with_policy(mut store: ResultStore, policy: SubmissionPolicy) -> Self {
        let (mut pending, mut unstored) = (TestsById::new(), Vec::new());
        let open = store.list().into_iter().filter(|i| !i.status.is_final());
        for (place, info) in open.enumerate() {
            let Some(mut entry) = store.load_entry(&info.id) else {
                continue;
            };
            let error = if entry.info.status == TestStatus::Queued {
                match can_still_run(entry.config.clone(), &policy) {
                    Ok((config, size)) => {
                        tracing::info!(test_id = %info.id, "the test is still queued");
                        let id = info.id.clone();
                        let entry = QueueEntry {
                            config: config.into(),
                            memory: memory(&size),
                            bytes: Some(store.files().size(&id)),
                            info,
                            number: entry.number,
                        };
                        pending.insert(id, (0, place), entry);
                        continue;
                    }
                    Err(e) => e,
                }
            } else {
                "the leader ended while the test was running, or could not store its result".into()
            };
            tracing::warn!(test_id = %info.id, "the test has failed: {}", printable(&error));
            entry.info.status = TestStatus::Failed;
            entry.info.completed_at = Some(timestamp(SystemTime::now()));
            entry.info.error = Some(error);
            entry.info.not_stored = save_final(&mut store, &mut entry).err().map(|e| e.why);
            if entry.info.not_stored.is_some() {
                unstored.push(Finished {
                    bytes: Some(store.files().size(&entry.info.id)),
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
                arriving: HashMap::new(),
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
        self.store_new(config, by)?.enqueue()
    }

    /// The first half of that, for whoever has something else to do before the test may run.
    pub fn store_new(&self, config: TestConfig, by: &Caller) -> Result<StoredTest, EnqueueError> {
        by.require(Permission::SubmitTest)?;
        if config.plugin.is_some() {
            by.require(Permission::SubmitPlugin)?;
        }
        let config = checked(config, &self.policy).map_err(EnqueueError::Invalid)?;
        let size = JsonSize::of(&config).map_err(std::io::Error::from)?;
        check_size(&size, config.targets.len()).map_err(EnqueueError::TooLarge)?;
        let (mut entry, reserved) = self.new_entry(config);
        entry.info.submitted_by = Some(by.who().clone());
        entry.info.plugin_sha256 = plugin_sha256(&entry.config);
        let stored = entry.to_store(None);
        let json = entry_json(&stored)?;
        entry.bytes = Some(json.len() as u64);
        entry.memory = memory(&size);
        let files = {
            let mut inner = self.lock();
            inner.check_room(by.who(), entry.memory)?;
            // Until it is in the queue, others must not take the same room.
            let of = by.who().clone();
            let id = reserved.id.clone();
            let memory = entry.memory;
            inner.arriving.insert(id, Some(Arriving { of, memory }));
            inner.store.files().clone()
        };
        files.write_new(&stored.info.id, &json)?;
        Ok(StoredTest {
            entry: Some(entry),
            files,
            reserved,
        })
    }

    /// Enqueue a test of the user of this process, which is not stored and belongs to
    /// nobody but this process. Fails without queueing anything when it is not valid.
    pub fn enqueue_own(&self, config: TestConfig) -> Result<TestId, EnqueueError> {
        config
            .validate()
            .map_err(|e| EnqueueError::Invalid(e.to_string()))?;
        let size = JsonSize::of(&config).map_err(std::io::Error::from)?;
        check_size(&size, config.targets.len()).map_err(EnqueueError::TooLarge)?;
        let (entry, _reserved) = self.new_entry(config);
        let mut inner = self.lock();
        Ok(self.push(&mut inner, entry))
    }

    /// A test with an ID and a number that no other one has.
    fn new_entry(&self, config: TestConfig) -> (QueueEntry, Reserved) {
        self.new_entry_with(config, TestId::generate)
    }

    fn new_entry_with(
        &self,
        config: TestConfig,
        generate: impl FnMut() -> TestId,
    ) -> (QueueEntry, Reserved) {
        let summary = config.summary();
        let mut inner = self.lock();
        let id = std::iter::repeat_with(generate)
            .find(|id| !inner.is_taken(id))
            .expect("endless");
        inner.arriving.insert(id.clone(), None);
        let number = inner.next_number;
        inner.next_number += 1;
        drop(inner);
        let entry = QueueEntry {
            info: TestInfo::queued(id.clone(), summary),
            config: config.into(),
            bytes: None,
            memory: 0,
            number,
        };
        let queue = self.clone();
        (entry, Reserved { queue, id })
    }

    fn push(&self, inner: &mut QueueInner, entry: QueueEntry) -> TestId {
        let id = entry.info.id.clone();
        // One that took longer to store can come later than those after it.
        inner.arriving.remove(&id);
        inner.pending.insert(id.clone(), (entry.number, 0), entry);
        self.changed.notify_one();
        id
    }

    /// How long a test that is not finished can keep the agents busy, once it has started.
    pub(crate) fn longest(&self, id: &TestId) -> Option<Duration> {
        let inner = self.lock();
        Some(longest(&inner.open(id)?.config))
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
    pub fn get_finished(&self, id: &TestId) -> Option<(TestInfo, Option<ResultDocument>)> {
        let info = self.get_info(id).filter(|i| i.status.is_final())?;
        Some((info, self.get_result(id)))
    }

    /// Get everything that is stored about a test, or would be if that had not
    /// failed.
    pub fn get_entry(&self, id: &TestId) -> Option<StoredTestEntry> {
        let inner = self.lock();
        let is_stored = inner.store.info(id).is_some();
        let files = inner.store.files().clone();
        let Some(test) = inner.unstored(id) else {
            drop(inner);
            // An ID comes from a client. Only a known one may become a path.
            return is_stored.then(|| files.read(id))?;
        };
        let (info, config) = (test.info.clone(), test.config.clone());
        let (result, number) = (test.result.clone(), test.number);
        drop(inner);
        let config = match config {
            None if is_stored => files.read(id)?.config,
            config => config?,
        };
        Some(StoredTestEntry {
            info,
            config,
            result,
            number,
            ended: None,
        })
    }

    /// About how much [`list`](Self::list) returns, in bytes.
    pub fn size_of_list(&self) -> u64 {
        // Usual for a test that has not failed.
        const USUAL: usize = 512;
        let inner = self.lock();
        let size = |test: &TestInfo| USUAL + test.error.as_ref().map_or(0, String::len);
        inner.infos().map(|test| size(test) as u64).sum()
    }

    /// How much [`get_entry`](Self::get_entry) has to read, in bytes.
    pub fn size_of_entry(&self, id: &TestId) -> u64 {
        let inner = self.lock();
        let in_memory = inner.unstored(id).and_then(|test| test.bytes).unwrap_or(0);
        let files = inner.store.info(id).map(|_| inner.store.files().clone());
        drop(inner);
        in_memory.max(files.map_or(0, |files| files.size(id)))
    }

    /// Get the result of a finished test.
    pub fn get_result(&self, id: &TestId) -> Option<ResultDocument> {
        let inner = self.lock();
        if let Some(test) = inner.unstored(id) {
            return test.result.clone();
        }
        inner.store.info(id)?;
        let files = inner.store.files().clone();
        drop(inner);
        files.read_result(id)
    }

    /// Get live progress for the currently running test.
    pub fn get_progress(&self, id: &TestId) -> Option<LiveView> {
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

    /// About how large the answer to this question is.
    pub fn bytes_of_news(&self, id: &TestId, question: &Question) -> u64 {
        let live = self.live.as_ref();
        live.map_or(0, |live| live.bytes_of_news(id, question) as u64)
    }

    /// Hold the rate of the running test, for somebody who may control it.
    pub fn send_hold(&self, id: &TestId, rps: f64, by: &Caller) -> Result<(), NotSent> {
        let mut inner = self.lock();
        inner.check_control(id, by)?;
        let test = inner.send(id, LeaderCommand::Hold(HoldCommand::Hold(rps)))?;
        let what = format!("hold at {rps} requests/s");
        test.changed(by.who(), &what);
        Ok(())
    }

    /// The same to end that. Returns whether the rate was held.
    pub fn send_release(&self, id: &TestId, by: &Caller) -> Result<bool, NotSent> {
        let mut inner = self.lock();
        inner.check_control(id, by)?;
        let was_held = inner.running(id).is_some_and(|test| test.is_held);
        let test = inner.send(id, LeaderCommand::Hold(HoldCommand::Release))?;
        if was_held {
            test.changed(by.who(), "release");
        }
        Ok(was_held)
    }

    /// Push an external signal to the currently running test, whosever that is.
    pub fn send_signal(
        &self,
        id: &TestId,
        name: SignalName,
        value: f64,
        by: &Caller,
    ) -> Result<(), NotSent> {
        by.require(Permission::PushSignal)?;
        let at = tokio::time::Instant::now().into_std();
        let mut inner = self.lock();
        if let Some(running) = inner.running_mut(id) {
            let pushed = running.signals.push(name.clone(), value, at);
            pushed.map_err(|e| Refused::new(StatusCode::TOO_MANY_REQUESTS, e.to_string()))?;
        }
        let command = LeaderCommand::Signal {
            name: name.clone(),
            value,
            at,
        };
        inner.send(id, command)?.got_signal(by.who(), name.as_str());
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
        self.end(id, None, by).map(|(result, _)| result)
    }

    /// The same for somebody who knows whether the test still sends requests: `now`
    /// says whether to wait for those in flight. Calling it again changes nothing.
    pub fn stop(&self, id: &TestId, now: bool, by: &Caller) -> Result<CancelResult, Refused> {
        self.end(id, Some(now), by).map(|(result, _)| result)
    }

    /// [`stop`](Self::stop), or [`cancel`](Self::cancel) if there is no `now`. Also returns
    /// whether that has changed anything.
    pub fn end(
        &self,
        id: &TestId,
        now: Option<bool>,
        by: &Caller,
    ) -> Result<(CancelResult, bool), Refused> {
        let (ended, to_store) = {
            let mut inner = self.lock();
            inner.check_control(id, by)?;
            inner.cancel(id, now, Some(by.who()))
        };
        Ok(match self.store(to_store) {
            Err(e) if e.can_run_again => (CancelResult::NotForGood(e.why), true),
            _ => ended,
        })
    }

    /// Store a test that has just [ended](QueueInner::end). Until then, the end is only
    /// known here.
    fn store(&self, to_store: Option<ToStore>) -> Result<(), NotStored> {
        let Some(ToStore {
            files,
            entry,
            result,
            ended,
        }) = to_store
        else {
            return Ok(());
        };
        let bytes = entry.bytes;
        let mut to_write = entry.to_store(result);
        to_write.ended = Some(ended);
        let written = files.write(&to_write);
        let stored = self.lock().has_ended(&to_write, bytes, written);
        // Only now, as others would have to wait until the memory of a large one is free.
        drop(entry);
        stored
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
            // Such a test is not stored.
            true => inner.cancel(id, now, None).0 .0,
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

    /// [Run the tests](Self::run_scheduler) on another thread, which does nothing else.
    /// What is returned ends when that does, with an error if something is wrong.
    pub fn run_on_own_thread(&self, config: QueueConfig) -> std::io::Result<Receiver<()>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (end, ended) = tokio::sync::oneshot::channel();
        let queue = self.clone();
        let run = move || {
            let _responsive = netanvil_core::priority::stay_responsive();
            runtime.block_on(queue.run_scheduler(config));
            let _ = end.send(());
        };
        let thread = std::thread::Builder::new().name("netanvil-tests".into());
        thread.spawn(run)?;
        Ok(ended)
    }

    /// Run the scheduler loop. Processes queued tests one at a time. Returns after
    /// [`shut_down`](Self::shut_down), when no test is running and the last one is stored.
    ///
    /// Agents end a test if they do not hear from this for too long. So a service that
    /// others can submit tests to has [`run_on_own_thread`](Self::run_on_own_thread).
    pub async fn run_scheduler(&self, config: QueueConfig) {
        self.run_scheduler_with(config, |tls| HttpNodeClient::new(tls.clone()))
            .await
    }

    /// The same, but the agents are reached through what `connect` makes of the
    /// certificate of the leader: once for each test, and for each look at the
    /// agents between two tests. For tests whose agents are not on the network.
    pub async fn run_scheduler_with<C: NodeClient + 'static>(
        &self,
        config: QueueConfig,
        connect: impl Fn(&Arc<dyn ClientTls>) -> Result<C, String>,
    ) {
        // The same after a restart, so that agents which are still busy with a
        // test of this leader can be freed.
        let leader_id = self.lock().store.leader_id().to_string();
        let mut next_look = tokio::time::Instant::now();
        loop {
            let next = {
                let inner = self.lock();
                if inner.closing {
                    return;
                }
                let next = inner.pending.first();
                next.map(|e| (e.info.id.clone(), e.config.clone(), e.bytes.is_some()))
            };
            match next {
                Some((id, test, submitted)) => {
                    let mut test = TestConfig::clone(&test);
                    let artifacts = match submitted {
                        true => self.policy.create_artifacts(&mut test).map(Some),
                        false => Ok(None),
                    };
                    match artifacts {
                        Ok(_artifacts) => {
                            let run =
                                self.run_test(id, submitted, test, &connect, &config, &leader_id);
                            run.await
                        }
                        Err(e) => self.fail_first(&id, e.to_string()),
                    }
                    next_look = tokio::time::Instant::now() + LOOK_AGAIN;
                }
                None => tokio::select! {
                    // If a look is not finished then, the test looks at them as well.
                    () = self.changed.notified() => {}
                    () = self.look_after_agents(&config, &connect, &mut next_look) => {}
                },
            }
        }
    }

    /// Keep the agents up to date as long as there is no test for them, and find out who
    /// else uses them. Never returns.
    async fn look_after_agents<C: NodeClient>(
        &self,
        config: &QueueConfig,
        connect: &impl Fn(&Arc<dyn ClientTls>) -> Result<C, String>,
        next: &mut tokio::time::Instant,
    ) {
        let agents = config.leader_metrics.agents();
        loop {
            tokio::time::sleep_until(*next).await;
            *next = tokio::time::Instant::now() + LOOK_AGAIN;
            // Another one each time, as an agent can have been replaced meanwhile.
            match connect(&config.tls) {
                Ok(client) => look_after(agents, &client, &config.workers, self).await,
                Err(e) => tracing::warn!("cannot look at the agents: {e}"),
            }
        }
    }

    /// The first test in the queue cannot be run.
    fn fail_first(&self, id: &TestId, error: String) {
        let to_store = {
            let mut inner = self.lock();
            let entry = inner.take_first(id);
            entry.and_then(|entry| inner.end(entry, TestStatus::Failed, None, Some(error)))
        };
        let _ = self.store(to_store);
    }

    /// Run the first test in the queue.
    async fn run_test<C: NodeClient + 'static>(
        &self,
        id: TestId,
        submitted: bool,
        own: TestConfig,
        connect: &impl Fn(&Arc<dyn ClientTls>) -> Result<C, String>,
        config: &QueueConfig,
        leader_id: &str,
    ) {
        tracing::info!(test_id = %id, "starting queued test");
        let metrics = own.external_metrics.clone();
        let mut coordinator = match connect(&config.tls) {
            Ok(client) => {
                let test = TestRef {
                    test_id: id.0.clone(),
                    leader_id: leader_id.into(),
                };
                let workers = config.workers.clone();
                DistributedCoordinator::new(client, workers, own, test)
            }
            Err(e) => return self.fail_first(&id, e),
        };
        if let Some(live) = &self.live {
            coordinator.set_live(live.clone());
        }
        let metrics = metrics.or(config.external_metrics.clone());
        if let Some(source) = metrics {
            coordinator.set_signal_source(HttpSignalPoller::new(source).into_source());
        }
        coordinator.set_agents(config.leader_metrics.agents().clone());
        coordinator.set_memory(Rc::new(self.clone()));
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

        let (to_store, shown) = {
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
            let files = inner.store.files().clone();
            inner.running = Some(RunningTest {
                entry: entry.clone(),
                progress,
                commands: coordinator.commands(),
                signals: SignalStore::default(),
                is_ending,
                was_cancelled: false,
                is_held: false,
            });
            let shown = entry.config.clone();
            (entry.bytes.map(|_| (entry, files)), shown)
        };
        if let Some((entry, files)) = to_store {
            let entry = entry.to_store(None);
            // Before anything happens: after a crash, this test must not be
            // mistaken for one that can still be run.
            if let Err(e) = files.write(&entry) {
                let error = format!("not started, as that could not be stored: {e}");
                return self.record_outcome(Err(NetAnvilError::Other(error)));
            }
            self.lock().store.has_written(&entry);
        }
        if let Some(live) = &self.live {
            live.begin(&id, submitted, &shown);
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
        let to_store = self.lock().record_outcome(outcome);
        let _ = self.store(to_store);
    }
}

impl Memory for TestQueue {
    fn is_own(&self, addr: &str, said: &LastUse, at: SystemTime) -> Option<bool> {
        let inner = self.lock();
        let uses = inner.store.uses();
        // The addresses of agents can change.
        if uses.values().any(|id| *id == said.id) {
            return Some(true);
        }
        match uses.contains_key(addr) {
            true => Some(false),
            false => inner.has_run(said.test.as_ref(), at),
        }
    }

    fn forget(&self, addrs: &[String]) -> Vec<Option<String>> {
        let mut inner = self.lock();
        let mut uses = inner.store.uses().clone();
        let before = addrs.iter().map(|addr| uses.remove(addr)).collect();
        inner.store.set_uses(uses);
        before
    }

    fn remember(&self, new: Vec<(String, String)>) {
        let mut inner = self.lock();
        let mut uses = inner.store.uses().clone();
        uses.extend(new);
        inner.store.set_uses(uses);
    }
}

/// The unwanted tests with which an agent can still be busy after this one.
fn still_unwanted(
    unwanted: &[String],
    latest: &TestId,
    result: &DistributedTestResult,
) -> Vec<String> {
    // It has then ended the earlier ones on every agent.
    let has_begun = !result.cancelled || result.tally.counts.requests > 0;
    let has_lost = result.nodes.iter().any(|n| n.status == NodeStatus::Lost);
    let is_left = |id: &&String| match **id == latest.0 {
        true => has_lost,
        false => !has_begun,
    };
    unwanted.iter().filter(is_left).cloned().collect()
}

impl QueueInner {
    /// See [`TestQueue::record_outcome`].
    fn record_outcome(&mut self, outcome: Outcome) -> Option<ToStore> {
        let running = self.running.as_ref()?;
        running.is_ending.store(true, Ordering::Relaxed);
        let mut entry = running.entry.clone();
        if let Ok(result) = &outcome {
            let unwanted = still_unwanted(self.store.unwanted(), &entry.info.id, result);
            self.store.set_unwanted(unwanted);
        }
        let criteria = &entry.config.criteria;
        let (status, result, error) = match outcome {
            Ok(mut r) => {
                // The document repeats it.
                r.error = r.error.map(shortened);
                let status = match &r.error {
                    _ if r.cancelled => TestStatus::Cancelled,
                    Some(_) => TestStatus::Failed,
                    None => TestStatus::Completed,
                };
                (status, Some(r.document(criteria)), r.error)
            }
            Err(e) => {
                entry.info.invalid = matches!(e, NetAnvilError::Config(_));
                let why = match e {
                    // Those of the agents say so already.
                    NetAnvilError::Config(why) => why,
                    e => e.to_string(),
                };
                (TestStatus::Failed, None, Some(why))
            }
        };
        let error = match error {
            Some(error) if self.closing => Some(format!("the leader was ended; {error}")),
            None if self.closing && status == TestStatus::Cancelled => {
                Some("the leader was ended".into())
            }
            error => error,
        };
        if status == TestStatus::Completed {
            // Whoever wanted to stop it was too late.
            entry.info.stopped_by = None;
        }
        self.end(entry, status, result, error)
    }

    /// How many finished tests are kept that could not be stored.
    const UNSTORED: usize = 100;

    /// The configuration of such a test is only kept if it is not larger than this.
    const LARGEST_UNSTORED: u64 = 1024 * 1024;

    /// Whether another test of somebody can wait, which takes so much memory. All that wait
    /// are there.
    fn check_room(&self, who: &Who, memory: u64) -> Result<(), EnqueueError> {
        // Small ones take some memory, too.
        const LEAST: u64 = 8 * 1024;
        let is_own = |e: &&QueueEntry| e.info.submitted_by.as_ref().is_some_and(|o| o.is(who));
        let own = self
            .pending
            .iter()
            .filter(is_own)
            .filter(|e| e.bytes.is_some());
        let own = own.map(|e| e.memory);
        let arriving = self.arriving.values().flatten();
        let arriving = arriving
            .filter(|test| test.of.is(who))
            .map(|test| test.memory);
        let (mut tests, mut waiting) = (0, 0);
        for memory in own.chain(arriving) {
            tests += 1;
            waiting += memory.max(LEAST);
        }
        if tests >= TestQueue::MAX_WAITING_TESTS {
            return Err(EnqueueError::TooMuch(format!(
                "{tests} of your tests are waiting, and no more than {} can: submit this one \
                 again when others have run",
                TestQueue::MAX_WAITING_TESTS
            )));
        }
        if waiting == 0 || waiting + memory.max(LEAST) <= TestQueue::MAX_WAITING_MEMORY {
            return Ok(());
        }
        let mib = |bytes: u64| bytes as f64 / f64::from(1 << 20);
        Err(EnqueueError::TooMuch(format!(
            "your tests that are waiting take {:.1} MiB of memory together, and this one takes \
             {:.1} MiB, but no more than {:.0} MiB are possible: submit it again when others have \
             run, or make its plugin, body or lists smaller",
            mib(waiting),
            mib(memory),
            mib(TestQueue::MAX_WAITING_MEMORY)
        )))
    }

    /// Take this test from the queue if it is the first one.
    fn take_first(&mut self, id: &TestId) -> Option<QueueEntry> {
        let is_first = self.pending.first().is_some_and(|e| e.info.id == *id);
        is_first.then(|| self.pending.remove(id))?
    }

    /// Whether this leader can have brought a test to an agent at that time. `None` if it
    /// does not know, as the oldest tests are removed. A test that somebody has started by
    /// hand has no name.
    fn has_run(&self, test: Option<&TestRef>, at: SystemTime) -> Option<bool> {
        let own = test.filter(|test| test.leader_id == self.store.leader_id());
        let own = own.and_then(|test| self.info(&TestId(test.test_id.clone())));
        if let Some(own) = own {
            // Whoever can use an agent can also find out the IDs of the tests there.
            let [earliest, latest] = [at.checked_sub(CLOCK_ERROR), at.checked_add(CLOCK_ERROR)]
                .map(|time| timestamp(time.unwrap_or(at)));
            let has_begun = own
                .started_at
                .as_ref()
                .is_some_and(|start| *start <= latest);
            let has_ended = own.completed_at.as_ref().is_some_and(|end| *end < earliest);
            return Some(has_begun && !has_ended);
        }
        let is_complete = timestamp(at).as_str() > self.store.complete_since();
        is_complete.then_some(false)
    }

    /// Whether a new test must not have this ID.
    fn is_taken(&self, id: &TestId) -> bool {
        self.arriving.contains_key(id) || self.info(id).is_some()
    }

    /// A test that waits or runs.
    fn open(&self, id: &TestId) -> Option<&QueueEntry> {
        let running = || Some(&self.running(id)?.entry);
        self.pending.get(id).or_else(running)
    }

    fn running(&self, id: &TestId) -> Option<&RunningTest> {
        self.running.as_ref().filter(|r| r.entry.info.id == *id)
    }

    fn running_mut(&mut self, id: &TestId) -> Option<&mut RunningTest> {
        self.running.as_mut().filter(|r| r.entry.info.id == *id)
    }

    /// Whether that is a test of this process, which is not over.
    fn is_own(&self, id: &TestId) -> bool {
        self.open(id).is_some_and(|entry| entry.bytes.is_none())
    }

    /// Whether somebody may control this test, if there is one.
    fn check_control(&self, id: &TestId, by: &Caller) -> Result<(), Refused> {
        let Some(info) = self.info(id) else {
            return Ok(());
        };
        by.require(info.needs(by.who())).map_err(|refused| {
            let by = by.who();
            let whose = match &info.submitted_by {
                // Maybe before there was a list of users.
                Some(who) if who.name == by.name && !who.is(by) => {
                    format!(
                        "an earlier user called {} has submitted this test",
                        who.name
                    )
                }
                Some(who) => format!("{} has submitted this test", who.name),
                None => "this test belongs to nobody".into(),
            };
            Refused::new(refused.status, format!("{whose}: {}", refused.error))
        })
    }

    /// How many commands can wait for the coordinator. It takes them at once, except for a
    /// second or two when an agent does not answer.
    const MOST_COMMANDS: usize = 1000;

    /// Pass something to the running test.
    fn send(&mut self, id: &TestId, command: LeaderCommand) -> Result<&mut TestInfo, NotSent> {
        let test = self.running_mut(id).ok_or(NotSent::NotRunning)?;
        if test.is_ending.load(Ordering::Relaxed) {
            return Err(NotSent::Ending);
        }
        if test.commands.len() >= Self::MOST_COMMANDS {
            let why = "too many changes wait for the test to take them: try again later";
            return Err(Refused::new(StatusCode::TOO_MANY_REQUESTS, why).into());
        }
        let holds = match &command {
            LeaderCommand::Hold(command) => matches!(command, HoldCommand::Hold(_)),
            _ => test.is_held,
        };
        let sent = test.commands.send(command);
        sent.map_err(|_| NotSent::Ending)?;
        test.is_held = holds;
        Ok(&mut test.entry.info)
    }

    /// See [`TestQueue::end`]. If the test has ended with this, that has to be stored.
    fn cancel(
        &mut self,
        id: &TestId,
        now: Option<bool>,
        by: Option<&Who>,
    ) -> ((CancelResult, bool), Option<ToStore>) {
        if let Some(mut entry) = self.pending.remove(id) {
            entry.info.stopped_by = by.cloned();
            let to_store = self.end(entry, TestStatus::Cancelled, None, None);
            return ((CancelResult::Cancelled, true), to_store);
        }
        (self.cancel_running(id, now, by), None)
    }

    fn cancel_running(
        &mut self,
        id: &TestId,
        now: Option<bool>,
        by: Option<&Who>,
    ) -> (CancelResult, bool) {
        let running = self.running.as_mut();
        if let Some(running) = running.filter(|test| test.entry.info.id == *id) {
            let is_second = std::mem::replace(&mut running.was_cancelled, true);
            let now = now.unwrap_or(is_second);
            let ends_wait = now && !self.store.unwanted().contains(&id.0);
            if ends_wait {
                let mut ids = self.store.unwanted().to_vec();
                ids.push(id.0.clone());
                self.store.set_unwanted(ids);
            }
            let was_ending = running.is_ending.swap(true, Ordering::Relaxed);
            // Even if others have to wait.
            let _ = running.commands.send(match now {
                true => LeaderCommand::CancelNow,
                false => LeaderCommand::Cancel,
            });
            // The first one decides what the next one does.
            let has_changed = !was_ending || !is_second || ends_wait;
            if was_ending && !now {
                return (CancelResult::OnlyWaiting, has_changed);
            }
            let stopped_by = &mut running.entry.info.stopped_by;
            *stopped_by = stopped_by.take().or(by.cloned());
            return (CancelResult::Stopping, has_changed);
        }
        let result = match self.info(id) {
            Some(info) => CancelResult::AlreadyDone(info.status),
            None => CancelResult::NotFound,
        };
        (result, false)
    }

    fn unstored(&self, id: &TestId) -> Option<&Finished> {
        self.unstored.iter().find(|t| t.info.id == *id)
    }

    /// The state in memory, which is newer than the stored one.
    fn in_memory(&self) -> impl Iterator<Item = &TestInfo> {
        let running = self.running.iter().map(|r| &r.entry.info);
        running
            .chain(self.pending.iter().map(|e| &e.info))
            .chain(self.unstored.iter().map(|t| &t.info))
    }

    /// All that is known of all tests, of some of them twice.
    fn infos(&self) -> impl Iterator<Item = &TestInfo> {
        self.store.infos().chain(self.in_memory())
    }

    fn list(&self) -> Vec<TestInfo> {
        let mut all = self.store.list();
        let places = all.iter().enumerate();
        let places: HashMap<_, _> = places.map(|(at, test)| (test.id.clone(), at)).collect();
        for test in self.in_memory() {
            match places.get(&test.id) {
                Some(at) => all[*at] = test.clone(),
                None => all.push(test.clone()),
            }
        }
        all
    }

    fn info(&self, id: &TestId) -> Option<&TestInfo> {
        // As in `list`, the state in memory comes first.
        let open = self.open(id).map(|entry| &entry.info);
        open.or_else(|| Some(&self.unstored(id)?.info))
            .or_else(|| self.store.info(id))
    }

    /// The test is over. Returns what has to be stored, if anything, which then has to be
    /// passed to [`has_ended`](Self::has_ended). Until then, a running one still counts as
    /// running: whoever sees that it is over also sees whether that could be stored.
    fn end(
        &mut self,
        mut entry: QueueEntry,
        status: TestStatus,
        result: Option<ResultDocument>,
        error: Option<String>,
    ) -> Option<ToStore> {
        // It has those of all agents, and is in the list of all tests.
        let error = error.map(shortened);
        let info = &mut entry.info;
        match (&error, &result) {
            (Some(error), _) => {
                let error = printable(error);
                tracing::error!(test_id = %info.id, %status, "test ended: {error}")
            }
            (None, Some(r)) => tracing::info!(
                test_id = %info.id,
                %status,
                total_requests = r.figures.totals.total_requests,
                total_errors = r.figures.totals.total_errors,
                "test ended"
            ),
            (None, None) => tracing::info!(test_id = %info.id, %status, "test ended"),
        }
        info.status = status;
        info.completed_at = Some(timestamp(SystemTime::now()));
        info.error = error;
        let is_running = self.running(&entry.info.id).is_some();
        if entry.bytes.is_none() || !is_running {
            self.unstored.push(Finished {
                info: entry.info.clone(),
                config: None,
                result: result.clone(),
                number: entry.number,
                bytes: entry.bytes,
            });
        }
        if entry.bytes.is_none() {
            self.running.take_if(|_| is_running);
            self.forget_unstored();
            return None;
        }
        Some(ToStore {
            files: self.store.files().clone(),
            // Now, as another one that ends after this can be written before it.
            ended: self.store.next_end(),
            entry,
            result,
        })
    }

    /// Its last state was written to the disk, or not. Then it is known until the leader
    /// ends.
    fn has_ended(
        &mut self,
        entry: &StoredTestEntry,
        bytes: Option<u64>,
        written: std::io::Result<()>,
    ) -> Result<(), NotStored> {
        let stored = has_final(&mut self.store, entry, written);
        let id = &entry.info.id;
        self.running.take_if(|test| test.entry.info.id == *id);
        self.unstored.retain(|test| test.info.id != *id);
        if let Err(e) = &stored {
            let is_small = bytes.is_some_and(|bytes| bytes <= Self::LARGEST_UNSTORED);
            self.unstored.push(Finished {
                info: TestInfo {
                    not_stored: Some(e.why.clone()),
                    ..entry.info.clone()
                },
                config: is_small.then(|| entry.config.clone()),
                result: entry.result.clone(),
                number: entry.number,
                bytes,
            });
            self.forget_unstored();
        }
        stored
    }

    fn forget_unstored(&mut self) {
        let old = in_excess(self.unstored.iter().map(|t| &t.info), Self::UNSTORED);
        self.unstored.retain(|t| !old.contains(&t.info.id));
    }
}

/// A test that has ended, which its file has to say.
struct ToStore {
    files: Files,
    entry: QueueEntry,
    result: Option<ResultDocument>,
    /// See [`StoredTestEntry::ended`].
    ended: u64,
}

/// The final state of a test could not be stored.
struct NotStored {
    why: String,
    /// The disk still says that the test is queued.
    can_run_again: bool,
}

fn save_final(store: &mut ResultStore, entry: &mut StoredTestEntry) -> Result<(), NotStored> {
    entry.ended = Some(store.next_end());
    let written = store.files().write(entry);
    has_final(store, entry, written)
}

/// A finished test was written to the disk, or not. If that has failed, for example
/// because the disk is full, it is at least made sure that the next leader does not run
/// the test again. Removing a file needs no space.
fn has_final(
    store: &mut ResultStore,
    entry: &StoredTestEntry,
    written: std::io::Result<()>,
) -> Result<(), NotStored> {
    let id = &entry.info.id;
    let Err(e) = written else {
        store.has_written(entry);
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

/// The same for a test that waits since before the leader was started. That may have been
/// one with other limits.
fn can_still_run(
    config: TestConfig,
    policy: &SubmissionPolicy,
) -> Result<(TestConfig, JsonSize), String> {
    let config = checked(config, policy)?;
    let size = JsonSize::of(&config).map_err(|e| e.to_string())?;
    check_size(&size, config.targets.len())?;
    Ok((config, size))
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
    use netanvil_proto::cluster::{PrepareRequest, MAX_WORD_BYTES};
    use netanvil_serve::{Kind, Port};
    use netanvil_types::{
        HttpProtocolConfig, PlannedLoad, ProtocolConfig, RateConfig, RequestBody,
    };
    use serde_json::json;

    use super::*;
    use crate::result_store::tests::{distributed, entry};
    use crate::result_store::Step;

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

    /// Somebody with a copy of its key can find out the ID of a test, but only when that
    /// has begun.
    #[test]
    fn a_leader_knows_which_tests_it_has_started() {
        let dir = tempfile::tempdir().unwrap();
        let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        let mut store = ResultStore::open(dir.path(), 10).unwrap();
        let mut ended = entry(1, TestStatus::Completed);
        ended.info.started_at = Some(timestamp(at(10_000)));
        ended.info.completed_at = Some(timestamp(at(20_000)));
        store.save(&ended).unwrap();
        let mut running = entry(2, TestStatus::Running);
        running.info.started_at = Some(timestamp(at(20_000)));
        store.save(&running).unwrap();
        store.save(&entry(3, TestStatus::Queued)).unwrap();

        // Which counts as failed after a restart.
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let inner = queue.lock();
        let own_id = inner.store.leader_id();
        let has_run = |test_id: &str, leader_id: &str, at| {
            let test = TestRef {
                test_id: test_id.into(),
                leader_id: leader_id.into(),
            };
            inner.has_run(Some(&test), at)
        };
        let now = SystemTime::now();
        for (id, at, expected) in [
            ("t-1", at(9_939), Some(false)),
            ("t-1", at(9_940), Some(true)),
            ("t-1", at(20_000), Some(true)),
            ("t-1", at(20_060), Some(true)),
            ("t-1", at(20_061), Some(false)),
            ("t-2", now, Some(true)),
            ("t-2", now + 10 * CLOCK_ERROR, Some(false)),
            ("t-3", now, Some(false)),
            // Older ones may have been removed.
            ("t-0", at(10_000), None),
            ("t-0", at(10_001), Some(false)),
        ] {
            assert_eq!(has_run(id, own_id, at), expected, "{id} {at:?}");
        }
        assert_eq!(has_run("t-1", "other", at(15_000)), Some(false));
        assert_eq!(inner.has_run(None, at(15_000)), Some(false));
        assert_eq!(inner.has_run(None, at(5_000)), None);
    }

    /// The ID of a use comes from the agent. With that of a test, somebody else would look
    /// like this leader for a minute after its end.
    #[test]
    fn a_leader_knows_its_own_use_of_an_agent() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ResultStore::open(dir.path(), 10).unwrap();
        let now = SystemTime::now();
        let mut latest = entry(1, TestStatus::Completed);
        latest.info.started_at = Some(timestamp(now - Duration::from_secs(3600)));
        latest.info.completed_at = Some(timestamp(now));
        store.save(&latest).unwrap();
        drop(store);
        // A leader that is started again knows the same.
        let open = || TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let is_own = |addr: &str, id: &str, test_id: &str| {
            let queue = open();
            let leader_id = queue.lock().store.leader_id().to_string();
            let test = TestRef {
                test_id: test_id.into(),
                leader_id,
            };
            let said = LastUse {
                id: id.into(),
                leader: "leader1".into(),
                serial: "1".into(),
                address: "10.0.0.1".parse().unwrap(),
                test: Some(test),
                ago_ms: 0,
                your_address: "10.0.0.1".parse().unwrap(),
            };
            queue.is_own(addr, &said, now)
        };
        let addrs = ["a:1", "b:1"].map(String::from);
        let ids = |ids: [&str; 2]| {
            addrs
                .clone()
                .into_iter()
                .zip(ids.map(String::from))
                .collect()
        };

        // Before the first use, only the time of the tests can tell.
        assert_eq!(is_own("a:1", "x", "t-1"), Some(true));
        assert_eq!(is_own("a:1", "x", "t-9"), Some(false));
        assert_eq!(open().forget(&addrs), [None, None]);
        open().remember(ids(["x", "y"]));
        for test in ["t-1", "t-9"] {
            assert_eq!(is_own("a:1", "x", test), Some(true));
            assert_eq!(is_own("a:1", "z", test), Some(false));
            // The two have got other addresses.
            assert_eq!(is_own("a:1", "y", test), Some(true));
        }
        // Nothing is known of this one.
        assert_eq!(is_own("c:1", "z", "t-1"), Some(true));

        // There can be a new one from now on.
        let before = open().forget(&addrs[..1]);
        assert_eq!(before, [Some("x".to_string())]);
        assert_eq!(is_own("a:1", "z", "t-1"), Some(true));
        assert_eq!(is_own("b:1", "z", "t-1"), Some(false));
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
            signals: SignalStore::default(),
            is_ending: Arc::new(is_ending.into()),
            was_cancelled: false,
            is_held: false,
        });
        drop(inner);
        (queue, id)
    }

    fn operator(name: &str) -> Caller {
        machine().caller(Port::LeaderServer, Kind::Operator, name)
    }

    fn submit(queue: &TestQueue, by: &Caller) -> TestId {
        let test = serde_json::json!({
            "targets": ["http://127.0.0.1:1/"],
            "duration": "1s",
            "rate": { "type": "Static", "rps": 1.0 },
        });
        let test = serde_json::from_value(test).unwrap();
        queue.enqueue(test, by).unwrap()
    }

    /// Within a second, their times do not say which of them ended last.
    #[test]
    fn the_latest_results_are_those_of_the_tests_that_ended_last() {
        let dir = tempfile::tempdir().unwrap();
        let queue = TestQueue::new(ResultStore::open(dir.path(), 2).unwrap());
        let olga = operator("olga");
        let all = [(); 5].map(|()| submit(&queue, &olga));
        for i in [2, 4, 1, 3, 0] {
            let cancelled = queue.cancel(&all[i], &olga);
            assert_eq!(cancelled, Ok(CancelResult::Cancelled));
        }
        let left = |queue: &TestQueue| queue.list().into_iter().map(|test| test.id);
        assert!(left(&queue).eq([all[0].clone(), all[3].clone()]));
        // The next leader knows that too.
        drop(queue);
        let queue = TestQueue::new(ResultStore::open(dir.path(), 1).unwrap());
        let new = submit(&queue, &olga);
        assert!(left(&queue).eq([all[0].clone(), new.clone()]));
        // And what ends there, ends after them.
        queue.cancel(&new, &olga).unwrap();
        assert!(left(&queue).eq([new]));
    }

    /// A large file takes a while, and a slow disk even more. Everybody who asks for the
    /// state of a test and whoever runs one would wait as well.
    #[test]
    fn whoever_writes_a_file_holds_nobody_up() {
        let dir = tempfile::tempdir().unwrap();
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let (taken, steps) = std::sync::mpsc::channel();
        let state = Arc::downgrade(&queue.inner);
        // Nobody else uses the queue meanwhile.
        let before = move |step| {
            let is_free = state.upgrade().unwrap().try_lock().is_ok();
            taken.send((step, is_free)).unwrap();
            Ok(())
        };
        let files = queue.lock().store.files().clone();
        assert!(files.before.set(Box::new(before)).is_ok());
        let olga = operator("olga");
        let whole_file = [(Step::Write, true), (Step::Sync, true)];

        let cancelled = submit(&queue, &olga);
        queue.cancel(&cancelled, &olga).unwrap();
        submit(&queue, &olga);
        let expected = [whole_file; 3].concat();
        assert_eq!(steps.try_iter().collect::<Vec<_>>(), expected);
        // That it runs, and how it ends, as nobody is there.
        let tls = netanvil_certs::testing::client(Kind::Leader, Kind::Agent);
        let ended = queue.run_on_own_thread(QueueConfig {
            workers: vec!["127.0.0.1:1".into()],
            tls: tls.clone(),
            external_metrics: None,
            leader_metrics: LeaderMetricsState::new(tls),
        });
        let _ended = ended.unwrap();
        for expected in [whole_file; 2].concat() {
            assert_eq!(steps.recv_timeout(Duration::from_secs(60)), Ok(expected));
        }
    }

    /// Whoever has submitted it is told so.
    #[test]
    fn a_test_that_cannot_be_stored_never_runs() {
        for failing in [Step::Write, Step::Sync] {
            let dir = tempfile::tempdir().unwrap();
            let open = || TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
            let queue = open();
            let is_broken = Arc::new(AtomicBool::new(true));
            let files = queue.lock().store.files().clone();
            let broken = is_broken.clone();
            let before = move |step| match step == failing && broken.swap(false, Ordering::Relaxed)
            {
                true => Err(std::io::Error::other("the disk is broken")),
                false => Ok(()),
            };
            assert!(files.before.set(Box::new(before)).is_ok());
            let olga = operator("olga");
            let error = Refused::from(queue.enqueue(config(), &olga).unwrap_err());
            assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
            assert!(
                error.error.contains("the disk is broken"),
                "{}",
                error.error
            );
            assert!(!is_broken.load(Ordering::Relaxed));
            assert_eq!(queue.list().len(), 0);
            let files = std::fs::read_dir(dir.path()).unwrap();
            let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
            let tests = names.filter(|name| name.starts_with("t-"));
            assert_eq!(tests.count(), 0, "{failing:?}");
            assert_eq!(queue.lock().arriving.len(), 0);
            // The next one is fine, and the only one.
            let id = submit(&queue, &olga);
            let known = open().list().into_iter().map(|test| test.id);
            assert_eq!(known.collect::<Vec<_>>(), [id]);
        }
    }

    /// Until its file says so, it would still seem to wait.
    #[test]
    fn a_cancelled_test_is_shown_as_such_before_that_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let olga = operator("olga");
        let id = submit(&queue, &olga);
        let (result, to_store) = queue.lock().cancel(&id, None, Some(olga.who()));
        assert_eq!(result, (CancelResult::Cancelled, true));
        let shown = || {
            let of_list = queue.list().into_iter().map(|test| test.status);
            let of_list: Vec<_> = of_list.collect();
            (of_list, queue.get_info(&id).unwrap().status)
        };
        let expected = (vec![TestStatus::Cancelled], TestStatus::Cancelled);
        assert_eq!(shown(), expected);
        assert!(queue.store(to_store).is_ok());
        assert_eq!(shown(), expected);
    }

    /// One of them would own the file of the other.
    #[test]
    fn no_two_tests_get_the_same_id() {
        let dir = tempfile::tempdir().unwrap();
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let get = |wanted: [&str; 2]| {
            let mut ids = wanted.into_iter().map(|id| TestId(id.into()));
            queue.new_entry_with(config(), move || ids.next().unwrap())
        };
        // It is being stored, and nobody knows it yet.
        let (first, reserved) = get(["t-1", "t-2"]);
        assert_eq!(first.info.id.0, "t-1");
        assert!(queue.get_info(&first.info.id).is_none());
        let (second, _reserved) = get(["t-1", "t-2"]);
        assert_eq!(second.info.id.0, "t-2");
        queue.push(&mut queue.lock(), first);
        drop(reserved);
        assert_eq!(get(["t-1", "t-3"]).0.info.id.0, "t-3");
        // That one was not stored after all.
        assert_eq!(get(["t-3", "t-4"]).0.info.id.0, "t-3");
        assert_eq!(queue.lock().arriving.len(), 1);
    }

    /// Tests that are waiting, as if somebody had submitted them. To really store so many
    /// takes long.
    fn waiting(dir: &std::path::Path, of: &Caller, count: usize) -> TestQueue {
        for number in 1..=count as u64 {
            let mut test = entry(number, TestStatus::Queued);
            test.info.submitted_by = Some(of.who().clone());
            let json = entry_json(&test).unwrap();
            std::fs::write(dir.join(format!("{}.json", test.info.id)), json).unwrap();
        }
        TestQueue::new(ResultStore::open(dir, 10).unwrap())
    }

    /// Whatever certificates they have. Whoever had the same name before is somebody else.
    #[test]
    fn only_so_many_tests_of_one_person_can_wait() {
        let dir = tempfile::tempdir().unwrap();
        let users = [("ann", "1"), ("ann", "1"), ("ann", "2")];
        let [ann, ann_again, other] = users.map(|(name, id)| operator(name).of_user(id));
        assert_ne!(ann.who().serial, ann_again.who().serial);
        let most = TestQueue::MAX_WAITING_TESTS;
        let queue = waiting(dir.path(), &ann, most + 1);
        // They were accepted when there was no such limit.
        let is_waiting = |test: &TestInfo| test.status == TestStatus::Queued;
        assert_eq!(
            queue.list().iter().filter(|t| is_waiting(t)).count(),
            most + 1
        );
        queue.enqueue(config(), &other).unwrap();
        for (number, who) in [(1, &ann), (2, &ann_again)] {
            let refused = Refused::from(queue.enqueue(config(), who).unwrap_err());
            assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
            assert!(
                refused.error.contains("no more than 1000"),
                "{}",
                refused.error
            );
            queue.cancel(&TestId(format!("t-{number}")), &ann).unwrap();
        }
        // One that is being stored counts as well.
        let files = queue.lock().store.files().clone();
        let (state, who) = (Arc::downgrade(&queue.inner), ann_again.who().clone());
        let has_room = move |_| {
            let state = state.upgrade().unwrap();
            let has_room = state.lock().unwrap().check_room(&who, 1).is_ok();
            assert!(!has_room);
            Ok(())
        };
        assert!(files.before.set(Box::new(has_room)).is_ok());
        // So does one that is stored, but not in the queue yet.
        let stored = queue.store_new(config(), &ann).unwrap();
        assert!(queue.store_new(config(), &ann_again).is_err());
        drop(stored);
        queue.enqueue(config(), &ann).unwrap();
        assert!(queue.enqueue(config(), &ann_again).is_err());
    }

    /// Nobody gets an answer while somebody looks at all of them.
    #[test]
    fn a_long_queue_is_listed_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let (count, config) = (60_000, Arc::new(config()));
        let mut inner = queue.lock();
        for number in 1..=count {
            let test = entry(number, TestStatus::Queued);
            inner.store.has_written(&test);
            let (id, config) = (test.info.id.clone(), config.clone());
            let entry = QueueEntry {
                info: test.info,
                config,
                bytes: Some(1),
                memory: 1,
                number,
            };
            inner.pending.insert(id, (number, 0), entry);
        }
        drop(inner);
        let begun = std::time::Instant::now();
        let all = queue.list();
        let took = begun.elapsed();
        assert_eq!(all.len(), count as usize);
        assert!(all
            .iter()
            .enumerate()
            .all(|(i, t)| t.id.0 == format!("t-{}", i + 1)));
        // About 0.1 s, and 20 s if each of them is looked for among the others.
        assert!(took < Duration::from_secs(2), "{took:?}");
    }

    /// Nothing can be stored, for example because the disk is full.
    #[test]
    fn nobody_pushes_out_the_unstored_results_of_others() {
        let dir = tempfile::tempdir().unwrap();
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let olga = operator("olga");
        let of_olga = submit(&queue, &olga);
        let ann = machine().caller(Port::LeaderServer, Kind::Submitter, "ann");
        let of_ann = [(); QueueInner::UNSTORED + 1].map(|()| submit(&queue, &ann));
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

    /// Only what is different afterwards counts as a change, which has a line in the audit log.
    #[test]
    fn whoever_repeats_an_end_changes_nothing() {
        let [ann, bob] = ["ann", "bob"].map(operator);
        let (cancel, wait, now) = (None, Some(false), Some(true));
        for (is_ending, ends) in [
            (
                false,
                &[(cancel, true), (cancel, true), (cancel, false)][..],
            ),
            (
                false,
                &[(wait, true), (wait, false), (now, true), (now, false)],
            ),
            (false, &[(now, true), (wait, false), (cancel, false)]),
            (false, &[(wait, true), (cancel, true), (wait, false)]),
            // After the first one, the next one is the second.
            (true, &[(cancel, true), (cancel, true), (cancel, false)]),
            (true, &[(wait, true), (wait, false)]),
        ] {
            let (queue, id) = with_running(is_ending);
            for (i, &(now, expected)) in ends.iter().enumerate() {
                let by = [&ann, &bob][i % 2];
                let has_changed = queue.end(&id, now, by).unwrap().1;
                assert_eq!(has_changed, expected, "{is_ending} {ends:?}: {i}");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let id = submit(&queue, &ann);
        let done = CancelResult::AlreadyDone(TestStatus::Cancelled);
        for expected in [(CancelResult::Cancelled, true), (done, false)] {
            assert_eq!(queue.end(&id, None, &bob), Ok(expected));
        }

        let (queue, id) = with_running(false);
        let (commands, _received) = flume::unbounded();
        queue.lock().running.as_mut().unwrap().commands = commands;
        let changes = || queue.get_info(&id).unwrap().changes.len();
        assert_eq!(queue.send_release(&id, &ann), Ok(false));
        assert_eq!(changes(), 0);
        for _ in 0..2 {
            queue.send_hold(&id, 5.0, &ann).unwrap();
        }
        assert_eq!(queue.send_release(&id, &bob), Ok(true));
        assert_eq!(queue.send_release(&id, &bob), Ok(false));
        assert_eq!(changes(), 3);
        // Something else in between makes no difference.
        queue.send_hold(&id, 5.0, &ann).unwrap();
        queue
            .send_signal(&id, "load".to_string().try_into().unwrap(), 1.0, &ann)
            .unwrap();
        assert_eq!(queue.send_release(&id, &bob), Ok(true));
    }

    /// A coordinator that does not listen for a while.
    #[test]
    fn only_so_many_changes_wait_but_a_test_can_always_be_cancelled() {
        let olga = operator("olga");
        let (queue, id) = with_running(false);
        let (commands, received) = flume::unbounded();
        queue.lock().running.as_mut().unwrap().commands = commands;
        for _ in 0..QueueInner::MOST_COMMANDS {
            queue.send_hold(&id, 1.0, &olga).unwrap();
        }
        let Err(NotSent::Refused(refused)) = queue.send_hold(&id, 1.0, &olga) else {
            panic!("it was not refused");
        };
        assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
        received.recv().unwrap();
        queue.send_hold(&id, 1.0, &olga).unwrap();
        assert_eq!(queue.cancel(&id, &olga), Ok(CancelResult::Stopping));
        let last = received.drain().last();
        assert!(matches!(last, Some(LeaderCommand::Cancel)));
    }

    /// Small values take more memory than their text.
    #[test]
    fn a_waiting_test_counts_with_the_memory_that_it_takes() {
        let dir = tempfile::tempdir().unwrap();
        let open = || TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let headers = (0..1000).map(|i| (format!("a{i}"), "b".into())).collect();
        let test = TestConfig {
            protocol: ProtocolConfig::Http(HttpProtocolConfig {
                headers,
                ..Default::default()
            }),
            ..config()
        };
        let queue = open();
        let id = queue.enqueue(test, &operator("ann")).unwrap();
        let of = |queue: &TestQueue| {
            let mut inner = queue.lock();
            let test = inner.pending.get_mut(&id).unwrap();
            (test.bytes.unwrap(), test.memory)
        };
        let (bytes, memory) = of(&queue);
        assert!(bytes < 60_000 && memory > 180_000, "{bytes} {memory}");
        drop(queue);
        // Also after a restart, and with the same result.
        let (_, after) = of(&open());
        assert!(after.abs_diff(memory) < 1000, "{after} {memory}");
    }

    /// As if the test had this size. Really large ones would make this slow.
    fn resize(queue: &TestQueue, id: &TestId, bytes: u64) {
        let mut inner = queue.lock();
        let test = inner.pending.get_mut(id).unwrap();
        (test.bytes, test.memory) = (Some(bytes), bytes);
    }

    #[test]
    fn the_waiting_tests_of_one_person_have_a_limited_size() {
        let dir = tempfile::tempdir().unwrap();
        let open = || TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let queue = open();
        let [ann, bob] = ["ann", "bob"].map(operator);
        let first = queue.enqueue(config(), &ann).unwrap();
        for (bytes, has_room) in [
            // Each test counts as 8 KiB at least.
            (TestQueue::MAX_WAITING_MEMORY - 8192, true),
            (TestQueue::MAX_WAITING_MEMORY - 8191, false),
            // Others may be larger than all together.
            (u64::MAX / 2, false),
        ] {
            resize(&queue, &first, bytes);
            match queue.enqueue(config(), &ann) {
                Ok(id) => {
                    assert!(has_room, "{bytes}");
                    queue.cancel(&id, &ann).unwrap();
                }
                Err(e) => {
                    let refused = Refused::from(e);
                    assert!(!has_room, "{bytes}: {}", refused.error);
                    // Unlike with a wrong test, it is worth to submit it again.
                    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
                    let why = refused.error;
                    assert!(why.contains("no more than 128 MiB are possible"), "{why}");
                }
            }
            queue.enqueue(config(), &bob).unwrap();
        }
        // Nothing is left of those that were refused.
        assert_eq!(open().list().len(), queue.list().len());
        queue.cancel(&first, &ann).unwrap();
        queue.enqueue(config(), &ann).unwrap();
        // One can always wait.
        let who = operator("carl").who().clone();
        assert!(queue.lock().check_room(&who, u64::MAX / 2).is_ok());
    }

    /// Its submitter would only know when it is its turn.
    #[test]
    fn a_test_that_agents_would_refuse_is_not_accepted() {
        let word = || "x".repeat(MAX_WORD_BYTES);
        let test = config();
        let request = PrepareRequest {
            protocol_version: u32::MAX,
            release: word(),
            test: TestRef {
                test_id: word(),
                leader_id: word(),
            },
            lease_ms: u64::MAX,
            planned_load: PlannedLoad {
                peak_rps: f64::MIN_POSITIVE,
                requests: f64::MIN_POSITIVE,
                busiest_minute: f64::MIN_POSITIVE,
                is_upper_bound: false,
            },
            config: test.clone(),
        };
        let request = JsonSize::of(&request).unwrap();
        let test_alone = JsonSize::of(&test).unwrap();
        assert!(request.bytes - test_alone.bytes < MORE_BYTES);
        assert!(request.values() - test_alone.values() < MORE_VALUES);

        let sized = |bytes, commas| {
            let json = [b" ".repeat(bytes - commas), b",".repeat(commas)].concat();
            check_size(&JsonSize::of_json(&json), 1)
        };
        let (bytes, values) = (MAX_BODY_BYTES - MORE_BYTES, MAX_VALUES - MORE_VALUES);
        assert_eq!(sized(bytes, 0), Ok(()));
        assert!(sized(bytes + 1, 0).unwrap_err().contains("bytes"));
        assert_eq!(sized(values, values - 1), Ok(()));
        assert!(sized(values, values).unwrap_err().contains("values"));

        let dir = tempfile::tempdir().unwrap();
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let mut large = config();
        large.protocol.http_mut().unwrap().body = Some(RequestBody(vec![b'x'; bytes]));
        let refused = Refused::from(queue.enqueue(large.clone(), &operator("olga")).unwrap_err());
        assert_eq!(refused.status, StatusCode::PAYLOAD_TOO_LARGE);
        // Without a daemon, it is the same.
        let refused = queue.enqueue_own(large).unwrap_err();
        assert!(matches!(refused, EnqueueError::TooLarge(_)), "{refused}");
        assert!(queue.list().is_empty());
        for (targets, is_accepted) in [
            (TestQueue::MAX_TARGETS, true),
            (TestQueue::MAX_TARGETS + 1, false),
        ] {
            let test = TestConfig {
                targets: vec!["http://a".into(); targets],
                ..config()
            };
            let result = queue.enqueue(test, &operator("olga"));
            assert_eq!(result.is_ok(), is_accepted, "{targets}");
            assert_eq!(queue.list().len(), 1);
        }
    }

    #[test]
    fn a_leader_that_is_started_again_knows_the_size_of_its_tests() {
        let dir = tempfile::tempdir().unwrap();
        let open = || TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let sizes = |queue: &TestQueue| -> Vec<_> {
            let inner = queue.lock();
            inner.pending.iter().map(|e| e.bytes).collect()
        };
        let queue = open();
        let id = queue.enqueue(config(), &operator("ann")).unwrap();
        let file = std::fs::metadata(dir.path().join(format!("{id}.json"))).unwrap();
        assert_eq!(sizes(&queue), [Some(file.len())]);
        assert_eq!(sizes(&open()), [Some(file.len())]);
    }

    /// Older releases accepted them. Each has an error that says what is wrong with it,
    /// and the others go on.
    #[test]
    fn waiting_tests_beyond_the_limits_fail_when_the_leader_is_started() {
        let long = "x".repeat(257);
        let constraint = |id: &str, metric: serde_json::Value| json!({"type": "Setpoint", "id": id, "metric": metric, "target": 50.0});
        let adaptive = |constraints: Vec<serde_json::Value>| {
            let bounds = json!({"min_rps": 1.0, "max_rps": 9.0});
            json!({"type": "Adaptive", "bounds": bounds, "constraints": constraints})
        };
        let internal = json!("LatencyP99");
        let external = |name: &str| json!({"name": name});
        let constraints = (0..101).map(|i| constraint(&format!("c{i}"), internal.clone()));
        let headers: Vec<_> = (0..1001).map(|i| format!("x-{i}")).collect();
        let signals = headers.iter().map(|name| json!({"header": name}));
        let source = json!({"url": "http://127.0.0.1:1/", "field": long});
        let cases = [
            ("criteria", json!(vec!["error-rate < 1"; 1001]), "criteria"),
            ("tracked_response_headers", json!(headers), "there are 1001"),
            ("tracked_response_headers", json!([long]), "257 bytes"),
            (
                "response_signal_headers",
                signals.collect(),
                "there are 1001",
            ),
            (
                "response_signal_headers",
                json!([{"header": "x", "signal_name": long}]),
                "257 bytes",
            ),
            ("external_metrics", source, "257 bytes"),
            ("rate", adaptive(constraints.collect()), "there are 101"),
            (
                "rate",
                adaptive(vec![constraint(&long, internal.clone())]),
                "257 bytes",
            ),
            (
                "rate",
                adaptive(vec![constraint("c", external(&long))]),
                "257 bytes",
            ),
            (
                "targets",
                json!(vec!["http://a"; TestQueue::MAX_TARGETS + 1]),
                "500001 targets",
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        for (number, (field, value, _)) in (1..).zip(&cases) {
            let mut test = json!(entry(number, TestStatus::Queued));
            let place = match test["config"].get(field) {
                Some(_) => &mut test["config"],
                None => &mut test["config"]["protocol"],
            };
            place[field] = value.clone();
            // Otherwise, the test would be about something else.
            serde_json::from_value::<TestConfig>(test["config"].clone()).unwrap();
            std::fs::write(
                dir.path().join(format!("t-{number}.json")),
                test.to_string(),
            )
            .unwrap();
        }
        let last = cases.len() as u64 + 1;
        let allowed = entry_json(&entry(last, TestStatus::Queued)).unwrap();
        std::fs::write(dir.path().join(format!("t-{last}.json")), allowed).unwrap();

        // The second time, it reads what it has stored the first time.
        for _ in 0..2 {
            let queue = TestQueue::new(ResultStore::open(dir.path(), 100).unwrap());
            assert_eq!(queue.list().len(), cases.len() + 1);
            for (number, (field, _, expected)) in (1..).zip(&cases) {
                let id = TestId(format!("t-{number}"));
                let (test, _) = queue.get_finished(&id).expect(field);
                assert_eq!(test.status, TestStatus::Failed, "{field}");
                assert!(test.completed_at.is_some() && test.not_stored.is_none());
                let error = test.error.unwrap();
                assert!(error.contains(expected), "{field}: {error}");
                assert!(!error.contains(&long) && error.len() < 300, "{error}");
            }
            let first = queue.lock().pending.first().map(|e| e.info.id.0.clone());
            assert_eq!(first, Some(format!("t-{last}")));
        }
    }

    /// Only new ones have to wait until there is room.
    #[test]
    fn waiting_tests_that_take_too_much_memory_together_stay() {
        let dir = tempfile::tempdir().unwrap();
        let ann = operator("ann");
        // A step is three values.
        let steps = (0..400_000).map(|at| (Duration::from_secs(at), 1.0));
        let rate = RateConfig::Step {
            steps: steps.collect(),
        };
        for number in 1..=2 {
            let mut test = entry(number, TestStatus::Queued);
            test.info.submitted_by = Some(ann.who().clone());
            test.config.rate = rate.clone();
            let json = entry_json(&test).unwrap();
            std::fs::write(dir.path().join(format!("t-{number}.json")), json).unwrap();
        }
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let waits = |test: &TestInfo| test.status == TestStatus::Queued;
        assert_eq!(queue.list().iter().filter(|t| waits(t)).count(), 2);
        let refused = Refused::from(queue.enqueue(config(), &ann).unwrap_err());
        assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
        let first = TestId("t-1".into());
        assert_eq!(queue.cancel(&first, &ann), Ok(CancelResult::Cancelled));
        queue.enqueue(config(), &ann).unwrap();
    }

    /// To store one that is large takes longer than to store the next one.
    #[test]
    fn tests_run_in_the_order_in_which_they_were_submitted() {
        let dir = tempfile::tempdir().unwrap();
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let entries = [(); 4].map(|()| queue.new_entry(config()).0);
        let ids = entries.each_ref().map(|e| e.info.id.clone());
        let [first, second, third, last] = entries;
        for entry in [third, first, last, second] {
            queue.push(&mut queue.lock(), entry);
        }
        assert_eq!(
            queue.list().into_iter().map(|t| t.id).collect::<Vec<_>>(),
            ids
        );
    }

    /// They have waited for longer.
    #[test]
    fn tests_from_before_the_leader_was_started_run_first() {
        let dir = tempfile::tempdir().unwrap();
        let olga = operator("olga");
        let queue = waiting(dir.path(), &olga, 2);
        let new = queue.enqueue(config(), &olga).unwrap();
        let ids: Vec<_> = queue.list().into_iter().map(|t| t.id.0).collect();
        assert_eq!(ids, ["t-1", "t-2", &new.0]);
        assert_eq!(queue.lock().pending.first().unwrap().info.id.0, "t-1");
    }

    /// It is in the list of all tests.
    #[test]
    fn the_error_of_a_test_with_many_agents_has_a_limit() {
        let dir = tempfile::tempdir().unwrap();
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let id = queue.enqueue(config(), &operator("olga")).unwrap();
        let long = "x".repeat(1 << 20);
        queue.fail_first(&id, long.clone());
        let of_info = |queue: &TestQueue, id| queue.get_info(id).unwrap().error;
        let limit = Some(netanvil_serve::MAX_ERROR_BYTES);
        assert_eq!(of_info(&queue, &id).map(|e| e.len()), limit);

        let (queue, id) = with_running(false);
        queue.record_outcome(Ok(DistributedTestResult {
            error: Some(long),
            ..distributed()
        }));
        let of_result = queue.get_result(&id).unwrap().error;
        assert_eq!(of_result.as_ref().map(|e| e.len()), limit);
        assert_eq!(of_result, of_info(&queue, &id));
    }

    /// Everybody who asks for the state of a test and whoever runs one would wait as well.
    #[test]
    fn whoever_reads_a_file_holds_nobody_up() {
        let dir = tempfile::tempdir().unwrap();
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let olga = operator("olga");
        let id = queue.enqueue(config(), &olga).unwrap();
        queue.cancel(&id, &olga).unwrap();
        let path = dir.path().join(format!("{id}.json"));
        let content = std::fs::read(&path).unwrap();
        // It can only be read when somebody writes to it.
        std::fs::remove_file(&path).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        let read: [fn(&TestQueue, &TestId) -> bool; 2] = [
            |queue, id| queue.get_entry(id).is_some(),
            |queue, id| queue.get_finished(id).is_some(),
        ];
        for read in read {
            let (reader, wanted) = (queue.clone(), id.clone());
            let reading = std::thread::spawn(move || read(&reader, &wanted));
            // Opening it waits for the reader, who then waits for the content.
            let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            assert!(queue.inner.try_lock().is_ok());
            assert!(queue.enqueue(config(), &olga).is_ok());
            assert!(!reading.is_finished());
            std::io::Write::write_all(&mut file, &content).unwrap();
            drop(file);
            assert!(reading.join().unwrap());
        }
    }

    /// Whoever sees that a test is over can rely on it that its result is stored, or that
    /// it says why not.
    #[test]
    fn a_test_is_over_when_its_result_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
        let id = queue.enqueue(config(), &operator("olga")).unwrap();
        let mut inner = queue.lock();
        let entry = inner.take_first(&id).unwrap();
        inner.running = Some(RunningTest {
            entry,
            progress: Arc::default(),
            commands: flume::unbounded().0,
            signals: SignalStore::default(),
            is_ending: Arc::default(),
            was_cancelled: false,
            is_held: false,
        });
        let to_store = inner.record_outcome(Ok(distributed()));
        // To copy a large one would hold up everybody who needs the queue.
        let config = &to_store.as_ref().unwrap().entry.config;
        let running = &inner.running.as_ref().unwrap().entry.config;
        assert!(Arc::ptr_eq(config, running));
        let status = |inner: &QueueInner| inner.info(&id).unwrap().status;
        assert!(!status(&inner).is_final());
        assert_eq!(
            inner.send(&id, LeaderCommand::Cancel).err(),
            Some(NotSent::Ending)
        );
        assert_eq!(inner.list().len(), 1);
        drop(inner);
        assert!(queue.store(to_store).is_ok());
        assert_eq!(status(&queue.lock()), TestStatus::Completed);
        assert!(queue.lock().unstored.is_empty() && queue.lock().running.is_none());
        assert_eq!(
            queue.get_result(&id).unwrap().figures.totals.total_requests,
            distributed().tally.counts.requests
        );
    }

    /// There can be many of them, and nobody knows for how long.
    #[test]
    fn only_small_tests_are_kept_as_a_whole_if_they_cannot_be_stored() {
        for (bytes, is_kept) in [(1 << 20, true), ((1 << 20) + 1, false)] {
            let dir = tempfile::tempdir().unwrap();
            let queue = TestQueue::new(ResultStore::open(dir.path(), 10).unwrap());
            let olga = operator("olga");
            let id = queue.enqueue(config(), &olga).unwrap();
            resize(&queue, &id, bytes);
            std::fs::remove_dir_all(dir.path()).unwrap();
            assert_eq!(queue.cancel(&id, &olga), Ok(CancelResult::Cancelled));
            assert!(queue.get_info(&id).unwrap().not_stored.is_some());
            assert_eq!(queue.get_entry(&id).is_some(), is_kept);
            // An answer with it needs a place.
            assert_eq!(queue.size_of_entry(&id), bytes);
        }
    }
}
