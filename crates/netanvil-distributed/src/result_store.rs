//! Filesystem-backed storage for tests and their results.
//!
//! Every test is a JSON file in a directory. There is nothing else to keep in
//! step with them: the list of all tests is read from these files once, when the
//! store is opened. A file is replaced as a whole, so after a crash it has
//! either the old or the new content.
//!
//! Until a new test is accepted, its file ends in `.tmp`, as does each new content of a
//! file. Nobody knows of such a test after a crash, and the next leader removes the file.
//!
//! A test can contain credentials for its target, in headers for example. So the
//! files are only for the user who runs the leader.

mod format1;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fs;
use std::io::{BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use netanvil_proto::cluster::{random_id, MAX_AGENT_ERROR_BYTES};
use netanvil_proto::result::FORMAT_VERSION;
use netanvil_proto::ResultDocument;
use netanvil_serve::{shortened, shortened_to, timestamp, Who};
use netanvil_types::{old_format, TestConfig};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::test_info::{plugin_sha256, TestId, TestInfo, TestStatus};
use crate::tests_by_id::TestsById;

/// A complete test entry stored on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredTestEntry {
    pub info: TestInfo,
    pub config: TestConfig,
    pub result: Option<ResultDocument>,
    /// Position in the order of submission.
    #[serde(default)]
    pub number: u64,
    /// Position in the order in which tests ended. The time of that only has whole seconds,
    /// and a clock can go back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<u64>,
}

/// Why the result of a cancelled test is not complete.
pub(crate) const CANCELLED: &str = "the test was cancelled";

/// The file with the IDs of [`ResultStore::unwanted`], one in each line.
const UNWANTED: &str = "unwanted";

/// How many of them are known. An agent does not wait long for the last requests of a test,
/// so only the latest ones matter.
const MAX_UNWANTED: usize = 100;

/// The file with [`ResultStore::complete_since`]. It is there once a test has been removed.
const COMPLETE_SINCE: &str = "complete-since";

/// The file with [`ResultStore::uses`].
const USES: &str = "last-uses";

/// The file with [`ResultStore::leader_id`].
const LEADER_ID: &str = "leader-id";

/// Filesystem-backed store for test entries.
///
/// This knows all tests, and [`Files`] has everything about them. A large file takes a
/// while, so whoever shares the store should not keep it from others meanwhile.
pub struct ResultStore {
    files: Files,
    max_results: usize,
    /// All tests in the order of submission. Their IDs are the names of their
    /// files.
    index: TestsById<u64, Known>,
    /// The place of the next test in it.
    next_place: u64,
    /// The finished ones in the order in which they ended.
    finished: BTreeSet<End>,
    /// See [`ResultStore::complete_since`].
    complete_since: String,
    leader_id: String,
    unwanted: Vec<String>,
    uses: BTreeMap<String, String>,
    /// See [`ResultStore::next_end`].
    last_end: u64,
}

/// What is known of a stored test without reading its file, see [`StoredTestEntry`].
struct Known {
    /// In the list of all tests.
    place: u64,
    number: u64,
    ended: Option<u64>,
    info: TestInfo,
}

impl Known {
    fn new(entry: &StoredTestEntry, place: u64) -> Self {
        Self {
            place,
            number: entry.number,
            ended: entry.ended,
            info: entry.info.clone(),
        }
    }

    /// In the order of submission. Older releases did not number the tests, so the time
    /// comes first.
    fn submitted(&self) -> (&str, u64, &str) {
        (&self.info.created_at, self.number, &self.info.id.0)
    }

    /// `None` as long as it has not ended.
    fn end(&self) -> Option<End> {
        let completed_at = self.info.completed_at.clone();
        let is_final = self.info.status.is_final();
        is_final.then_some((self.ended, completed_at, self.place))
    }
}

/// When a test ended. One that has run for a day was submitted long before those that were
/// cancelled meanwhile, but its result is the latest. Older releases only stored the time.
type End = (Option<u64>, Option<String>, u64);

/// The files of all tests.
#[derive(Clone)]
pub struct Files {
    dir: Arc<Path>,
    /// What a test does whenever this has to wait for the disk. It can fail as that does.
    #[cfg(test)]
    pub(crate) before: Arc<std::sync::OnceLock<Before>>,
}

#[cfg(test)]
type Before = Box<dyn Fn(Step) -> std::io::Result<()> + Send + Sync>;

/// Something that can take long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// All of a file.
    Write,
    /// The names of the files.
    Sync,
}

fn latest_unwanted(mut ids: Vec<String>) -> Vec<String> {
    ids.drain(..ids.len().saturating_sub(MAX_UNWANTED));
    ids
}

/// Without the list, an agent may be busy for a minute more when a test begins.
/// That is no reason not to start.
fn unwanted(path: &Path) -> Vec<String> {
    match fs::read_to_string(path) {
        Ok(ids) => latest_unwanted(ids.lines().map(String::from).collect()),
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
        Ok(json) => serde_json::from_slice(&json).map_err(without_values),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e),
    };
    read.unwrap_or_else(|e| {
        tracing::warn!(
            "cannot read {}, by which IDs agents know their use: {e}",
            path.display()
        );
        BTreeMap::new()
    })
}

/// The files with tests in a directory whose names end like this, and what is in them. Each
/// is read when it is its turn: a test can be as large as its plugin, and there can be many.
fn stored_tests(
    dir: &Path,
    end: &'static str,
) -> std::io::Result<impl Iterator<Item = (PathBuf, std::io::Result<StoredTestEntry>)>> {
    let mut paths = Vec::new();
    for file in fs::read_dir(dir)? {
        paths.push(file?.path());
    }
    Ok(paths.into_iter().filter_map(move |path| {
        let name = path.file_name().and_then(|name| name.to_str());
        let id = name.and_then(|name| name.strip_suffix(end));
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

/// The tests in this directory that have not ended, also those that are just being accepted.
/// This is for others than the leader that uses it, and changes nothing.
pub fn unfinished(dir: &Path) -> std::io::Result<Vec<TestInfo>> {
    let mut found = BTreeMap::new();
    // One of them can get its other name at any time. Whoever reads all of the first kind
    // before they look for the second one does not miss it.
    for end in [NOT_YET, ACCEPTED] {
        let tests = stored_tests(dir, end)?.filter_map(|(_, entry)| entry.ok());
        found.extend(tests.map(|entry| (entry.info.id.0.clone(), entry.info)));
    }
    let open = found.into_values().filter(|info| !info.status.is_final());
    Ok(open.collect())
}

/// The names of the files with tests end like this.
const ACCEPTED: &str = ".json";
/// And that of a new one before that, or of a new content that is not complete.
const NOT_YET: &str = ".tmp";

/// Remove what is left if a leader was killed. In a file that was not complete, there is
/// nothing that anybody has been told about, and neither in a test that was not accepted.
/// Files of others stay, so the whole name has to be one that a leader gives.
fn remove_leftovers(dir: &Path) -> std::io::Result<()> {
    for file in fs::read_dir(dir)? {
        let path = file?.path();
        let name = path.file_name().and_then(|name| name.to_str());
        let Some(name) = name.and_then(|name| name.strip_suffix(NOT_YET)) else {
            continue;
        };
        let others = [LEADER_ID, UNWANTED, COMPLETE_SINCE, USES];
        if TestId::has_the_form(name) || others.contains(&name) {
            if let Err(e) = fs::remove_file(&path) {
                tracing::warn!("cannot remove {path:?}, which is of no use any more: {e}");
            }
        }
    }
    Ok(())
}

impl ResultStore {
    /// Open or create a result store at the given directory. A file in it that
    /// cannot be read is reported and left alone. If only the settings of a test cannot be
    /// read, the rest is there, and the test has [ended](without_settings).
    pub fn open(dir: impl Into<PathBuf>, max_results: usize) -> std::io::Result<Self> {
        let dir = dir.into();
        let mut new = fs::DirBuilder::new();
        new.recursive(true).mode(0o700).create(&dir)?;
        remove_leftovers(&dir)?;
        close_to_others(&dir)?;
        let mut all = Vec::new();
        for (path, entry) in stored_tests(&dir, ACCEPTED)? {
            match entry {
                Ok(mut entry) => {
                    // Releases up to 0.1.36 stored them.
                    if entry.config.withhold_secrets() {
                        if let Err(e) =
                            entry_json(&entry).and_then(|json| atomic_write(&path, &json))
                        {
                            tracing::error!("cannot remove the password from {path:?}: {e}");
                        }
                    }
                    all.push(Known::new(&entry, 0));
                }
                Err(e) => {
                    tracing::error!("cannot read the stored test {path:?}: {e}");
                    all.extend(without_settings(&path));
                }
            }
        }
        all.sort_by(|a, b| a.submitted().cmp(&b.submitted()));
        let leader_id = leader_id(&dir)?;
        let unwanted = unwanted(&dir.join(UNWANTED));
        let uses = uses(&dir.join(USES));
        let complete_since = match fs::read_to_string(dir.join(COMPLETE_SINCE)) {
            Ok(time) => time,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Older releases have only removed the oldest ones.
                let started = all.iter().filter_map(|t| t.info.started_at.clone());
                started
                    .min()
                    .unwrap_or_else(|| timestamp(SystemTime::now()))
            }
            Err(e) => return Err(e),
        };
        let mut store = Self {
            files: Files {
                dir: dir.into(),
                #[cfg(test)]
                before: Arc::default(),
            },
            complete_since,
            max_results,
            last_end: all.iter().filter_map(|t| t.ended).max().unwrap_or(0),
            index: TestsById::new(),
            next_place: 0,
            finished: BTreeSet::new(),
            leader_id,
            unwanted,
            uses,
        };
        for known in all {
            store.add(known);
        }
        Ok(store)
    }

    /// All tests that have ended after this [`timestamp`] are stored here.
    pub fn complete_since(&self) -> &str {
        &self.complete_since
    }

    /// IDs of tests that somebody has cancelled twice. An agent that could not be
    /// told may still wait for the last requests of one, whatever has become of
    /// this leader meanwhile. These are the latest ones.
    pub fn unwanted(&self) -> &[String] {
        &self.unwanted
    }

    /// If they cannot be stored, they are forgotten when the leader ends.
    pub fn set_unwanted(&mut self, ids: Vec<String>) {
        let ids = latest_unwanted(ids);
        if ids == self.unwanted {
            return;
        }
        if let Err(e) = atomic_write(&self.files.dir.join(UNWANTED), ids.join("\n").as_bytes()) {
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
        let path = self.files.dir.join(USES);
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
        self.infos().cloned().collect()
    }

    pub(crate) fn infos(&self) -> impl Iterator<Item = &TestInfo> {
        self.index.iter().map(|t| &t.info)
    }

    pub fn info(&self, id: &TestId) -> Option<&TestInfo> {
        Some(&self.index.get(id)?.info)
    }

    /// A number for the next test.
    pub fn next_number(&self) -> u64 {
        self.index.iter().map(|t| t.number + 1).max().unwrap_or(1)
    }

    /// A number for the next test that [ends](StoredTestEntry::ended).
    pub fn next_end(&mut self) -> u64 {
        self.last_end += 1;
        self.last_end
    }

    /// Save a test entry (metadata + configuration + optional result) to disk. When this
    /// returns, it survives a crash of the machine.
    pub fn save(&mut self, entry: &StoredTestEntry) -> std::io::Result<()> {
        self.files.write(entry)?;
        self.has_written(entry);
        Ok(())
    }

    /// For everything that takes longer than to look something up.
    pub fn files(&self) -> &Files {
        &self.files
    }

    /// This entry is in its [file](Self::files) now.
    pub fn has_written(&mut self, entry: &StoredTestEntry) {
        self.know(Known::new(entry, 0));
    }

    /// The same for a new test, without its configuration, as that can be large.
    pub(crate) fn has_written_new(&mut self, info: TestInfo, number: u64) {
        self.know(Known {
            place: 0,
            number,
            ended: None,
            info,
        });
    }

    fn know(&mut self, mut test: Known) {
        match self.index.get_mut(&test.info.id) {
            Some(known) => {
                if let Some(before) = known.end() {
                    self.finished.remove(&before);
                }
                test.place = known.place;
                *known = test;
                self.finished.extend(known.end());
            }
            None => self.add(test),
        }
        self.prune();
    }

    /// Add a test after all others.
    fn add(&mut self, mut known: Known) {
        known.place = self.next_place;
        self.next_place += 1;
        self.finished.extend(known.end());
        let id = known.info.id.clone();
        self.index.insert(id, known.place, known);
    }

    fn remove(&mut self, id: &TestId) {
        let end = self.index.remove(id).and_then(|known| known.end());
        if let Some(end) = end {
            self.finished.remove(&end);
        }
    }

    /// Remove a test if it is stored as one that is still to be run.
    pub fn forget_queued(&mut self, id: &TestId) -> std::io::Result<()> {
        let known = self.info(id);
        if known.is_none_or(|info| info.status != TestStatus::Queued) {
            return Ok(());
        }
        self.files.remove(id)?;
        self.remove(id);
        self.files.sync()
    }

    /// Load a single test entry by ID.
    pub fn load_entry(&self, id: &TestId) -> Option<StoredTestEntry> {
        // An ID comes from a client. Only a known one may become a path.
        self.info(id)?;
        self.files.read(id)
    }

    /// Remove the finished tests in excess of the maximum.
    fn prune(&mut self) {
        if self.finished.len() <= self.max_results {
            return;
        }
        let finished = self.finished.iter().filter_map(|(_, _, place)| {
            let known = self.index.at(place)?;
            Some(&known.info)
        });
        let old = in_excess(finished, self.max_results);
        self.forget_until(&old);
        for id in &old {
            if let Err(e) = fs::remove_file(self.files.path(id)) {
                tracing::warn!("cannot remove the old test {id}: {e}");
            }
            self.remove(id);
        }
    }

    /// These tests are about to be removed.
    fn forget_until(&mut self, old: &HashSet<TestId>) {
        let old = old.iter().filter_map(|id| self.info(id));
        let ends = old.filter_map(|info| info.completed_at.as_ref());
        let Some(end) = ends.max().filter(|end| **end > self.complete_since) else {
            return;
        };
        self.complete_since = end.clone();
        let path = self.files.dir.join(COMPLETE_SINCE);
        if let Err(e) = atomic_write(&path, self.complete_since.as_bytes()) {
            tracing::warn!("cannot store since when all tests are there: {e}");
        }
    }
}

impl Files {
    fn path(&self, id: &TestId) -> PathBuf {
        self.dir.join(format!("{}{ACCEPTED}", id.0))
    }

    /// Only the thread that changes the state of a test may write it.
    pub fn write(&self, entry: &StoredTestEntry) -> std::io::Result<()> {
        let id = &entry.info.id;
        self.write_new(id, &entry_json(entry)?)?;
        self.accept(id)
    }

    /// Store a test that is not accepted yet, with its [`entry_json`]. After a crash, it is as
    /// if it had never been there. The next step is to [`accept`](Self::accept) it or to
    /// [`take_back`](Self::take_back) what is there of it.
    pub(crate) fn write_new(&self, id: &TestId, json: &[u8]) -> std::io::Result<()> {
        self.before(Step::Write)?;
        write_beside(&self.path(id), json)
    }

    /// When this returns, the test survives a crash of the machine. If it fails, that is not
    /// known.
    pub(crate) fn accept(&self, id: &TestId) -> std::io::Result<()> {
        put_in_place(&self.path(id))?;
        self.sync()
    }

    /// Remove a test that the store does not [know](ResultStore::has_written) yet.
    pub(crate) fn take_back(&self, id: &TestId) -> std::io::Result<()> {
        remove_if_there(&beside(&self.path(id)))?;
        self.remove(id)?;
        self.sync()
    }

    /// Remove the file of a test, if it is still there.
    fn remove(&self, id: &TestId) -> std::io::Result<()> {
        remove_if_there(&self.path(id))
    }

    /// Without this, a file could have its old name after a crash of the machine, or be back
    /// although it was removed.
    fn sync(&self) -> std::io::Result<()> {
        self.before(Step::Sync)?;
        match fs::File::open(&self.dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            dir => dir?.sync_all(),
        }
    }

    #[cfg(test)]
    fn before(&self, step: Step) -> std::io::Result<()> {
        self.before.get().map_or(Ok(()), |before| before(step))
    }

    #[cfg(not(test))]
    fn before(&self, _: Step) -> std::io::Result<()> {
        Ok(())
    }

    /// Everything about a test that the store [knows](ResultStore::info).
    pub fn read(&self, id: &TestId) -> Option<StoredTestEntry> {
        read_entry(&self.path(id))
            .map_err(|e| tracing::error!("cannot read the stored test {id}: {e}"))
            .ok()
    }

    /// The same without its configuration, which can be large.
    pub fn read_result(&self, id: &TestId) -> Option<ResultDocument> {
        #[derive(Deserialize)]
        struct OnlyResult {
            info: TestInfo,
            result: Option<Value>,
        }
        let read = fs::File::open(self.path(id)).and_then(|file| {
            let only: OnlyResult =
                serde_json::from_reader(BufReader::new(file)).map_err(without_values)?;
            let result = only.result.map(|result| read_result(result, &only.info));
            result.transpose()
        });
        read.map_err(|e| tracing::error!("cannot read the result of {id}: {e}"))
            .ok()?
    }

    /// How many bytes everything about a test has.
    pub fn size(&self, id: &TestId) -> u64 {
        fs::metadata(self.path(id)).map_or(0, |file| file.len())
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
    let path = dir.join(LEADER_ID);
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
    let is_known = dir.join(LEADER_ID).exists();
    for file in fs::read_dir(dir)? {
        let file = file?;
        let name = file.file_name();
        let name = name.to_str().unwrap_or_default();
        let (stem, extension) = name.rsplit_once('.').unwrap_or((name, ""));
        let is_ours = matches!(stem, LEADER_ID | "index" | UNWANTED) || stem.starts_with("t-");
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

/// What is in the file of a test, whose configuration is a `C`.
#[derive(Deserialize)]
struct OnDisk<C> {
    info: TestInfo,
    config: Option<C>,
    /// Releases up to 0.1.36 called it that, and had another format.
    spec: Option<Value>,
    result: Option<Value>,
    #[serde(default)]
    number: u64,
    ended: Option<u64>,
}

fn read_entry(path: &Path) -> std::io::Result<StoredTestEntry> {
    let text = fs::read(path)?;
    let read: OnDisk<TestConfig> = match serde_json::from_slice(&text) {
        Ok(read) => read,
        Err(_) => read_between_releases(&text)?,
    };
    drop(text);
    let config = match (read.spec, read.config) {
        (Some(old), _) => {
            old_format::read_test(&old).map_err(|_| unusable(&old, old_format::read_test))?
        }
        (None, Some(config)) => config,
        (None, None) => return Err(std::io::Error::other("there is no `config`")),
    };
    let result = read.result.map(|result| read_result(result, &read.info));
    let result = result.transpose()?;
    let mut entry = StoredTestEntry {
        info: read.info,
        config,
        result,
        number: read.number,
        ended: read.ended,
    };
    entry.info.error = entry.info.error.map(shortened);
    // They did not store this one.
    if entry.info.plugin_sha256.is_none() {
        entry.info.plugin_sha256 = plugin_sha256(&entry.config);
    }
    Ok(entry)
}

/// The name of the configuration is that of today, but its format that of a version between
/// two releases.
fn read_between_releases(text: &[u8]) -> std::io::Result<OnDisk<TestConfig>> {
    let read: OnDisk<Value> = serde_json::from_slice(text).map_err(without_values)?;
    let settings = read.config.unwrap_or_default();
    let config = old_format::read_between_releases(&settings)
        .map_err(|_| unusable(&settings, read_config))?;
    Ok(OnDisk {
        info: read.info,
        config: Some(config),
        spec: read.spec,
        result: read.result,
        number: read.number,
        ended: read.ended,
    })
}

/// A single setting under the name of today, in any format. By itself, one of a version
/// between two releases can look like one of a release.
fn read_config(config: &Value) -> netanvil_types::Result<TestConfig> {
    TestConfig::deserialize(config).or_else(|_| old_format::read_test(config))
}

/// Why the settings of a test cannot be read, if `read` can say so of a single one. The value
/// is not in it, which could be a password.
fn unusable(
    settings: &Value,
    read: fn(&Value) -> netanvil_types::Result<TestConfig>,
) -> std::io::Error {
    let what = match old_format::unreadable_field(settings, read) {
        Some(field) => format!("the `{field}`"),
        None => "the settings".into(),
    };
    std::io::Error::other(format!("this release cannot use {what} of this test"))
}

/// Why a file cannot be read, without the values in it that serde repeats.
fn without_values(error: serde_json::Error) -> std::io::Error {
    let why = error.to_string();
    if !error.is_data() || why.starts_with("missing field") {
        return error.into();
    }
    std::io::Error::other(match error.line() {
        // It was not read from the text.
        0 => "this release cannot use one of the values".into(),
        line => format!("this release cannot use the value in line {line}"),
    })
}

/// What is known of a test whose settings this release cannot read. Older ones accepted
/// more, for example any text as the mode of TCP. Its result stays there, but if it has not
/// run, then it cannot do so any more. The file is left alone. `None` if anything else in it
/// cannot be read either.
fn without_settings(path: &Path) -> Option<Known> {
    let read: OnDisk<Value> = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let mut info = read.info;
    let result = read.result.map(|result| read_result(result, &info));
    let is_its_name = path.file_stem().is_some_and(|name| name == &*info.id.0);
    if !is_its_name || result.is_some_and(|result| result.is_err()) {
        return None;
    }
    info.error = info.error.map(shortened);
    let read_one: fn(&Value) -> _ = match read.spec {
        Some(_) => old_format::read_test,
        None => read_config,
    };
    let settings = read.spec.or(read.config).unwrap_or_default();
    if info.plugin_sha256.is_none() && !settings["plugin"].is_null() {
        // Whoever may not see the plugin may not see its errors.
        info.plugin_sha256 = Some("unknown".into());
    }
    if !info.status.is_final() {
        info.status = TestStatus::Failed;
        // The last time that anything was known of it, which is the same after each start.
        let stored = fs::metadata(path).and_then(|file| file.modified());
        info.completed_at = Some(stored.map_or(info.created_at.clone(), timestamp));
        info.error = Some(format!(
            "{}, which another release has stored: submit it again with settings that this \
             one accepts",
            unusable(&settings, read_one)
        ));
    }
    Some(Known {
        place: 0,
        number: read.number,
        ended: read.ended,
        info,
    })
}

fn read_result(result: Value, test: &TestInfo) -> std::io::Result<ResultDocument> {
    let mut result = read_format(result, test)?;
    // Older releases have stored them however long they were.
    result.error = result.error.map(shortened);
    for agent in result.agents.iter_mut().flatten() {
        let error = agent.error.take();
        agent.error = error.map(|error| shortened_to(MAX_AGENT_ERROR_BYTES, error));
    }
    Ok(result)
}

/// Only the first format had no number.
fn read_format(result: Value, test: &TestInfo) -> std::io::Result<ResultDocument> {
    const KNOWN: u64 = FORMAT_VERSION as u64;
    let version = match result.get("format_version") {
        None => {
            let error = test.error.clone();
            let was_cancelled = test.status == TestStatus::Cancelled;
            return Ok(ResultDocument {
                error: error.or_else(|| was_cancelled.then(|| CANCELLED.into())),
                ..format1::read(result).map_err(without_values)?
            });
        }
        Some(version) => version.as_u64(),
    };
    match version {
        Some(KNOWN) => serde_json::from_value(result).map_err(without_values),
        Some(version) if version > KNOWN => Err(std::io::Error::other(format!(
            "its result has format {version}, but this release only knows formats up to \
             {KNOWN}; use the release that has written it, or a newer one"
        ))),
        _ => Err(std::io::Error::other(
            "its result has no valid `format_version`",
        )),
    }
}

/// What is in the file of a test.
pub(crate) fn entry_json(entry: &StoredTestEntry) -> std::io::Result<Vec<u8>> {
    serde_json::to_vec_pretty(entry).map_err(|e| std::io::Error::other(format!("serialize: {e}")))
}

/// Replace a file so that it has either the old or the new content, whatever
/// happens meanwhile.
fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    write_beside(path, data)?;
    put_in_place(path)?;
    if let Some(dir) = path.parent() {
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Where the new content of a file is until it is complete.
fn beside(path: &Path) -> PathBuf {
    path.with_extension(&NOT_YET[1..])
}

/// The first part of [`atomic_write`]. The file itself is as it was.
fn write_beside(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let new = beside(path);
    // One that is left may have other permissions.
    remove_if_there(&new)?;
    let mut options = fs::OpenOptions::new();
    let options = options.write(true).create_new(true).mode(0o600);
    let mut file = options.open(&new)?;
    let written = file.write_all(data);
    // Otherwise the new name can reach the disk before the data.
    let written = written.and_then(|()| file.sync_all());
    written.inspect_err(|_| {
        // On a full disk, others need the space.
        let _ = fs::remove_file(&new);
    })
}

/// The second part. To survive a crash, it needs the third one, too.
fn put_in_place(path: &Path) -> std::io::Result<()> {
    let new = beside(path);
    fs::rename(&new, path).inspect_err(|_| {
        let _ = fs::remove_file(&new);
    })
}

fn remove_if_there(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::coordinator::{DistributedTestResult, NodeOutcome, NodeStatus};
    use netanvil_proto::cluster::{NodeResult, Tally};
    use netanvil_types::{Criterion, FastOpenCounts, SaturationInfo};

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
        test.result = Some(distributed().document(&[]));
        store.save(&test).unwrap();
        assert_eq!(ids(&store), ["t-1"]);
        let loaded = store.load_entry(&test.info.id).unwrap();
        let json = |result: &Option<ResultDocument>| serde_json::to_value(result).unwrap();
        assert_eq!(json(&loaded.result), json(&test.result));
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
            result: NodeResult {
                saturation: SaturationInfo {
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
        let tally = Tally {
            counts: netanvil_types::Counts {
                requests: 97,
                errors: 7,
                timeouts: 4,
                unanswered: 5,
                in_flight_drops: 11,
                generator_errors: 2,
                fast_open: FastOpenCounts {
                    accepted: 3,
                    lost: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
            abandoned_requests: Some(1),
            backpressure_drops: 5,
            histograms,
            ..Default::default()
        };
        DistributedTestResult {
            duration: std::time::Duration::from_secs(10),
            tally,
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
        let agents = result.document(&[]).agents.unwrap();
        let saturation = agents.iter().map(|agent| &agent.figures.saturation);
        let workers: Vec<_> = saturation
            .clone()
            .map(|s| (s.workers_behind, s.worst_workers.clone().unwrap()))
            .collect();
        // Nothing is known about the first.
        assert_eq!(workers, [(None, vec![]), (Some(1), vec![worst])]);
        let others: Vec<_> = saturation.map(|s| s.only_some_workers_behind).collect();
        assert_eq!(others, [None, Some(false)]);
    }

    #[test]
    fn warnings_about_the_rate_are_notes_of_the_verdict() {
        let mut result = distributed();
        let notes = |r: &DistributedTestResult| r.document(&[]).verdict.unwrap().notes;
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
        let document = distributed().document(&criteria);
        // The same as in the fields.
        let t = &document.figures.totals;
        assert_eq!((t.total_requests, t.total_errors), (97, 7));
        assert_eq!((t.timeouts, t.generator_errors), (Some(4), Some(2)));
        assert_eq!(
            (t.in_flight_drops, t.abandoned_requests),
            (Some(11), Some(1))
        );
        let fast_open = t.tcp_fast_open.unwrap();
        assert_eq!((fast_open.accepted, fast_open.lost), (3, 1));
        assert_eq!(t.unanswered, Some(5 + 11 + 1));
        assert_eq!(t.backpressure_drops, Some(5));
        let verdict = document.verdict.unwrap();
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
        let verdict = distributed().document(&criteria).verdict.unwrap();
        // More than 5% have no answer.
        assert_eq!(verdict.criteria[1].actual, None);
    }

    /// Those of all agents, whether they timed out, were not sent or were abandoned.
    #[test]
    fn requests_without_an_answer_count_as_slower() {
        let mut result = distributed();
        let response = &mut result.tally.histograms.response_time;
        response.reset();
        response.record_n(20_000_000, 85).unwrap();
        response.record_n(500_000_000, 5).unwrap();
        let criteria = ["latency-p80 < 100".parse().unwrap()];
        let judged = &result.document(&criteria).verdict.unwrap().criteria[1];
        // The 86th of 90 answered and 17 others.
        assert!((judged.actual.unwrap() - 500.0).abs() < 1.0, "{judged}");
        assert_eq!((judged.met, judged.unanswered), (false, Some(17)));
    }

    #[test]
    fn only_a_complete_test_can_pass() {
        let passed = |edit: fn(&mut DistributedTestResult)| {
            let mut result = distributed();
            edit(&mut result);
            let document = result.document(&[]);
            (document.verdict.unwrap().passed, document.error)
        };
        assert_eq!(passed(|_| {}), (true, None));
        let lost = passed(|r| r.error = Some("lost an agent".into()));
        assert_eq!(lost, (false, Some("lost an agent".into())));
        let cancelled = passed(|r| r.cancelled = true);
        assert_eq!(cancelled, (false, Some(CANCELLED.into())));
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
        let mut store = ResultStore::open(&dir, 10).unwrap();
        assert_eq!(modes(&dir), (0o700, 0o600, 0o600));
        // One that is there does not keep its mode, nor its content.
        let tmp = dir.join("t-1.tmp");
        fs::write(&tmp, "x".repeat(100_000)).unwrap();
        open(&tmp, 0o644).unwrap();
        store.save(&entry(1, TestStatus::Completed)).unwrap();
        assert_eq!(mode(&files[0]), 0o600);
        assert!(store.load_entry(&TestId("t-1".into())).is_some());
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
            let mut result = ResultDocument::default();
            result.figures.totals.total_requests = 5;
            entry.result = Some(result);
            let file = dir.path().join(format!("t-{number}.json"));
            fs::write(file, serde_json::to_string(&entry).unwrap()).unwrap();
        }
        let store = ResultStore::open(dir.path(), 10).unwrap();
        for id in ["t-1", "t-2"] {
            let text = fs::read_to_string(dir.path().join(format!("{id}.json"))).unwrap();
            assert!(!text.contains("c2VjcmV0"), "{text}");
            let mut entry = store.load_entry(&TestId(id.into())).unwrap();
            assert!(entry.config.lacks_secrets());
            assert_eq!(entry.result.unwrap().figures.totals.total_requests, 5);
        }
    }

    /// Otherwise, a leader would look at more and more of them that are gone.
    #[test]
    fn only_those_that_are_there_count_as_finished() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ResultStore::open(dir.path(), 2).unwrap();
        let all = [(1, 5), (2, 6), (1, 7), (1, 7), (3, 8), (4, 9)];
        for (number, ended) in all {
            let mut test = entry(number, TestStatus::Completed);
            test.ended = Some(ended);
            store.save(&test).unwrap();
        }
        // Not the first one, which has ended again.
        assert_eq!(ids(&store), ["t-3", "t-4"]);
        let ends = store.finished.iter().map(|(ended, ..)| ended.unwrap());
        assert_eq!(ends.collect::<Vec<_>>(), [8, 9]);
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
        let mut all = stored_tests(dir.path(), ACCEPTED).unwrap();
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
        // One that nobody has accepted yet, and new states of two others.
        for (number, status) in [(2, Completed), (3, Running), (8, Queued)] {
            let new = entry(number, status);
            let json = entry_json(&new).unwrap();
            store.files().write_new(&new.info.id, &json).unwrap();
        }
        fs::write(dir.path().join("t-9.tmp"), "{ \"info\":").unwrap();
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
        let expected = [("t-1", Queued), ("t-2", Running), ("t-8", Queued)];
        assert_eq!(open, expected.map(|(id, status)| (id.into(), status)));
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

    /// Whoever has submitted it got no answer. And nobody else would ever remove the file.
    #[test]
    fn a_test_that_was_not_accepted_is_gone_after_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ResultStore::open(dir.path(), 10).unwrap();
        let running = "t-20261226-104146-d4173887";
        let test = |id: &str, status| StoredTestEntry {
            info: make_info(id, status),
            ..entry(1, status)
        };
        store.save(&test(running, TestStatus::Running)).unwrap();
        for new in [
            test(running, TestStatus::Completed),
            test("t-20261226-104147-00c0ffee", TestStatus::Queued),
            // Of a release up to 0.1.36.
            test("t-20261130-093000-9f3c", TestStatus::Queued),
        ] {
            let json = entry_json(&new).unwrap();
            store.files().write_new(&new.info.id, &json).unwrap();
        }
        for name in [UNWANTED, USES, LEADER_ID, COMPLETE_SINCE] {
            fs::write(dir.path().join(format!("{name}.tmp")), "").unwrap();
        }
        // These belong to somebody else.
        let of_others = [
            "notes.tmp",
            "t-20261226-104146-d4173887 (copy).tmp",
            "t-20261226-104146-d4173887.txt",
            "t-shirts.tmp",
        ];
        for name in of_others {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let store = ResultStore::open(dir.path(), 10).unwrap();
        let known = store
            .list()
            .into_iter()
            .map(|test| (test.id.0, test.status));
        assert!(known.eq([(running.into(), TestStatus::Running)]));
        let files = fs::read_dir(dir.path()).unwrap();
        let files = files.map(|file| file.unwrap().file_name().into_string().unwrap());
        let files: BTreeSet<_> = files.collect();
        let own = [LEADER_ID.into(), format!("{running}.json")];
        let expected = of_others.map(String::from).into_iter().chain(own);
        assert_eq!(files, expected.collect());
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
    fn only_the_latest_unwanted_tests_are_known() {
        let dir = tempfile::tempdir().unwrap();
        let ids: Vec<_> = (0..1_000).map(|i| format!("t-{i}")).collect();
        let latest = &ids[1_000 - MAX_UNWANTED..];
        let mut store = ResultStore::open(dir.path(), 10).unwrap();
        store.set_unwanted(ids.clone());
        assert_eq!(store.unwanted(), latest);
        let open = || ResultStore::open(dir.path(), 10).unwrap();
        assert_eq!(open().unwanted(), latest);
        // Another release may have stored more.
        std::fs::write(dir.path().join(UNWANTED), ids.join("\n")).unwrap();
        assert_eq!(open().unwanted(), latest);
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

    /// Written by the last version before the format had a number.
    const FORMAT_1: &str = include_str!("result_store/format1.json");

    fn stored(dir: &Path, id: &str, content: &Value) {
        fs::write(dir.join(format!("{id}.json")), content.to_string()).unwrap();
    }

    /// Each list of tests has all of them, and a result repeats that of its test.
    #[test]
    fn long_errors_of_older_releases_are_shortened() {
        let mut first: Value = serde_json::from_str(FORMAT_1).unwrap();
        let mut second = {
            let dir = tempfile::tempdir().unwrap();
            stored(dir.path(), "t-7", &first);
            let store = ResultStore::open(dir.path(), 9).unwrap();
            serde_json::to_value(store.load_entry(&TestId("t-7".into())).unwrap()).unwrap()
        };
        let long = Value::from("x".repeat(1 << 20));
        first["info"]["error"] = long.clone();
        first["result"]["nodes"][0]["error"] = long.clone();
        for part in ["info", "result"] {
            second[part]["error"] = long.clone();
        }
        second["result"]["agents"][0]["error"] = long;
        for test in [first, second] {
            let dir = tempfile::tempdir().unwrap();
            stored(dir.path(), "t-7", &test);
            let store = ResultStore::open(dir.path(), 9).unwrap();
            let id = TestId("t-7".into());
            let length = |error: Option<String>| error.unwrap().len();
            let known = store.info(&id).unwrap().error.clone();
            assert_eq!(length(known), 64 * 1024);
            let entry = store.load_entry(&id).unwrap();
            assert_eq!(length(entry.info.error), 64 * 1024);
            for result in [entry.result, store.files().read_result(&id)] {
                let result = result.unwrap();
                assert_eq!(length(result.error), 64 * 1024);
                let agent = result.agents.unwrap().remove(0);
                assert_eq!(length(agent.error), 4096);
            }
        }
    }

    /// What has another name or unit now has the same value.
    #[test]
    fn a_result_of_the_first_format_is_converted() {
        let dir = tempfile::tempdir().unwrap();
        let mut old: Value = serde_json::from_str(FORMAT_1).unwrap();
        stored(dir.path(), "t-7", &old);
        let store = ResultStore::open(dir.path(), 9).unwrap();
        let read = || store.load_entry(&TestId("t-7".into())).unwrap();
        let new = serde_json::to_value(read().result.unwrap()).unwrap();
        assert_eq!(new["format_version"], 2);
        assert_eq!(new["error"], old["info"]["error"]);

        let mut seen = 0;
        let mut same = |old: &Value, new: &Value, renamed: &[(&str, &str)]| {
            for (name, value) in old.as_object().unwrap() {
                let known = renamed.iter().find(|(old, _)| old == name);
                let path = known.map_or(name.as_str(), |(_, new)| new);
                if path.is_empty() {
                    continue;
                }
                let found = path.split('.').fold(new, |new, name| &new[name]);
                assert_eq!(found, value, "{name}, now {path}");
                assert!(!value.is_null(), "{name} is not in the sample");
                seen += 1;
            }
        };
        let of_agents = [
            ("current_rps", "request_rate_rps"),
            ("error_rate", "error_ratio"),
            ("saturation", "saturation.assessment"),
            ("client_signals", "saturation.client_signals"),
            ("workers_behind", "saturation.workers_behind"),
            (
                "only_some_workers_behind",
                "saturation.only_some_workers_behind",
            ),
            ("worst_workers", "saturation.worst_workers"),
            ("node_id", "id"),
        ];
        same(&old["result"]["nodes"][0], &new["agents"][0], &of_agents);
        let of_all = [
            ("request_rate", "request_rate_rps"),
            ("error_rate", "error_ratio"),
            ("packet_loss", "packets.loss_ratio"),
            (
                "connection_wait_mean_ms",
                "saturation.connection_wait_mean_ms",
            ),
            ("saturation", "saturation.assessment"),
            ("client_signals", "saturation.client_signals"),
            // Compared by themselves.
            ("packets", ""),
            ("nodes", ""),
        ];
        same(&old["result"], &new, &of_all);
        same(&old["result"]["packets"], &new["packets"], &[]);
        assert!(seen > 50, "{seen}");
        assert_eq!(new["agents"][1]["error"], "no answer for 10.5s");
        let failures = &old["result"]["verdict"]["failures"];
        assert_eq!(new["backpressure_drops"], failures["backpressure_drops"]);
        // What it did not have is not known.
        for name in ["first_errors", "latency_max_ms", "stuck_threads"] {
            assert_eq!(new.get(name), Some(&Value::Null), "{name}");
        }
        assert!(new["saturation"]["server_signals"].is_null());

        // Tests of other protocols had zeros, and one that was cancelled no error.
        old["result"]["packets"] = serde_json::json!({ "sent": 0, "received": 0 });
        old["result"]["packet_loss"] = Value::Null;
        old["info"]["error"] = Value::Null;
        old["info"]["status"] = "cancelled".into();
        stored(dir.path(), "t-7", &old);
        let new = read().result.unwrap();
        assert_eq!(new.figures.totals.packets, None);
        assert_eq!(new.error.as_deref(), Some(CANCELLED));
    }

    /// All that 0.1.36 has stored.
    #[test]
    fn what_an_old_result_lacks_is_unknown() {
        let old = serde_json::json!({
            "total_requests": 5, "total_errors": 0, "duration_secs": 1.0,
            "request_rate": 5.0, "error_rate": 0.0, "latency_p50_ms": 1.0,
            "latency_p90_ms": 1.0, "latency_p99_ms": 1.0, "nodes": [
              {"node_id": "a", "total_requests": 5, "total_errors": 0, "current_rps": 5.0,
               "target_rps": 5.0, "error_rate": 0.0, "latency_p50_ms": 1.0,
               "latency_p90_ms": 1.0, "latency_p99_ms": 1.0}],
        });
        let info = make_info("t-1", TestStatus::Completed);
        let new = serde_json::to_value(read_result(old, &info).unwrap()).unwrap();
        assert_eq!(
            (&new["total_requests"], &new["error_ratio"]),
            (&5.into(), &0.0.into())
        );
        for name in [
            "timeouts",
            "not_connected",
            "broken",
            "bytes_sent",
            "packets",
        ] {
            assert_eq!(new.get(name), Some(&Value::Null), "{name}");
        }
        assert!(new["saturation"]["assessment"].is_null());
        let agent = &new["agents"][0];
        assert!(agent["in_flight_drops"].is_null() && agent["duration_secs"].is_null());
        assert!(agent["saturation"]["workers_behind"].is_null());
        assert!(new.get("verdict").is_none() && new.get("error").is_none());
    }

    #[test]
    fn a_result_of_a_later_format_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut entry = serde_json::to_value(entry(1, TestStatus::Completed)).unwrap();
        for version in [Value::from(3), "2".into()] {
            entry["result"] = serde_json::json!({ "format_version": version });
            stored(dir.path(), "t-1", &entry);
            let store = ResultStore::open(dir.path(), 9).unwrap();
            assert_eq!(ids(&store), [""; 0]);
            let path = dir.path().join("t-1.json");
            assert_eq!(fs::read_to_string(&path).unwrap(), entry.to_string());
        }
        let info = make_info("t-1", TestStatus::Completed);
        let later = serde_json::json!({ "format_version": 3 });
        let error = read_result(later, &info).unwrap_err().to_string();
        assert!(error.contains("format 3"), "{error}");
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

    /// As the code before the options of HTTP were in its section has written them.
    #[test]
    fn tests_of_versions_between_releases_are_read() {
        let written = include_str!("../../netanvil-types/tests/old/69ae842.json");
        let written: serde_json::Value = serde_json::from_str(written).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t-1.json");
        let mut stored = serde_json::to_value(entry(1, TestStatus::Completed)).unwrap();
        for (name, old) in written.as_object().unwrap() {
            stored["config"] = old.clone();
            fs::write(&path, stored.to_string()).unwrap();
            let read = ResultStore::open(dir.path(), 9)
                .unwrap()
                .load_entry(&TestId("t-1".into()));
            let config = old_format::read_test(old).unwrap();
            let [read, config] =
                [read.unwrap().config, config].map(|c| serde_json::to_value(c).unwrap());
            assert_eq!(read, config, "{name}");
            assert_eq!(fs::read_to_string(&path).unwrap(), stored.to_string());
        }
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

    /// Releases up to 0.1.36 did not look at them when a test was submitted.
    #[test]
    fn a_test_with_settings_that_cannot_be_read_is_there_without_them() {
        let dir = tempfile::tempdir().unwrap();
        let tcp = serde_json::json!({
            "type": "Tcp", "mode": "c2VjcmV0", "payload_hex": "", "framing": "raw",
            "request_size": {"type": "Fixed", "params": 0},
            "response_size": {"type": "Fixed", "params": 0},
        });
        let mut old = serde_json::json!({
            "targets": ["tcp://a:1"], "duration": "5s", "rate": {"type": "Static", "rps": 1.0},
            "protocol": tcp,
        });
        let mut test: Value = serde_json::from_str(FORMAT_1).unwrap();
        test.as_object_mut().unwrap().remove("config");
        test["spec"] = old.clone();
        stored(dir.path(), "t-7", &test);
        let result = test["result"].take();
        for (id, status) in [("t-1", "queued"), ("t-2", "running"), ("t-3", "queued")] {
            if id == "t-3" {
                old["plugin"] = serde_json::json!({"plugin_type": "Lua", "source": [45]});
            }
            test["spec"] = old.clone();
            test["info"] = serde_json::json!({
                "id": id, "status": status, "created_at": "2026-01-01T00:00:00Z",
                "config_summary": "",
            });
            stored(dir.path(), id, &test);
        }
        // The ID later becomes a path.
        test["info"]["id"] = "../t-1".into();
        stored(dir.path(), "t-4", &test);
        let before = fs::read(dir.path().join("t-1.json")).unwrap();
        let day = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        for id in ["t-1", "t-2", "t-3"] {
            let path = dir.path().join(format!("{id}.json"));
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_modified(day).unwrap();
        }

        let store = ResultStore::open(dir.path(), 9).unwrap();
        assert_eq!(ids(&store), ["t-1", "t-2", "t-3", "t-7"]);
        for id in ["t-1", "t-2", "t-3"] {
            let test = store.info(&TestId(id.into())).unwrap();
            assert_eq!(test.status, TestStatus::Failed, "{id}");
            // Not when this leader was started.
            assert_eq!(test.completed_at, Some(timestamp(day)));
            assert_eq!(test.plugin_sha256.is_some(), id == "t-3");
            let error = test.error.as_ref().unwrap();
            assert!(error.contains("the `protocol` of this test"), "{error}");
            assert!(!error.contains("c2VjcmV0"), "{error}");
        }
        let finished = TestId("t-7".into());
        let known = store.info(&finished).unwrap();
        assert_eq!(
            known.error,
            store.files().read_result(&finished).unwrap().error
        );
        let shown = store.files().read_result(&finished).unwrap();
        assert_eq!(
            shown.figures.totals.total_requests,
            result["total_requests"]
        );
        assert_eq!(fs::read(dir.path().join("t-1.json")).unwrap(), before);

        // It counts as one of the finished tests.
        let mut store = ResultStore::open(dir.path(), 1).unwrap();
        let mut last = entry(9, TestStatus::Completed);
        last.ended = Some(store.next_end());
        store.save(&last).unwrap();
        assert_eq!(ids(&store), ["t-9"]);
    }

    /// The settings of versions between two releases, and those of today.
    #[test]
    fn settings_under_the_name_of_today_can_be_unreadable_as_well() {
        let dir = tempfile::tempdir().unwrap();
        let few = serde_json::json!({
            "targets": ["http://a/"], "duration": "5s", "rate": {"type": "Static", "rps": 1.0},
        });
        let plugin = serde_json::json!({"plugin_type": "Lua", "source": "LQ=="});
        let cases = [
            (
                serde_json::json!({"max_errors": 5, "check_md5": "c2VjcmV0"}),
                "check_md5",
            ),
            (
                serde_json::json!({"max_errors": 5, "connections": {"max_connections": 1},
                    "warmup": "c2VjcmV0"}),
                "warmup",
            ),
            (
                serde_json::json!({"protocol": {"type": "Http", "http_version": "c2VjcmV0"}}),
                "protocol",
            ),
            (serde_json::json!({"spin": "c2VjcmV0"}), "spin"),
            (
                serde_json::json!({"http_version": "c2VjcmV0"}),
                "http_version",
            ),
            (serde_json::json!({"scheduler": "c2VjcmV0"}), "scheduler"),
            (serde_json::json!({"headers": "c2VjcmV0"}), "headers"),
            (
                serde_json::json!({"protocol": {
                    "type": "Tcp", "mode": "c2VjcmV0", "payload_hex": "", "framing": "raw",
                    "request_size": {"type": "Fixed", "params": 0},
                    "response_size": {"type": "Fixed", "params": 0},
                }}),
                "protocol",
            ),
            (
                serde_json::json!({"protocol": {
                    "type": "Redis", "command": "PING", "args": [], "db": "c2VjcmV0",
                }}),
                "protocol",
            ),
        ];
        // All that these versions have written, and only what each format needs.
        let first: Value = serde_json::from_str(FORMAT_1).unwrap();
        let cases = cases.iter().flat_map(|(own, field)| {
            [&first["config"], &few].map(|others| {
                let mut config = others.clone();
                let fields = config.as_object_mut().unwrap();
                fields.insert("plugin".into(), plugin.clone());
                fields.extend(own.as_object().unwrap().clone());
                (config, field)
            })
        });
        for (number, (config, field)) in cases.enumerate() {
            let id = format!("t-{number}");
            let info = serde_json::json!({
                "id": id, "status": "queued", "created_at": "2026-01-01T00:00:00Z",
                "config_summary": "",
            });
            let test = serde_json::json!({"info": info, "config": config});
            stored(dir.path(), &id, &test);
            let store = ResultStore::open(dir.path(), 9).unwrap();
            let test = store.info(&TestId(id)).expect(field);
            assert_eq!(test.status, TestStatus::Failed, "{field}");
            assert_eq!(test.plugin_sha256.as_deref(), Some("unknown"), "{field}");
            let error = test.error.as_ref().unwrap();
            assert!(
                error.contains(&format!("the `{field}` of this test")),
                "{error}"
            );
            assert!(!error.contains("c2VjcmV0"), "{error}");
        }
    }

    /// A file can contain credentials, and others can read the log.
    #[test]
    fn the_log_has_no_values_of_what_cannot_be_read() {
        let first: Value = serde_json::from_str(FORMAT_1).unwrap();
        let mut today = serde_json::to_value(entry(1, TestStatus::Completed)).unwrap();
        today["result"] = serde_json::json!({"format_version": FORMAT_VERSION, "notes": []});
        let mut released = today.clone();
        released["spec"] = serde_json::json!({
            "targets": ["http://a"], "duration": "5s", "rate": {"type": "Static", "rps": 1.0},
        });
        let secret = |place: &str, test: &Value| {
            let mut test = test.clone();
            *test.pointer_mut(place).expect(place) = "c2VjcmV0".into();
            test
        };
        // What each of them says, and whether that is also said about its result.
        let cases = [
            (
                secret("/config/http_version", &first),
                "the `http_version` of",
                false,
            ),
            (
                secret("/config/duration", &today),
                "the `duration` of",
                false,
            ),
            (
                secret("/spec/duration", &released),
                "the `duration` of",
                false,
            ),
            (secret("/info/status", &first), "the value in line 1", true),
            (
                secret("/result/total_errors", &first),
                "one of the values",
                true,
            ),
            (secret("/result/notes", &today), "one of the values", true),
        ];
        for (test, expected, about_its_result) in cases {
            let dir = tempfile::tempdir().unwrap();
            stored(dir.path(), "t-1", &test);
            fs::write(
                dir.path().join(USES),
                r#"{"a": ["c2VjcmV0"], "b": "c2VjcmV0"}"#,
            )
            .unwrap();
            let log = dir.path().join("log");
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(fs::File::create(&log).unwrap())
                .finish();
            // With only one, tracing would ignore for good what another test has said first.
            let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
            tracing::subscriber::with_default(subscriber, || {
                let store = ResultStore::open(dir.path(), 9).unwrap();
                let id = TestId("t-1".into());
                assert!(store.files().read(&id).is_none(), "{expected}");
                store.files().read_result(&id);
            });
            let log = fs::read_to_string(log).unwrap();
            assert!(!log.contains("c2VjcmV0"), "{log}");
            let expected = format!("cannot use {expected}");
            let about_it = log.lines().filter(|line| line.contains("t-1"));
            let said = about_it.filter(|line| line.contains(&expected)).count();
            let uses = log.matches(USES).count();
            assert_eq!(
                (said, uses),
                (2 + usize::from(about_its_result), 1),
                "{log}"
            );
        }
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
        assert!(error.contains("the settings of this test"), "{error}");
    }
}
