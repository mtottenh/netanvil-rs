//! What a process has said, for somebody who cannot see its terminal.
//!
//! A [`Log`] keeps the latest lines. Threads that send requests write to it, so
//! writing never waits, also not for somebody who reads.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::watch::Role;

/// The most important one is the least.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    /// Which line it is of the log that it is read from, from 1.
    pub number: u64,
    /// How long ago it was written. Clocks of other machines may be wrong.
    pub age_ms: u64,
    pub level: Level,
    /// The agent that has written it. Missing for the one that was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The thread of a test that has written it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<Role>,
    pub text: String,
}

impl Line {
    /// About how many it takes in a message.
    pub fn bytes(&self) -> usize {
        self.text.len() + self.node.as_ref().map_or(0, String::len) + LINE_BYTES
    }
}

/// Names of fields and quotes are longer than many a text.
const LINE_BYTES: usize = 80;

/// How many lines are lost, if these came after number `after`.
pub fn missing(after: u64, lines: &[Line]) -> u64 {
    let (Some(first), Some(last)) = (lines.first(), lines.last()) else {
        return 0;
    };
    // Numbers that begin again are those of another process.
    let before = if first.number > after { after } else { 0 };
    let expected = last.number.saturating_sub(before);
    expected.saturating_sub(lines.len() as u64)
}

struct Entry {
    number: u64,
    written: Instant,
    level: Level,
    node: Option<String>,
    thread: Option<Role>,
    text: String,
}

/// The latest lines that were written.
pub struct Log {
    kept: Mutex<Kept>,
    /// Takes the lines that are written while somebody reads.
    meanwhile: SyncSender<Entry>,
    /// How many found no room there either.
    lost: AtomicU64,
    now: fn() -> Instant,
}

struct Kept {
    lines: VecDeque<Entry>,
    most: usize,
    /// Number of the last line.
    last: u64,
    meanwhile: Receiver<Entry>,
}

/// Longer ones are cut.
const MAX_BYTES: usize = 1_000;

impl Log {
    /// Keeps `most` lines. Each takes up to about 1 kB.
    pub fn new(most: usize) -> Self {
        Self::with_clock(most, Instant::now)
    }

    /// The same with another clock, for tests that do not depend on the real one.
    pub fn with_clock(most: usize, now: fn() -> Instant) -> Self {
        let (sender, meanwhile) = sync_channel(256);
        Self {
            kept: Mutex::new(Kept {
                lines: VecDeque::new(),
                most: most.max(1),
                last: 0,
                meanwhile,
            }),
            meanwhile: sender,
            lost: AtomicU64::new(0),
            now,
        }
    }

    /// Add a line of this process.
    pub fn write(&self, level: Level, thread: Option<Role>, text: String) {
        self.push(Entry {
            number: 0,
            written: (self.now)(),
            level,
            node: None,
            thread,
            text,
        });
    }

    /// Add lines that an agent has sent, when it was asked for those after `after`.
    /// Returns after which one to ask next time.
    pub fn write_from(&self, node: &str, after: u64, lines: Vec<Line>) -> u64 {
        let now = (self.now)();
        let written = |line: &Line| {
            let age = Duration::from_millis(line.age_ms);
            now.checked_sub(age).unwrap_or(now)
        };
        let (Some(first), Some(last)) = (lines.first(), lines.last()) else {
            return after;
        };
        let (begin, next) = (written(first), last.number);
        let missing = missing(after, &lines);
        if missing > 0 {
            self.push(Entry {
                number: 0,
                written: begin,
                level: Level::Info,
                node: Some(node.to_string()),
                thread: None,
                text: format!("({missing} lines are missing here)"),
            });
        }
        for line in lines {
            self.push(Entry {
                number: 0,
                written: written(&line),
                level: line.level,
                node: Some(node.to_string()),
                thread: line.thread,
                text: line.text,
            });
        }
        next
    }

    fn push(&self, mut entry: Entry) {
        cut(&mut entry.text, MAX_BYTES);
        let kept = match self.kept.try_lock() {
            Ok(kept) => kept,
            Err(TryLockError::Poisoned(kept)) => kept.into_inner(),
            Err(TryLockError::WouldBlock) => {
                if self.meanwhile.try_send(entry).is_err() {
                    self.lost.fetch_add(1, Ordering::Relaxed);
                }
                return;
            }
        };
        self.with_the_others(kept).push(entry);
    }

    /// Take in what was written while others had the lock.
    fn with_the_others<'a>(&self, mut kept: MutexGuard<'a, Kept>) -> MutexGuard<'a, Kept> {
        while let Ok(entry) = kept.meanwhile.try_recv() {
            kept.push(entry);
        }
        // Their numbers are missing.
        kept.last += self.lost.swap(0, Ordering::Relaxed);
        kept
    }

    fn read(&self) -> MutexGuard<'_, Kept> {
        self.with_the_others(self.kept.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The number of the last line. 0 if there is none.
    pub fn last(&self) -> u64 {
        self.read().last
    }

    /// The lines after number `after`, oldest first: as many as have about `bytes`,
    /// but at least one. With a number that does not exist yet, all of them, because
    /// it comes from the log of an earlier process.
    pub fn after(&self, after: u64, bytes: usize) -> Vec<Line> {
        self.after_begin(0, after, bytes)
    }

    /// The same for somebody who may only have the lines after number `begin`, whatever
    /// they ask for.
    pub fn after_begin(&self, begin: u64, after: u64, bytes: usize) -> Vec<Line> {
        let now = (self.now)();
        let kept = self.read();
        let new = kept.after(begin, after, bytes);
        let lines = new.map(|entry| Line {
            number: entry.number,
            age_ms: now.saturating_duration_since(entry.written).as_millis() as u64,
            level: entry.level,
            node: entry.node.clone(),
            thread: entry.thread,
            text: entry.text.clone(),
        });
        lines.collect()
    }

    /// About how many bytes these take in a message.
    pub fn bytes_after_begin(&self, begin: u64, after: u64, bytes: usize) -> usize {
        let kept = self.read();
        kept.after(begin, after, bytes).map(Entry::bytes).sum()
    }
}

impl Entry {
    fn bytes(&self) -> usize {
        self.text.len() + LINE_BYTES
    }
}

impl Kept {
    /// See [`Log::after_begin`].
    fn after(&self, begin: u64, after: u64, bytes: usize) -> impl Iterator<Item = &Entry> {
        let is_known = (begin..=self.last).contains(&after);
        let after = if is_known { after } else { begin };
        let mut room = bytes;
        let new = self.lines.partition_point(|entry| entry.number <= after);
        self.lines.range(new..).take_while(move |entry| {
            let fits = room > 0;
            room = room.saturating_sub(entry.bytes());
            fits
        })
    }

    fn push(&mut self, mut entry: Entry) {
        if self.lines.len() == self.most {
            self.lines.pop_front();
        }
        self.last += 1;
        entry.number = self.last;
        self.lines.push_back(entry);
    }
}

fn cut(text: &mut String, bytes: usize) {
    if text.len() > bytes {
        let end = (0..=bytes).rev().find(|at| text.is_char_boundary(*at));
        text.truncate(end.unwrap_or(0));
        text.push('…');
        text.shrink_to_fit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(log: &Log, numbers: std::ops::RangeInclusive<u64>) {
        for n in numbers {
            log.write(Level::Info, None, format!("line {n}"));
        }
    }

    fn texts(lines: &[Line]) -> Vec<&str> {
        lines.iter().map(|line| &*line.text).collect()
    }

    fn line(number: u64, text: &str) -> Line {
        Line {
            number,
            age_ms: 0,
            level: Level::Warn,
            node: None,
            thread: Some(Role::Worker(3)),
            text: text.into(),
        }
    }

    #[test]
    fn a_reader_gets_each_line_once() {
        let log = Log::new(3);
        assert_eq!((log.last(), log.after(0, 1000)), (0, vec![]));
        write(&log, 1..=2);
        let first = log.after(0, 1000);
        assert_eq!(texts(&first), ["line 1", "line 2"]);
        assert_eq!((first[1].number, missing(0, &first)), (2, 0));
        assert_eq!(log.after(2, 1000), vec![]);
        // Two have gone by before the reader came back.
        write(&log, 3..=7);
        let next = log.after(2, 1000);
        assert_eq!(texts(&next), ["line 5", "line 6", "line 7"]);
        assert_eq!((missing(2, &next), next[2].number, log.last()), (2, 7, 7));
    }

    #[test]
    fn nobody_gets_lines_from_before_their_begin() {
        let log = Log::new(100);
        write(&log, 1..=5);
        for (after, expected) in [(0, 4), (2, 4), (3, 4), (4, 5), (6, 4), (u64::MAX, 4)] {
            let first = log.after_begin(3, after, 1000)[0].number;
            assert_eq!(first, expected, "after {after}");
        }
        assert_eq!(log.after_begin(3, 5, 1000), vec![]);
        assert_eq!(log.after_begin(5, u64::MAX, 1000), vec![]);
    }

    #[test]
    fn a_long_log_comes_in_parts() {
        let log = Log::new(100);
        write(&log, 1..=9);
        let mut after = 0;
        let mut parts = Vec::new();
        while after < log.last() {
            let part = log.after(after, 200);
            after = part.last().expect("never empty before the end").number;
            parts.push(part.len());
        }
        assert_eq!(parts, [3, 3, 3]);
        assert_eq!(log.after(0, 1).len(), 1);
    }

    #[test]
    fn the_log_of_a_new_process_is_read_from_its_beginning() {
        let log = Log::new(100);
        write(&log, 1..=2);
        let lines = log.after(5_000, 1000);
        assert_eq!(texts(&lines), ["line 1", "line 2"]);
        assert_eq!(missing(5_000, &lines), 0);
    }

    #[test]
    fn writing_does_not_wait_for_a_reader() {
        let log = Log::new(2_000);
        write(&log, 1..=1);
        let reading = log.kept.lock().unwrap();
        // This is the thread that has the lock. Waiting for it would never end.
        write(&log, 2..=300);
        drop(reading);
        write(&log, 301..=301);
        let all = log.after(0, usize::MAX);
        let texts = texts(&all);
        assert_eq!((texts.len(), texts[0]), (258, "line 1"));
        assert_eq!((texts[256], texts[257]), ("line 257", "line 301"));
        // There was no place for those between them.
        assert_eq!((all[256].number, all[257].number), (257, 301));
        assert_eq!(missing(0, &all), 43);
    }

    #[test]
    fn lines_of_agents_keep_their_time_and_get_new_numbers() {
        let log = Log::new(100);
        write(&log, 1..=1);
        let mut lines = vec![line(41, &"ä".repeat(600)), line(42, "b")];
        lines[0].age_ms = 60_000;
        lines[1].age_ms = u64::MAX;
        assert_eq!(log.write_from("lg-1", 40, lines), 42);
        let read = log.after(1, usize::MAX);
        assert_eq!((read[0].number, read[1].number), (2, 3));
        assert_eq!(read[0].node.as_deref(), Some("lg-1"));
        assert_eq!(read[0].thread, Some(Role::Worker(3)));
        assert!((60_000..70_000).contains(&read[0].age_ms), "{read:?}");
        assert_eq!(read[0].text, "ä".repeat(500) + "…");
    }

    #[test]
    fn the_log_says_where_lines_are_missing() {
        let log = Log::new(100);
        assert_eq!(log.write_from("lg-1", 7, vec![]), 7);
        assert_eq!(
            log.write_from("lg-1", 7, vec![line(10, "a"), line(12, "b")]),
            12
        );
        // The agent was started again.
        assert_eq!(log.write_from("lg-1", 12, vec![line(1, "c")]), 1);
        let all = log.after(0, usize::MAX);
        assert_eq!(texts(&all), ["(3 lines are missing here)", "a", "b", "c"]);
        // Nonsense from elsewhere does no harm.
        assert_eq!(missing(0, &[line(u64::MAX, "")]), u64::MAX - 1);
        assert_eq!(missing(3, &[line(4, ""), line(1, "")]), 0);
    }

    #[test]
    fn a_line_survives_the_journey() {
        let log = Log::new(10);
        log.write(Level::Error, Some(Role::Timer), "\x1b\"ü".into());
        let sent = log.after(0, 1000);
        let json = serde_json::to_string(&sent).unwrap();
        assert!(!json.contains("node"), "{json}");
        assert_eq!(serde_json::from_str::<Vec<Line>>(&json).unwrap(), sent);
    }
}
