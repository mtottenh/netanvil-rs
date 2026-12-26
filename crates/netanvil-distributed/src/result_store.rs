//! Filesystem-backed storage for tests and their results.
//!
//! Every test is a JSON file in a directory. There is nothing else to keep in
//! step with them: the list of all tests is read from these files once, when the
//! store is opened. A file is replaced as a whole, so after a crash it has
//! either the old or the new content.
//!
//! A test can contain credentials for its target, in headers for example. So the
//! files are only for the user who runs the leader.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use netanvil_metrics::histogram::quantile_ns;
use netanvil_proto::cluster::random_id;
use netanvil_serve::{timestamp, Name, Who};
use netanvil_types::{
    old_format, ClientSignal, Criterion, FastOpenCounts, HeaderCounts, LossRange, Measured,
    PacketCounterDeltas, SaturationAssessment, TestConfig, Verdict, Waited, WorkerDrops,
};
use serde::{Deserialize, Serialize};

use crate::coordinator::{DistributedTestResult, NodeOutcome, NodeStatus};
use crate::test_info::{plugin_sha256, TestId, TestInfo, TestStatus};

/// A complete test entry stored on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredTestEntry {
    pub info: TestInfo,
    pub config: TestConfig,
    pub result: Option<StoredTestResult>,
    /// Position in the order of submission.
    #[serde(default)]
    pub number: u64,
    /// Position in the order in which tests ended. The time of that only has whole seconds,
    /// and a clock can go back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<u64>,
}

/// Serializable form of `DistributedTestResult`. Percentiles are those of all
/// successful requests of all nodes together, `null` if there were none. Results
/// of older releases lack some fields. They are `null`, too: 0 would claim that
/// something did not happen.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredTestResult {
    pub total_requests: u64,
    pub total_errors: u64,
    /// This and the following four add up to `total_errors`, if they are known.
    #[serde(default)]
    pub timeouts: Option<u64>,
    /// Requests that the target answered with an error.
    #[serde(default)]
    pub rejected: Option<u64>,
    /// Requests for which there was no connection to the target.
    #[serde(default)]
    pub not_connected: Option<u64>,
    /// Requests whose exchange with the target failed.
    #[serde(default)]
    pub broken: Option<u64>,
    /// Requests that the agents could not issue.
    #[serde(default)]
    pub client_errors: Option<u64>,
    /// Requests agents never sent because their generator failed.
    #[serde(default)]
    pub generator_errors: Option<u64>,
    /// Requests not sent because too many were outstanding.
    #[serde(default)]
    pub in_flight_drops: Option<u64>,
    /// Requests without an outcome when the drain timeout expired.
    #[serde(default)]
    pub abandoned_requests: Option<u64>,
    /// Requests that waited in vain: some of the errors, all `abandoned_requests`
    /// and all `in_flight_drops`. The latencies do not include them.
    #[serde(default)]
    pub unanswered: Option<u64>,
    /// What became of datagrams, in UDP and DNS tests.
    #[serde(default)]
    pub packets: Option<PacketCounterDeltas>,
    /// The fraction of datagrams without a reply. `None` for other protocols.
    #[serde(default)]
    pub packet_loss: Option<LossRange>,
    /// What came of opening connections with TCP Fast Open, if the test did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp_fast_open: Option<FastOpenCounts>,
    pub duration_secs: f64,
    pub request_rate: f64,
    pub error_rate: Option<f64>,
    pub latency_p50_ms: Option<f64>,
    pub latency_p90_ms: Option<f64>,
    pub latency_p99_ms: Option<f64>,
    /// How long requests waited for a connection on average. Part of the latency.
    #[serde(default)]
    pub connection_wait_mean_ms: Option<f64>,
    /// Latency without the wait inside the client.
    #[serde(default)]
    pub service_time_p50_ms: Option<f64>,
    #[serde(default)]
    pub service_time_p90_ms: Option<f64>,
    #[serde(default)]
    pub service_time_p99_ms: Option<f64>,
    #[serde(default)]
    pub bytes_sent: Option<u64>,
    #[serde(default)]
    pub bytes_received: Option<u64>,
    #[serde(default)]
    pub throughput_send_mbps: Option<f64>,
    #[serde(default)]
    pub throughput_recv_mbps: Option<f64>,
    /// How often each value of the tracked response headers occurred.
    #[serde(default, skip_serializing_if = "HeaderCounts::is_empty")]
    pub response_header_values: HeaderCounts,
    /// Responses whose body did not have the MD5 in their Content-MD5 header.
    #[serde(default)]
    pub md5_mismatches: Option<u64>,
    /// Requests missing in the event logs of the agents.
    #[serde(default)]
    pub event_log_drops: Option<u64>,
    /// That of all nodes together: both are saturated if one node says that of the
    /// client and another of the server. That some waited for connections only counts
    /// if nothing is saturated.
    #[serde(default)]
    pub saturation: Option<SaturationAssessment>,
    /// What was noticed about the clients, for all nodes together. That they had too
    /// few connections alone does not make them count as saturated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub client_signals: Vec<ClientSignal>,
    pub nodes: Vec<StoredNodeResult>,
    /// Whether the test has passed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<Verdict>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredNodeResult {
    /// What the agent calls itself.
    pub node_id: String,
    /// Where the leader has reached it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
    /// The name in the certificate that it has shown there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<Name>,
    /// `completed`, `failed` or `lost`.
    #[serde(default)]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub total_requests: u64,
    pub total_errors: u64,
    #[serde(default)]
    pub timeouts: Option<u64>,
    #[serde(default)]
    pub generator_errors: Option<u64>,
    #[serde(default)]
    pub in_flight_drops: Option<u64>,
    #[serde(default)]
    pub abandoned_requests: Option<u64>,
    /// Average over the test.
    pub current_rps: f64,
    /// The last rate that the leader asked for.
    pub target_rps: f64,
    pub error_rate: Option<f64>,
    pub latency_p50_ms: Option<f64>,
    pub latency_p90_ms: Option<f64>,
    pub latency_p99_ms: Option<f64>,
    #[serde(default)]
    pub saturation: Option<SaturationAssessment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub client_signals: Vec<ClientSignal>,
    /// How many of its I/O workers dropped much more of their requests than the
    /// others.
    #[serde(default)]
    pub workers_behind: Option<u64>,
    /// Whether its other workers keep up, so that more CPUs would not help it.
    #[serde(default)]
    pub only_some_workers_behind: Option<bool>,
    /// Up to three of them, starting with the one that dropped the most.
    #[serde(default)]
    pub worst_workers: Vec<WorkerDrops>,
    /// Limits of its machine that may have influenced the test, and what can be
    /// done about them. For people to read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl StoredTestResult {
    /// Convert from a `DistributedTestResult`, and judge it by these criteria.
    pub fn from_distributed(r: &DistributedTestResult, criteria: &[Criterion]) -> Self {
        let secs = r.duration.as_secs_f64();
        let response = |q| ms(quantile_ns(&r.histograms.response_time, q));
        let service = |q| ms(quantile_ns(&r.histograms.service_time, q));
        let mbps = |bytes: u64| per_second(bytes, secs) * 8.0 / 1e6;
        let nodes: Vec<_> = r.nodes.iter().map(StoredNodeResult::new).collect();
        let mut client_signals = Vec::new();
        for &signal in nodes.iter().flat_map(|n| &n.client_signals) {
            if !client_signals.contains(&signal) {
                client_signals.push(signal);
            }
        }
        Self {
            total_requests: r.counts.requests,
            total_errors: r.counts.errors,
            timeouts: Some(r.counts.timeouts),
            rejected: Some(r.counts.rejected),
            not_connected: Some(r.counts.not_connected),
            broken: Some(r.counts.broken()),
            client_errors: Some(r.counts.client_errors),
            generator_errors: Some(r.counts.generator_errors),
            in_flight_drops: Some(r.counts.in_flight_drops),
            abandoned_requests: Some(r.abandoned_requests),
            unanswered: Some(Waited::new(&r.counts, r.abandoned_requests).unanswered),
            packets: Some(r.packets),
            packet_loss: r.packets.loss(),
            tcp_fast_open: r.counts.fast_open.any(),
            duration_secs: secs,
            request_rate: per_second(r.counts.requests, secs),
            error_rate: r.counts.error_rate(),
            latency_p50_ms: response(0.5),
            latency_p90_ms: response(0.9),
            latency_p99_ms: response(0.99),
            connection_wait_mean_ms: ms(r.counts.connection_wait_mean_ns()),
            service_time_p50_ms: service(0.5),
            service_time_p90_ms: service(0.9),
            service_time_p99_ms: service(0.99),
            bytes_sent: Some(r.counts.bytes_sent),
            bytes_received: Some(r.counts.bytes_received),
            throughput_send_mbps: Some(mbps(r.counts.bytes_sent)),
            throughput_recv_mbps: Some(mbps(r.counts.bytes_received)),
            response_header_values: r.header_counts.clone(),
            md5_mismatches: Some(r.counts.md5_mismatches),
            event_log_drops: Some(r.counts.event_log_drops),
            saturation: nodes
                .iter()
                .filter_map(|n| n.saturation)
                .reduce(SaturationAssessment::combined_with),
            client_signals,
            nodes,
            verdict: Some(judge(r, criteria)),
        }
    }
}

fn judge(r: &DistributedTestResult, criteria: &[Criterion]) -> Verdict {
    let dropped = |n: &NodeOutcome| n.result.saturation.backpressure_drops;
    let backpressure_drops = r.nodes.iter().map(dropped).sum();
    let mut verdict = Verdict::new(
        criteria,
        &Measured {
            duration: r.duration,
            counts: r.counts,
            abandoned_requests: r.abandoned_requests,
            backpressure_drops,
            response_time: &|q| quantile_ns(&r.histograms.response_time, q),
            service_time: &|q| quantile_ns(&r.histograms.service_time, q),
        },
    );
    // Good values of another test than the one that was asked for prove nothing.
    verdict.passed &= r.error.is_none() && !r.cancelled;
    verdict.notes.extend(r.rate_warnings.iter().cloned());
    verdict
}

impl StoredNodeResult {
    fn new(node: &NodeOutcome) -> Self {
        let r = &node.result;
        let response = |q| ms(quantile_ns(&r.histograms.response_time, q));
        Self {
            node_id: node.id.0.clone(),
            addr: Some(node.addr.clone()),
            certificate: node.certificate.clone(),
            status: match node.status {
                NodeStatus::Completed => "completed",
                NodeStatus::Failed => "failed",
                NodeStatus::Lost => "lost",
            }
            .into(),
            error: node.error.clone(),
            total_requests: r.counts.requests,
            total_errors: r.counts.errors,
            timeouts: Some(r.counts.timeouts),
            generator_errors: Some(r.counts.generator_errors),
            in_flight_drops: Some(r.counts.in_flight_drops),
            abandoned_requests: Some(r.abandoned_requests),
            current_rps: per_second(r.counts.requests, r.duration_secs),
            target_rps: node.target_rps,
            error_rate: r.counts.error_rate(),
            latency_p50_ms: response(0.5),
            latency_p90_ms: response(0.9),
            latency_p99_ms: response(0.99),
            saturation: Some(r.saturation.assessment),
            client_signals: r.saturation.client_signals.clone(),
            workers_behind: r.saturation.workers_behind,
            only_some_workers_behind: (r.saturation.workers_behind)
                .map(|_| r.saturation.only_some_workers_behind),
            worst_workers: r.saturation.worst_workers.clone(),
            warnings: node.warnings.clone(),
        }
    }
}

fn ms(ns: Option<u64>) -> Option<f64> {
    ns.map(|ns| ns as f64 / 1e6)
}

fn per_second(count: u64, secs: f64) -> f64 {
    if secs > 0.0 {
        count as f64 / secs
    } else {
        0.0
    }
}

/// The file with the IDs of [`ResultStore::unwanted`], one in each line.
const UNWANTED: &str = "unwanted";

/// The file with [`ResultStore::complete_since`]. It is there once a test has been removed.
const COMPLETE_SINCE: &str = "complete-since";

/// The file with [`ResultStore::uses`].
const USES: &str = "last-uses";

/// Filesystem-backed store for test entries.
pub struct ResultStore {
    dir: PathBuf,
    max_results: usize,
    /// All tests in the order of submission. Their IDs are the names of their
    /// files.
    index: Vec<Known>,
    /// See [`ResultStore::complete_since`].
    complete_since: String,
    leader_id: String,
    unwanted: Vec<String>,
    uses: BTreeMap<String, String>,
}

/// What is known of a stored test without reading its file, see [`StoredTestEntry`].
struct Known {
    number: u64,
    ended: Option<u64>,
    info: TestInfo,
}

impl Known {
    fn new(entry: &StoredTestEntry) -> Self {
        Self {
            number: entry.number,
            ended: entry.ended,
            info: entry.info.clone(),
        }
    }

    /// In the order of submission. Older releases did not number the tests, so the time
    /// comes first.
    fn place(&self) -> (&str, u64, &str) {
        (&self.info.created_at, self.number, &self.info.id.0)
    }
}

/// Without the list, an agent may be busy for a minute more when a test begins.
/// That is no reason not to start.
fn unwanted(path: &Path) -> Vec<String> {
    match fs::read_to_string(path) {
        Ok(ids) => ids.lines().map(String::from).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            tracing::warn!(
                "cannot read {}, which tests were cancelled twice: {e}",
                path.display()
            );
            Vec::new()
        }
    }
}

/// Without them, this leader goes by the time of its tests until the next one.
fn uses(path: &Path) -> BTreeMap<String, String> {
    let read = match fs::read(path) {
        Ok(json) => serde_json::from_slice(&json).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.to_string()),
    };
    read.unwrap_or_else(|e| {
        tracing::warn!(
            "cannot read {}, by which IDs agents know their use: {e}",
            path.display()
        );
        BTreeMap::new()
    })
}

/// The files with tests in a directory, and what is in them. Each is read when it is its
/// turn: a test can be as large as its plugin, and there can be many.
fn stored(
    dir: &Path,
) -> std::io::Result<impl Iterator<Item = (PathBuf, std::io::Result<StoredTestEntry>)>> {
    let mut paths = Vec::new();
    for file in fs::read_dir(dir)? {
        paths.push(file?.path());
    }
    Ok(paths.into_iter().filter_map(|path| {
        let name = path.file_name().and_then(|name| name.to_str());
        let id = name.and_then(|name| name.strip_suffix(".json"));
        let id = id.filter(|id| id.starts_with("t-"))?.to_string();
        let entry = read_entry(&path).and_then(|entry| {
            // The ID is what later becomes a path.
            if entry.info.id.0 != id {
                let why = format!("it contains a test with the ID {:?}", entry.info.id.0);
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, why));
            }
            Ok(entry)
        });
        Some((path, entry))
    }))
}

/// The tests in this directory that have not ended, in no order. This is for others than
/// the leader that uses it, and changes nothing.
pub fn unfinished(dir: &Path) -> std::io::Result<Vec<TestInfo>> {
    let tests = stored(dir)?.filter_map(|(_, entry)| entry.ok());
    let open = tests.filter(|entry| !entry.info.status.is_final());
    Ok(open.map(|entry| entry.info).collect())
}

impl ResultStore {
    /// Open or create a result store at the given directory. A file in it that
    /// cannot be read is reported and left alone.
    pub fn open(dir: impl Into<PathBuf>, max_results: usize) -> std::io::Result<Self> {
        let dir = dir.into();
        let mut new = fs::DirBuilder::new();
        new.recursive(true).mode(0o700).create(&dir)?;
        close_to_others(&dir)?;
        let mut index = Vec::new();
        for (path, entry) in stored(&dir)? {
            match entry {
                Ok(mut entry) => {
                    // Releases up to 0.1.36 stored them.
                    if entry.config.withhold_secrets() {
                        if let Err(e) = write_entry(&path, &entry) {
                            tracing::error!("cannot remove the password from {path:?}: {e}");
                        }
                    }
                    index.push(Known::new(&entry));
                }
                Err(e) => tracing::error!("cannot read the stored test {path:?}: {e}"),
            }
        }
        index.sort_by(|a, b| a.place().cmp(&b.place()));
        let leader_id = leader_id(&dir)?;
        let unwanted = unwanted(&dir.join(UNWANTED));
        let uses = uses(&dir.join(USES));
        let complete_since = match fs::read_to_string(dir.join(COMPLETE_SINCE)) {
            Ok(time) => time,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Older releases have only removed the oldest ones.
                let started = index.iter().filter_map(|t| t.info.started_at.clone());
                started
                    .min()
                    .unwrap_or_else(|| timestamp(SystemTime::now()))
            }
            Err(e) => return Err(e),
        };
        Ok(Self {
            complete_since,
            dir,
            max_results,
            index,
            leader_id,
            unwanted,
            uses,
        })
    }

    /// All tests that have ended after this [`timestamp`] are stored here.
    pub fn complete_since(&self) -> &str {
        &self.complete_since
    }

    /// IDs of tests that somebody has cancelled twice. An agent that could not be
    /// told may still wait for the last requests of one, whatever has become of
    /// this leader meanwhile.
    pub fn unwanted(&self) -> &[String] {
        &self.unwanted
    }

    /// If they cannot be stored, they are forgotten when the leader ends.
    pub fn set_unwanted(&mut self, ids: Vec<String>) {
        if ids == self.unwanted {
            return;
        }
        if let Err(e) = atomic_write(&self.dir.join(UNWANTED), ids.join("\n").as_bytes()) {
            tracing::warn!("cannot store which tests were cancelled twice: {e}");
        }
        self.unwanted = ids;
    }

    /// The ID of the last use by this leader for the address of each agent, if it is known.
    pub fn uses(&self) -> &BTreeMap<String, String> {
        &self.uses
    }

    /// If they cannot be stored, none is known when the leader is started again.
    pub fn set_uses(&mut self, uses: BTreeMap<String, String>) {
        if uses == self.uses {
            return;
        }
        let path = self.dir.join(USES);
        let json = serde_json::to_vec(&uses).expect("only text");
        if let Err(e) = atomic_write(&path, &json) {
            tracing::warn!("cannot store by which IDs agents know their use: {e}");
            // With an old one, this leader would not recognize its own use.
            let _ = fs::remove_file(&path);
        }
        self.uses = uses;
    }

    /// By which agents recognize the leader that uses this directory, also after
    /// a restart.
    pub fn leader_id(&self) -> &str {
        &self.leader_id
    }

    /// All stored tests in the order of submission.
    pub fn list(&self) -> Vec<TestInfo> {
        self.index.iter().map(|t| t.info.clone()).collect()
    }

    pub fn info(&self, id: &TestId) -> Option<&TestInfo> {
        let mut all = self.index.iter().map(|t| &t.info);
        all.find(|i| i.id == *id)
    }

    /// A number for the next test.
    pub fn next_number(&self) -> u64 {
        self.index.iter().map(|t| t.number + 1).max().unwrap_or(1)
    }

    /// A number for the next test that [ends](StoredTestEntry::ended).
    pub fn next_end(&self) -> u64 {
        let ended = self.index.iter().filter_map(|t| t.ended);
        ended.max().map_or(1, |n| n + 1)
    }

    /// Save a test entry (metadata + configuration + optional result) to disk. When this
    /// returns, it survives a crash of the machine.
    pub fn save(&mut self, entry: &StoredTestEntry) -> std::io::Result<()> {
        write_entry(&self.entry_path(&entry.info.id), entry)?;
        let known = Known::new(entry);
        match self.index.iter_mut().find(|t| t.info.id == entry.info.id) {
            Some(old) => *old = known,
            None => self.index.push(known),
        }
        self.prune();
        Ok(())
    }

    /// Remove a test if it is stored as one that is still to be run.
    pub fn forget_queued(&mut self, id: &TestId) -> std::io::Result<()> {
        let is_it = |t: &Known| t.info.id == *id && t.info.status == TestStatus::Queued;
        if !self.index.iter().any(is_it) {
            return Ok(());
        }
        match fs::remove_file(self.entry_path(id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => self.index.retain(|t| !is_it(t)),
        }
        // Without this, the file could be back after a crash of the machine.
        match fs::File::open(&self.dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            dir => dir?.sync_all(),
        }
    }

    /// Load a single test entry by ID.
    pub fn load_entry(&self, id: &TestId) -> Option<StoredTestEntry> {
        // An ID comes from a client. Only a known one may become a path.
        self.info(id)?;
        read_entry(&self.entry_path(id))
            .map_err(|e| tracing::error!("cannot read the stored test {id}: {e}"))
            .ok()
    }

    fn entry_path(&self, id: &TestId) -> PathBuf {
        self.dir.join(format!("{}.json", id.0))
    }

    /// Remove the finished tests in excess of the maximum.
    fn prune(&mut self) {
        let is_final = |t: &&Known| t.info.status.is_final();
        let mut finished: Vec<_> = self.index.iter().filter(is_final).collect();
        // One that has run for a day was submitted long before those that were cancelled
        // meanwhile, but its result is the latest. Older releases only stored the time.
        finished.sort_by_cached_key(|t| (t.ended, t.info.completed_at.clone()));
        let old = in_excess(finished.iter().map(|t| &t.info), self.max_results);
        self.forget_until(&old);
        for id in &old {
            if let Err(e) = fs::remove_file(self.entry_path(id)) {
                tracing::warn!("cannot remove the old test {id}: {e}");
            }
        }
        self.index.retain(|t| !old.contains(&t.info.id));
    }

    /// These tests are about to be removed.
    fn forget_until(&mut self, old: &HashSet<TestId>) {
        let old = self.index.iter().filter(|t| old.contains(&t.info.id));
        let ends = old.filter_map(|t| t.info.completed_at.as_ref());
        let Some(end) = ends.max().filter(|end| **end > self.complete_since) else {
            return;
        };
        self.complete_since = end.clone();
        let path = self.dir.join(COMPLETE_SINCE);
        if let Err(e) = atomic_write(&path, self.complete_since.as_bytes()) {
            tracing::warn!("cannot store since when all tests are there: {e}");
        }
    }
}

/// Which of these tests, in the order in which they ended, have to go so that `max` are
/// left. It is always the first one of whoever has the most, so many tests of one person do
/// not push out the results of those who have fewer. Those without an owner count as those
/// of one more person.
pub(crate) fn in_excess<'a>(
    finished: impl Iterator<Item = &'a TestInfo>,
    max: usize,
) -> HashSet<TestId> {
    let finished: Vec<_> = finished.collect();
    let mut owners: Vec<(Option<&Who>, VecDeque<usize>)> = Vec::new();
    for (age, info) in finished.iter().enumerate() {
        let owner = info.submitted_by.as_ref();
        let is_theirs = |other: Option<&Who>| match (owner, other) {
            (Some(owner), Some(other)) => owner.is(other),
            (owner, other) => owner.is_none() && other.is_none(),
        };
        match owners.iter_mut().find(|(other, _)| is_theirs(*other)) {
            Some((_, tests)) => tests.push_back(age),
            None => owners.push((owner, [age].into())),
        }
    }
    let next = |_| {
        let all = owners.iter_mut().map(|(_, tests)| tests);
        // Of two with the same number, the one with the older test.
        let most = all.max_by_key(|tests| (tests.len(), Reverse(tests.front().copied())))?;
        Some(finished[most.pop_front()?].id.clone())
    };
    (max..finished.len()).filter_map(next).collect()
}

/// Read the leader's ID, or make one up when the directory is new.
fn leader_id(dir: &Path) -> std::io::Result<String> {
    let path = dir.join("leader-id");
    match fs::read_to_string(&path) {
        Ok(id) if id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()) => return Ok(id),
        Ok(_) => tracing::warn!("{path:?} is damaged, using a new leader ID"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let id = random_id();
    atomic_write(&path, id.as_bytes())?;
    Ok(id)
}

/// Take permissions away from what older releases have made. The directory only
/// if there is nothing else in it that others can use. One without tests, or one that
/// this release has used before, is as the operator wants it. Older releases left no
/// leader ID.
fn close_to_others(dir: &Path) -> std::io::Result<()> {
    let (mut has_tests, mut is_shared) = (false, false);
    let is_known = dir.join("leader-id").exists();
    for file in fs::read_dir(dir)? {
        let file = file?;
        let name = file.file_name();
        let name = name.to_str().unwrap_or_default();
        let (stem, extension) = name.rsplit_once('.').unwrap_or((name, ""));
        let is_ours = matches!(stem, "leader-id" | "index" | UNWANTED) || stem.starts_with("t-");
        let is_ours = is_ours && matches!(extension, "" | "json" | "tmp");
        if is_ours && file.file_type()?.is_file() {
            restrict(&file.path(), 0o600);
        }
        has_tests |= is_ours;
        // This release may have put the list of users and other files there already.
        is_shared |= !is_ours && file.metadata()?.permissions().mode() & 0o077 != 0;
    }
    let is_public = fs::metadata(dir)?.permissions().mode() & 0o1000 != 0;
    if has_tests && !is_shared && !is_known && !is_public {
        restrict(dir, 0o700);
    }
    Ok(())
}

fn restrict(path: &Path, allowed: u32) {
    let restricted = fs::metadata(path).and_then(|file| {
        let mode = file.permissions().mode() & 0o7777;
        match mode & !allowed {
            0 => Ok(()),
            _ => {
                fs::set_permissions(path, fs::Permissions::from_mode(mode & allowed))?;
                let new = mode & allowed;
                tracing::info!("changed the mode of {path:?} from {mode:o} to {new:o}");
                Ok(())
            }
        }
    });
    if let Err(e) = restricted {
        tracing::warn!("other users may be able to read {path:?}, as its mode stays: {e}");
    }
}

fn read_entry(path: &Path) -> std::io::Result<StoredTestEntry> {
    let mut entry: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
    // Releases up to 0.1.36 called it `spec`, and had another format.
    if let Some(old) = entry.get_mut("spec").map(serde_json::Value::take) {
        // Without the reason, which could repeat a password.
        let config = old_format::read_test(&old)
            .map_err(|_| std::io::Error::other("`spec` is not a test of an older release"))?;
        entry["config"] = serde_json::to_value(config)?;
    }
    let mut entry: StoredTestEntry = serde_json::from_value(entry)?;
    // They did not store this one.
    if entry.info.plugin_sha256.is_none() {
        entry.info.plugin_sha256 = plugin_sha256(&entry.config);
    }
    Ok(entry)
}

fn write_entry(path: &Path, entry: &StoredTestEntry) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(entry)
        .map_err(|e| std::io::Error::other(format!("serialize: {e}")))?;
    atomic_write(path, json.as_bytes())
}

/// Replace a file so that it has either the old or the new content, whatever
/// happens meanwhile.
fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    // One that is left from a crash may have other permissions.
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut new = fs::OpenOptions::new();
    let mut file = new.write(true).create_new(true).mode(0o600).open(&tmp)?;
    let mut replace = || {
        file.write_all(data)?;
        // Otherwise the new name can reach the disk before the data.
        file.sync_all()?;
        fs::rename(&tmp, path)
    };
    replace().inspect_err(|_| {
        // On a full disk, others need the space.
        let _ = fs::remove_file(&tmp);
    })?;
    if let Some(dir) = path.parent() {
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn make_info(id: &str, status: TestStatus) -> TestInfo {
        TestInfo {
            status,
            // For all from the same second.
            created_at: "2026-01-02T03:04:05Z".into(),
            ..TestInfo::queued(TestId(id.into()), "test".into())
        }
    }

    fn make_config() -> TestConfig {
        serde_json::from_value(serde_json::json!({
            "targets": ["http://localhost"],
            "duration": "10s",
            "rate": { "type": "Static", "rps": 100.0 },
        }))
        .unwrap()
    }

    pub fn entry(number: u64, status: TestStatus) -> StoredTestEntry {
        StoredTestEntry {
            info: make_info(&format!("t-{number}"), status),
            config: make_config(),
            result: None,
            number,
            ended: None,
        }
    }

    fn ids(store: &ResultStore) -> Vec<String> {
        store.list().into_iter().map(|i| i.id.0).collect()
    }

    #[test]
    fn a_store_knows_since_when_it_is_complete() {
        let dir = tempfile::tempdir().unwrap();
        let before = timestamp(SystemTime::now());
        let mut store = ResultStore::open(dir.path(), 3).unwrap();
        let opened = store.complete_since().to_string();
        assert!(before <= opened && opened <= timestamp(SystemTime::now()));
        let ends = |number| format!("2300-01-0{number}T01:00:00Z");
        let ended = |number, owner| {
            let mut test = entry(number, TestStatus::Completed);
            test.info.submitted_by = Some(who(owner));
            test.info.started_at = Some(format!("2300-01-0{number}T00:00:00Z"));
            test.info.completed_at = Some(ends(number));
            test
        };
        for (number, owner, since, left) in [
            (1, "olga", &opened, "t-1"),
            (2, "ann", &opened, "t-1 t-2"),
            (3, "ann", &opened, "t-1 t-2 t-3"),
            // The oldest one that is left is older.
            (4, "ann", &ends(2), "t-1 t-3 t-4"),
            (5, "bob", &ends(3), "t-1 t-4 t-5"),
            // Those after it have been removed before.
            (6, "carl", &ends(3), "t-4 t-5 t-6"),
        ] {
            store.save(&ended(number, owner)).unwrap();
            assert_eq!(store.complete_since(), since);
            assert_eq!(ids(&store).join(" "), left);
            if number == 3 {
                // Nothing has been removed yet, for all that is known.
                let store = ResultStore::open(dir.path(), 3).unwrap();
                assert_eq!(store.complete_since(), "2300-01-01T00:00:00Z");
            }
        }
        // With a lower limit, several go at once.
        let mut store = ResultStore::open(dir.path(), 1).unwrap();
        assert_eq!(store.complete_since(), ends(3));
        store.save(&ended(7, "ann")).unwrap();
        assert_eq!(ids(&store), ["t-7"]);
        assert_eq!(store.complete_since(), ends(6));
    }

    #[test]
    fn round_trip_save_load() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ResultStore::open(dir.path(), 100).unwrap();
        let mut test = entry(1, TestStatus::Completed);
        test.result = Some(StoredTestResult {
            total_requests: 1000,
            latency_p99_ms: Some(10.0),
            ..Default::default()
        });
        store.save(&test).unwrap();
        assert_eq!(ids(&store), ["t-1"]);
        let loaded = store.load_entry(&test.info.id).unwrap();
        assert_eq!(loaded.result, test.result);
        assert!(store.load_entry(&TestId("../t-1".into())).is_none());
    }

    fn node_with_drops(backpressure_drops: u64) -> NodeOutcome {
        NodeOutcome {
            id: netanvil_types::NodeId("a".into()),
            addr: String::new(),
            certificate: None,
            status: NodeStatus::Completed,
            error: None,
            warnings: Vec::new(),
            target_rps: 0.0,
            result: netanvil_proto::cluster::NodeResult {
                saturation: netanvil_types::SaturationInfo {
                    backpressure_drops,
                    ..Default::default()
                },
                ..Default::default()
            },
        }
    }

    /// Some result of a test.
    pub fn distributed() -> DistributedTestResult {
        let mut histograms = netanvil_metrics::LatencyHistograms::default();
        let (response, service) = (&mut histograms.response_time, &mut histograms.service_time);
        response.record_n(20_000_000, 90).unwrap();
        service.record_n(10_000_000, 90).unwrap();
        DistributedTestResult {
            duration: std::time::Duration::from_secs(10),
            counts: netanvil_types::Counts {
                requests: 97,
                errors: 7,
                timeouts: 4,
                unanswered: 5,
                in_flight_drops: 11,
                generator_errors: 2,
                connection_wait_ns: 97 * 1_500_000,
                fast_open: FastOpenCounts {
                    accepted: 3,
                    lost: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
            abandoned_requests: 1,
            packets: Default::default(),
            histograms,
            header_counts: HeaderCounts::new(),
            nodes: [2, 3].map(node_with_drops).into(),
            cancelled: false,
            error: None,
            rate_warnings: Vec::new(),
        }
    }

    #[test]
    fn each_agent_has_its_own_worst_workers() {
        let mut result = distributed();
        // As from an agent of an older release.
        let info = &mut result.nodes[0].result.saturation;
        info.workers_behind = Some(0);
        let mut old = serde_json::to_value(&*info).unwrap();
        for new in ["workers_behind", "only_some_workers_behind"] {
            assert!(old.as_object_mut().unwrap().remove(new).is_some());
        }
        *info = serde_json::from_value(old).unwrap();
        let worst = netanvil_types::WorkerDrops {
            worker: 5,
            cpu: None,
            requests_due: 9,
            backpressure_drops: 3,
        };
        let saturation = &mut result.nodes[1].result.saturation;
        saturation.workers_behind = Some(1);
        saturation.worst_workers = vec![worst.clone()];
        let stored = StoredTestResult::from_distributed(&result, &[]);
        let nodes = stored.nodes.iter();
        let workers: Vec<_> = nodes
            .map(|n| (n.workers_behind, n.worst_workers.clone()))
            .collect();
        // Nothing is known about the first.
        assert_eq!(workers, [(None, vec![]), (Some(1), vec![worst])]);
        assert_eq!(stored.nodes[0].only_some_workers_behind, None);
    }

    #[test]
    fn warnings_about_the_rate_are_notes_of_the_verdict() {
        let mut result = distributed();
        let notes = |r: &DistributedTestResult| {
            let stored = StoredTestResult::from_distributed(r, &[]);
            stored.verdict.unwrap().notes
        };
        let mut expected = notes(&result);
        result.rate_warnings = vec!["the signal is gone".into()];
        expected.extend(result.rate_warnings.clone());
        assert_eq!(notes(&result), expected);
    }

    /// Every criterion is about the value that it names.
    #[test]
    fn criteria_are_compared_with_the_values_of_the_result() {
        let criteria: Vec<Criterion> = [
            "latency-p50 < 1",
            "service-time-p50 < 1",
            "rps < 1",
            "failed-requests < 1",
            "timeouts < 1",
            "dropped-requests < 1",
            "abandoned-requests < 1",
            "generator-errors < 1",
            "error-rate < 1",
        ]
        .map(|text| text.parse().unwrap())
        .into();
        let stored = StoredTestResult::from_distributed(&distributed(), &criteria);
        // The same as in the fields.
        assert_eq!((stored.total_requests, stored.total_errors), (97, 7));
        assert_eq!(
            (stored.timeouts, stored.generator_errors),
            (Some(4), Some(2))
        );
        assert_eq!(
            (stored.in_flight_drops, stored.abandoned_requests),
            (Some(11), Some(1))
        );
        assert_eq!(stored.connection_wait_mean_ms, Some(1.5));
        let fast_open = stored.tcp_fast_open.unwrap();
        assert_eq!((fast_open.accepted, fast_open.lost), (3, 1));
        assert_eq!(stored.unanswered, Some(5 + 11 + 1));
        let verdict = stored.verdict.unwrap();
        let actual: Vec<_> = verdict.criteria[1..]
            .iter()
            .map(|c| c.actual.unwrap())
            .collect();
        let near = |actual: f64, expected: f64| (actual - expected).abs() < 0.1;
        assert!(near(actual[0], 20.0) && near(actual[1], 10.0), "{actual:?}");
        assert_eq!(actual[2..8], [9.7, 26.0, 4.0, 11.0, 1.0, 2.0]);
        assert_eq!(actual[8], 2600.0 / 116.0);
        assert_eq!(verdict.failures.backpressure_drops, 5);

        let criteria = ["latency-p95 < 1".parse().unwrap()];
        let stored = StoredTestResult::from_distributed(&distributed(), &criteria);
        let verdict = stored.verdict.unwrap();
        // More than 5% have no answer.
        assert_eq!(verdict.criteria[1].actual, None);
    }

    /// Those of all agents, whether they timed out, were not sent or were abandoned.
    #[test]
    fn requests_without_an_answer_count_as_slower() {
        let mut result = distributed();
        let response = &mut result.histograms.response_time;
        response.reset();
        response.record_n(20_000_000, 85).unwrap();
        response.record_n(500_000_000, 5).unwrap();
        let criteria = ["latency-p80 < 100".parse().unwrap()];
        let stored = StoredTestResult::from_distributed(&result, &criteria);
        let judged = &stored.verdict.unwrap().criteria[1];
        // The 86th of 90 answered and 17 others.
        assert!((judged.actual.unwrap() - 500.0).abs() < 1.0, "{judged}");
        assert_eq!((judged.met, judged.unanswered), (false, Some(17)));
    }

    #[test]
    fn only_a_complete_test_can_pass() {
        let passed = |edit: fn(&mut DistributedTestResult)| {
            let mut result = distributed();
            edit(&mut result);
            let verdict = StoredTestResult::from_distributed(&result, &[]).verdict;
            verdict.unwrap().passed
        };
        assert!(passed(|_| {}));
        assert!(!passed(|r| r.error = Some("lost an agent".into())));
        assert!(!passed(|r| r.cancelled = true));
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn only_the_leader_can_read_the_tests() {
        let outer = tempfile::tempdir().unwrap();
        let dir = outer.path().join("results");
        let mut store = ResultStore::open(&dir, 10).unwrap();
        store.save(&entry(1, TestStatus::Queued)).unwrap();
        let files = ["t-1.json", "leader-id"].map(|name| dir.join(name));
        let modes = |dir: &Path| (mode(dir), mode(&files[0]), mode(&files[1]));
        assert_eq!(modes(&dir), (0o700, 0o600, 0o600));

        // As older releases have left them, which had no leader ID.
        let open = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode));
        let open_all = || {
            open(&dir, 0o755).unwrap();
            open(&files[0], 0o644).unwrap();
            fs::remove_file(&files[1]).unwrap();
        };
        open_all();
        let tmp = dir.join("t-1.tmp");
        fs::write(&tmp, "").unwrap();
        open(&tmp, 0o644).unwrap();
        let mut store = ResultStore::open(&dir, 10).unwrap();
        assert_eq!(modes(&dir), (0o700, 0o600, 0o600));
        open(&tmp, 0o644).unwrap();
        store.save(&entry(1, TestStatus::Completed)).unwrap();
        assert_eq!(mode(&files[0]), 0o600);
        // The first user is added before this release is started for the first time.
        let add_user = |dir: &Path| {
            fs::write(dir.join("users.json"), "{}").unwrap();
            open(&dir.join("users.json"), 0o600).unwrap();
        };
        add_user(&dir);
        open_all();
        ResultStore::open(&dir, 10).unwrap();
        assert_eq!(modes(&dir), (0o700, 0o600, 0o600));

        // The operator has made it like this.
        let empty = outer.path().join("empty");
        fs::create_dir(&empty).unwrap();
        open(&empty, 0o750).unwrap();
        add_user(&empty);
        for _ in 0..2 {
            let mut store = ResultStore::open(&empty, 10).unwrap();
            store.save(&entry(1, TestStatus::Queued)).unwrap();
            assert_eq!(mode(&empty), 0o750);
        }

        // Others may need to get at their files.
        let other = dir.join("notes.txt");
        fs::write(&other, "").unwrap();
        open(&other, 0o644).unwrap();
        open_all();
        ResultStore::open(&dir, 10).unwrap();
        assert_eq!(modes(&dir), (0o755, 0o600, 0o600));
        assert_eq!(mode(&other), 0o644);
    }

    #[test]
    fn passwords_that_older_releases_have_stored_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        drop(ResultStore::open(dir.path(), 10).unwrap());
        for (number, status) in [(1, TestStatus::Completed), (2, TestStatus::Queued)] {
            let mut entry = entry(number, status);
            entry.config.targets = vec!["redis://:c2VjcmV0@a:1".into()];
            entry.result = Some(StoredTestResult {
                total_requests: 5,
                ..Default::default()
            });
            let file = dir.path().join(format!("t-{number}.json"));
            fs::write(file, serde_json::to_string(&entry).unwrap()).unwrap();
        }
        let store = ResultStore::open(dir.path(), 10).unwrap();
        for id in ["t-1", "t-2"] {
            let text = fs::read_to_string(dir.path().join(format!("{id}.json"))).unwrap();
            assert!(!text.contains("c2VjcmV0"), "{text}");
            let mut entry = store.load_entry(&TestId(id.into())).unwrap();
            assert!(entry.config.lacks_secrets());
            assert_eq!(entry.result.unwrap().total_requests, 5);
        }
    }

    #[test]
    fn the_oldest_finished_tests_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ResultStore::open(dir.path(), 2).unwrap();
        store.save(&entry(0, TestStatus::Queued)).unwrap();
        for i in 1..5 {
            store.save(&entry(i, TestStatus::Completed)).unwrap();
        }
        assert_eq!(ids(&store), ["t-0", "t-3", "t-4"]);
        assert!(!dir.path().join("t-1.json").exists());
        assert_eq!(ids(&ResultStore::open(dir.path(), 2).unwrap()), ids(&store));
    }

    fn who(name: &str) -> Who {
        Who {
            name: name.parse().unwrap(),
            user: None,
            serial: "01".parse().unwrap(),
        }
    }

    /// A test of somebody, or of nobody (`-`), that has ended at this second.
    fn finished(number: usize, owner: &str, second: usize) -> StoredTestEntry {
        let mut entry = entry(number as u64, TestStatus::Cancelled);
        entry.info.submitted_by = (owner != "-").then(|| who(owner));
        entry.info.completed_at = Some(format!("2026-01-02T03:04:{second:02}Z"));
        entry
    }

    #[test]
    fn whoever_has_the_most_results_loses_the_oldest_one() {
        for (owners, max, expected) in [
            ("ann ann ann", 3, ""),
            ("ann ann ann", 0, "t-0 t-1 t-2"),
            ("", 1, ""),
            // Many of one do nothing to others, whenever they come.
            ("olga ci ci ci ci ci", 3, "t-1 t-2 t-3"),
            ("ci ci ci ci olga ci", 3, "t-0 t-1 t-2"),
            // With the same number, the oldest one of all.
            ("ann bob ann bob", 3, "t-0"),
            ("ann bob ann bob", 2, "t-0 t-1"),
            ("ann bob bob ann", 3, "t-0"),
            ("ann bob bob ann", 1, "t-0 t-1 t-2"),
            // Nobody is somebody, too.
            ("- - - ann", 3, "t-0"),
            ("ann - - -", 3, "t-1"),
            ("- ann ann ann", 2, "t-1 t-2"),
            ("ann - bob", 2, "t-0"),
        ] {
            let all = owners.split_whitespace().enumerate();
            let all: Vec<_> = all.map(|(i, owner)| finished(i, owner, i).info).collect();
            let gone = in_excess(all.iter(), max);
            let mut gone: Vec<_> = gone.iter().map(|id| id.0.as_str()).collect();
            gone.sort();
            assert_eq!(gone.join(" "), expected, "{owners}, {max}");
        }
    }

    /// A new certificate makes no new person.
    #[test]
    fn the_name_says_whose_results_they_are() {
        let mut all = [0, 1, 2].map(|i| finished(i, "ann", i).info);
        all[0].submitted_by = Some(who("olga"));
        all[2].submitted_by.as_mut().unwrap().serial = "02".parse().unwrap();
        assert_eq!(in_excess(all.iter(), 2), [all[1].id.clone()].into());
    }

    /// Unless there is a list with users: somebody else can have the same name later.
    #[test]
    fn the_id_of_a_user_says_whose_results_they_are() {
        let mut all = [0, 1, 2, 3].map(|i| finished(i, "ann", i).info);
        for (info, user) in all.iter_mut().zip([None, Some("1"), Some("2"), Some("2")]) {
            info.submitted_by.as_mut().unwrap().user = user.map(String::from);
        }
        assert_eq!(in_excess(all.iter(), 3), [all[2].id.clone()].into());
        assert_eq!(
            in_excess(all.iter(), 2),
            [0, 2].map(|i| all[i].id.clone()).into()
        );
    }

    /// Otherwise the largest tests of all users would be in the memory together.
    #[test]
    fn stored_tests_are_read_one_after_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ResultStore::open(dir.path(), 10).unwrap();
        for number in 1..=3 {
            store.save(&entry(number, TestStatus::Completed)).unwrap();
        }
        let mut all = stored(dir.path()).unwrap();
        assert!(all.next().unwrap().1.is_ok());
        for number in 1..=3 {
            fs::remove_file(dir.path().join(format!("t-{number}.json"))).unwrap();
        }
        let others: Vec<_> = all.map(|(_, entry)| entry.is_ok()).collect();
        assert_eq!(others, [false, false]);
    }

    /// Whoever removes a user wants to know which tests of hers are still there.
    #[test]
    fn others_can_look_at_tests_that_have_not_ended() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ResultStore::open(dir.path(), 10).unwrap();
        use TestStatus::*;
        for (number, status) in [
            (1, Queued),
            (2, Running),
            (3, Completed),
            (4, Failed),
            (5, Cancelled),
        ] {
            store.save(&entry(number, status)).unwrap();
        }
        fs::write(dir.path().join("t-6.json"), "{ \"info\":").unwrap();
        fs::copy(dir.path().join("t-1.json"), dir.path().join("t-7.json")).unwrap();
        fs::write(dir.path().join("users.json"), "{}").unwrap();
        let files = || {
            let files = fs::read_dir(dir.path()).unwrap().map(|file| file.unwrap());
            let files = files.map(|file| (file.path(), fs::read(file.path()).unwrap()));
            files.collect::<std::collections::BTreeMap<_, _>>()
        };
        let before = files();
        let mut open = unfinished(dir.path()).unwrap();
        open.sort_by(|a, b| a.id.0.cmp(&b.id.0));
        let open: Vec<_> = open
            .into_iter()
            .map(|info| (info.id.0, info.status))
            .collect();
        assert_eq!(open, [("t-1".into(), Queued), ("t-2".into(), Running)]);
        assert!(files() == before, "a file has changed");
        assert!(unfinished(&dir.path().join("missing")).is_err());
    }

    /// Whoever cancels others while it runs does not lose what it has found.
    #[test]
    fn the_latest_result_is_that_of_the_test_that_ended_last() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ResultStore::open(dir.path(), 2).unwrap();
        let mut long = finished(0, "ann", 0);
        long.info.status = TestStatus::Running;
        store.save(&long).unwrap();
        for i in 1..5 {
            store.save(&finished(i, "ann", i)).unwrap();
        }
        store.save(&finished(0, "ann", 5)).unwrap();
        assert_eq!(ids(&store), ["t-0", "t-4"]);
        let files = [0, 1, 2, 3, 4].map(|i| dir.path().join(format!("t-{i}.json")).exists());
        assert_eq!(files, [true, false, false, false, true]);
    }

    /// If the clock was ahead for a while, all later tests would seem to be older.
    #[test]
    fn a_wrong_clock_does_not_remove_the_latest_results() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ResultStore::open(dir.path(), 3).unwrap();
        for i in 1..=2 {
            // Older releases did not store in which order they ended.
            store.save(&finished(i, "ann", 50 + i)).unwrap();
        }
        for (i, year) in [(3, 2036), (4, 2036), (5, 2026), (6, 2026)] {
            let mut entry = finished(i, "ann", 1);
            entry.info.completed_at = Some(format!("{year}-01-02T03:04:01Z"));
            entry.ended = Some(store.next_end());
            store.save(&entry).unwrap();
            let latest = [i - 2, i - 1, i].map(|i| format!("t-{i}"));
            assert_eq!(ids(&store), latest);
        }
        drop(store);
        let store = ResultStore::open(dir.path(), 1).unwrap();
        assert_eq!(ids(&store), ["t-4", "t-5", "t-6"]);
    }

    #[test]
    fn one_unreadable_file_does_not_hide_the_other_tests() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ResultStore::open(dir.path(), 100).unwrap();
        for i in (1..12).rev() {
            store.save(&entry(i, TestStatus::Queued)).unwrap();
        }
        fs::write(dir.path().join("t-5.json"), "{ \"info\":").unwrap();
        // What releases with a separate index have left behind.
        fs::write(dir.path().join("index.json"), "garbage").unwrap();
        let again = ResultStore::open(dir.path(), 100).unwrap();
        let expected: Vec<_> = (1..12)
            .filter(|i| *i != 5)
            .map(|i| format!("t-{i}"))
            .collect();
        assert_eq!(ids(&again), expected);
        assert_eq!(again.next_number(), 12);
        assert!(dir.path().join("t-5.json").exists(), "kept for inspection");
    }

    /// The ID in a file is used to find it again and to remove it.
    #[test]
    fn a_file_is_ignored_if_it_does_not_contain_the_test_it_is_named_after() {
        let outer = tempfile::tempdir().unwrap();
        let victim = outer.path().join("t-victim.json");
        fs::write(&victim, "{}").unwrap();
        let dir = outer.path().join("results");
        drop(ResultStore::open(&dir, 1).unwrap());
        for (name, id) in [("t-1", "../t-victim"), ("t-2", "t-3")] {
            let mut entry = entry(1, TestStatus::Completed);
            entry.info.id = TestId(id.into());
            let json = serde_json::to_string(&entry).unwrap();
            fs::write(dir.join(format!("{name}.json")), json).unwrap();
        }
        let mut store = ResultStore::open(&dir, 1).unwrap();
        assert_eq!(ids(&store), [""; 0]);
        for i in 4..7 {
            store.save(&entry(i, TestStatus::Completed)).unwrap();
        }
        assert_eq!(ids(&store), ["t-6"]);
        assert!(victim.exists());
        assert!(dir.join("t-1.json").exists() && dir.join("t-2.json").exists());
    }

    #[test]
    fn a_file_is_replaced_and_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ResultStore::open(dir.path(), 10).unwrap();
        store.save(&entry(1, TestStatus::Running)).unwrap();
        // Another name for the old file. What happens to it would be visible
        // after a crash.
        let old = dir.path().join("old");
        fs::hard_link(dir.path().join("t-1.json"), &old).unwrap();
        store.save(&entry(1, TestStatus::Completed)).unwrap();
        assert_eq!(read_entry(&old).unwrap().info.status, TestStatus::Running);
        let new = store.load_entry(&TestId("t-1".into())).unwrap();
        assert_eq!(new.info.status, TestStatus::Completed);
    }

    #[test]
    fn a_failed_write_leaves_the_old_file_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t-1.json");
        fs::create_dir(&path).unwrap();
        assert!(atomic_write(&path, b"new").is_err());
        let files = fs::read_dir(dir.path()).unwrap();
        assert_eq!(files.count(), 1);
    }

    #[test]
    fn only_a_queued_test_can_be_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ResultStore::open(dir.path(), 10).unwrap();
        store.save(&entry(1, TestStatus::Queued)).unwrap();
        store.save(&entry(2, TestStatus::Running)).unwrap();
        for id in ["t-1", "t-2", "t-3"] {
            store.forget_queued(&TestId(id.into())).unwrap();
        }
        assert_eq!(ids(&store), ["t-2"]);
        assert_eq!(ids(&ResultStore::open(dir.path(), 10).unwrap()), ["t-2"]);
    }

    #[test]
    fn a_damaged_list_of_unwanted_tests_does_not_hide_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let open = || ResultStore::open(dir.path(), 10).unwrap();
        let ids = vec!["t-1".to_string(), "t-2".into()];
        open().set_unwanted(ids.clone());
        assert_eq!(open().unwanted(), ids);
        std::fs::write(dir.path().join(UNWANTED), [0xff]).unwrap();
        assert!(open().unwanted().is_empty());
        std::fs::remove_file(dir.path().join(UNWANTED)).unwrap();
        std::fs::create_dir(dir.path().join(UNWANTED)).unwrap();
        assert!(open().unwanted().is_empty());
    }

    /// Not knowing an ID is better than going by an old one.
    #[test]
    fn the_ids_of_uses_are_known_or_not() {
        let dir = tempfile::tempdir().unwrap();
        let open = || ResultStore::open(dir.path(), 10).unwrap();
        let uses = |id: &str| BTreeMap::from([("a:1".to_string(), id.to_string())]);
        assert!(open().uses().is_empty());
        open().set_uses(uses("1"));
        assert_eq!(open().uses(), &uses("1"));
        let mut store = open();
        // Nothing can be written, for example because the disk is full.
        fs::create_dir(dir.path().join("last-uses.tmp")).unwrap();
        store.set_uses(uses("2"));
        assert_eq!(store.uses(), &uses("2"));
        assert!(open().uses().is_empty());
        fs::remove_dir(dir.path().join("last-uses.tmp")).unwrap();
        store.set_uses(uses("3"));
        assert_eq!(open().uses(), &uses("3"));
        fs::write(dir.path().join(USES), "[").unwrap();
        assert!(open().uses().is_empty());
    }

    #[test]
    fn the_leader_keeps_its_id() {
        let open = |dir: &Path| {
            let store = ResultStore::open(dir, 10).unwrap();
            store.leader_id().to_string()
        };
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let id = open(a.path());
        assert_eq!(open(a.path()), id);
        assert_ne!(open(b.path()), id);
        fs::write(a.path().join("leader-id"), "").unwrap();
        let new = open(a.path());
        assert_eq!((new.len(), open(a.path())), (16, new));
    }

    #[test]
    fn results_of_older_releases_can_be_read() {
        let old = r#"{"total_requests": 5, "total_errors": 0, "duration_secs": 1.0,
            "request_rate": 5.0, "error_rate": 0.0, "latency_p50_ms": 1.0,
            "latency_p90_ms": 1.0, "latency_p99_ms": 1.0, "nodes": [
              {"node_id": "a", "total_requests": 5, "total_errors": 0, "current_rps": 5.0,
               "target_rps": 5.0, "error_rate": 0.0, "latency_p50_ms": 1.0,
               "latency_p90_ms": 1.0, "latency_p99_ms": 1.0}]}"#;
        let old: StoredTestResult = serde_json::from_str(old).unwrap();
        assert_eq!(old.nodes.len(), 1);
        // What they did not record is unknown, not 0 and not healthy.
        let shown = serde_json::to_value(old).unwrap();
        for name in [
            "timeouts",
            "not_connected",
            "broken",
            "bytes_sent",
            "saturation",
        ] {
            assert!(shown[name].is_null(), "{name}: {}", shown[name]);
        }
        assert!(shown["nodes"][0]["in_flight_drops"].is_null());
        assert!(shown["nodes"][0]["workers_behind"].is_null());
    }

    /// As version 0.1.36 has written them.
    #[test]
    fn tests_of_older_releases_are_read_and_stay_as_they_are() {
        let written = include_str!("../../netanvil-types/tests/old/0.1.36.json");
        let written: serde_json::Value = serde_json::from_str(written).unwrap();
        let stored = written["stored"].as_object().unwrap();
        let dir = tempfile::tempdir().unwrap();
        for entry in stored.values() {
            let id = entry["info"]["id"].as_str().unwrap();
            fs::write(dir.path().join(format!("{id}.json")), entry.to_string()).unwrap();
        }
        let mut store = ResultStore::open(dir.path(), 100).unwrap();
        assert_eq!(store.list().len(), stored.len());
        let mut with_secret = 0;
        for (name, old) in stored {
            let id = TestId(old["info"]["id"].as_str().unwrap().into());
            let path = dir.path().join(format!("{id}.json"));
            let mut entry = store.load_entry(&id).unwrap();
            let on_disk = fs::read_to_string(&path).unwrap();
            let config = old_format::read_test(&old["spec"]).unwrap();
            if config.clone().withhold_secrets() {
                assert!(on_disk.contains("\"config\""), "{name}: {on_disk}");
                assert!(entry.config.lacks_secrets(), "{name}");
                with_secret += 1;
            } else {
                assert_eq!(on_disk, old.to_string(), "{name}");
                let read = serde_json::to_value(&entry.config).unwrap();
                assert_eq!(read, serde_json::to_value(&config).unwrap(), "{name}");
            }

            // For example when it ends.
            store.save(&entry).unwrap();
            let new: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!((new.get("spec"), new["config"].is_object()), (None, true));
            let again = store.load_entry(&id).unwrap();
            let [again, before] =
                [&again, &entry].map(|entry| serde_json::to_value(entry).unwrap());
            assert_eq!(again, before, "{name}");
        }
        assert!(with_secret > 0);
    }

    /// The log is no place for the values of a test.
    #[test]
    fn the_name_of_the_field_decides_the_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t-1.json");
        let old = serde_json::json!({
            "targets": ["http://a"], "duration": "c2VjcmV0", "rate": {"type": "Static", "rps": 1.0},
        });
        let mut stored = serde_json::to_value(entry(1, TestStatus::Completed)).unwrap();
        stored.as_object_mut().unwrap().remove("config");
        for field in ["spec", "config"] {
            let mut stored = stored.clone();
            stored[field] = old.clone();
            stored[field]["duration"] = "5s".into();
            stored[field]["num_cores"] = 3.into();
            fs::write(&path, stored.to_string()).unwrap();
            assert_eq!(read_entry(&path).is_ok(), field == "spec", "{field}");
        }
        stored["spec"] = old;
        fs::write(&path, stored.to_string()).unwrap();
        let error = read_entry(&path).unwrap_err().to_string();
        assert!(!error.contains("c2VjcmV0"), "{error}");
    }

    /// Those of development versions had the units of today, but not the names.
    #[test]
    fn manual_gains_of_a_stored_test_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t-1.json");
        let mut stored = serde_json::to_value(entry(1, TestStatus::Queued)).unwrap();
        stored.as_object_mut().unwrap().remove("config");
        let rate = |gains: serde_json::Value| {
            serde_json::json!({
                "type": "Adaptive", "bounds": {"min_rps": 1.0, "max_rps": 9.0},
                "constraints": [{"type": "Setpoint", "id": "s", "metric": "LatencyP99",
                    "target": 50.0, "gains": gains}],
            })
        };
        let old = serde_json::json!({"kp": 0.1, "ki": 0.2, "kd": 0.3});
        stored["spec"] = serde_json::json!({
            "targets": ["http://a"], "duration": "5s", "rate": rate(old.clone()),
        });
        fs::write(&path, stored.to_string()).unwrap();
        let config = serde_json::to_value(read_entry(&path).unwrap().config).unwrap();
        let new = serde_json::json!({"kp": 0.1, "ki_per_s": 0.2, "kd_s": 0.3});
        assert_eq!(config["rate"]["constraints"][0]["gains"], new);

        // In the format of today, nobody has written them.
        stored["config"] = stored["spec"].take();
        stored.as_object_mut().unwrap().remove("spec");
        fs::write(&path, stored.to_string()).unwrap();
        let error = read_entry(&path).unwrap_err().to_string();
        assert!(error.contains("unknown field `k"), "{error}");
    }

    #[test]
    fn the_assessment_is_that_of_all_nodes_together() {
        use SaturationAssessment::*;
        let waits = (WaitedForConnections, ClientSignal::TooFewConnections);
        let busy = (ClientSaturated, ClientSignal::LateStarts);
        let stored = |of_nodes: [(SaturationAssessment, ClientSignal); 2]| {
            let mut result = distributed();
            let node = result.nodes[0].clone();
            result.nodes = of_nodes
                .map(|(assessment, signal)| {
                    let mut node = node.clone();
                    node.result.saturation.assessment = assessment;
                    node.result.saturation.client_signals = vec![signal];
                    node
                })
                .into();
            let stored = StoredTestResult::from_distributed(&result, &[]);
            (stored.saturation.unwrap(), stored.client_signals)
        };
        assert_eq!(stored([waits, waits]), (waits.0, vec![waits.1]));
        assert_eq!(stored([waits, busy]), (busy.0, vec![waits.1, busy.1]));
    }
}
