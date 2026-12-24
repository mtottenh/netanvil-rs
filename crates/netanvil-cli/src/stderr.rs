//! Everything that goes to stderr: messages, the log, and how a test is going.
//!
//! A terminal can stop taking anything, after Ctrl-S or behind a slow connection, and
//! so can a pipe that nobody reads. Whoever writes there has to wait then, and that
//! can be the thread that controls a test. Therefore stderr is opened a second time
//! here, non-blocking, which others with the same terminal or pipe do not notice.
//! What it does not take now is written later.
//!
//! While a view covers the terminal, everything is kept until it is gone.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::Thread;
use std::time::{Duration, Instant};

static STDERR: OnceLock<Stderr> = OnceLock::new();

pub fn get() -> &'static Stderr {
    STDERR.get_or_init(Stderr::open)
}

pub struct Stderr {
    waiting: Mutex<Waiting>,
    /// Goes on when it takes something again.
    helper: OnceLock<Thread>,
    /// If the terminal was ever covered.
    keeper: OnceLock<Keeper>,
}

struct Waiting {
    /// `None` for whatever does not make anybody wait, such as a file, or cannot be
    /// opened again.
    file: Option<File>,
    /// It is the terminal where a view can be.
    is_own_terminal: bool,
    bytes: Vec<u8>,
    /// How many times something was too much to be kept.
    lost: u64,
}

/// More does not wait.
const MOST: usize = 1 << 20;

impl Stderr {
    fn open() -> Self {
        Self::of(open_again(), is_own_terminal())
    }

    fn of(file: Option<File>, is_own_terminal: bool) -> Self {
        Self {
            waiting: Mutex::new(Waiting {
                file,
                is_own_terminal,
                bytes: Vec::new(),
                lost: 0,
            }),
            helper: OnceLock::new(),
            keeper: OnceLock::new(),
        }
    }

    /// Have a thread that writes what had to wait as soon as that is possible.
    /// Otherwise it is written together with what comes next.
    pub fn start_helper(&'static self) {
        if self.lock().file.is_none() {
            return;
        }
        let helper = std::thread::Builder::new().name("netanvil-stderr".into());
        let helper = helper.spawn(move || loop {
            std::thread::park();
            self.flush();
        });
        if let Ok(helper) = helper {
            let _ = self.helper.set(helper.thread().clone());
        }
    }

    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Never fails: that must not cost anybody the result of a test.
    pub fn write(&self, bytes: &[u8]) {
        self.say(true, bytes);
    }

    /// Write a line, which can get lost with many others behind a view unless it
    /// `is_important`.
    pub fn say(&self, is_important: bool, bytes: &[u8]) {
        let is_covered = |keeper: &Keeper| keeper.is_covered.load(SeqCst);
        match self.keeper.get() {
            Some(keeper) if is_covered(keeper) => {
                keeper.keep(is_important, bytes);
                // If that has changed meanwhile, nobody else looks for it any more.
                if !is_covered(keeper) {
                    self.write_now(&keeper.take());
                }
            }
            _ => self.write_now(bytes),
        }
    }

    fn write_now(&self, bytes: &[u8]) {
        self.lock().write(bytes);
        self.flush_later();
    }

    fn flush_later(&self) {
        if let Some(helper) = self.helper.get().filter(|_| self.is_behind()) {
            helper.unpark();
        }
    }

    /// Whether something has to wait.
    pub fn is_behind(&self) -> bool {
        !self.lock().bytes.is_empty()
    }

    /// Wait until everything is written, however long that takes.
    pub fn flush(&self) {
        self.flush_until(None);
    }

    fn flush_until(&self, end: Option<Instant>) {
        loop {
            let fd = {
                let mut waiting = self.lock();
                waiting.send();
                match &waiting.file {
                    Some(file) if waiting.is_behind() => file.as_raw_fd(),
                    _ => return,
                }
            };
            let left = end.map(|end| end.saturating_duration_since(Instant::now()));
            if left.is_some_and(|left| left.is_zero()) {
                return;
            }
            wait_for(fd, left);
        }
    }
}

/// Keeps what is said while something else is on the terminal.
struct Keeper {
    is_covered: AtomicBool,
    new: SyncSender<(bool, Vec<u8>)>,
    /// How many found no room.
    lost: AtomicU64,
    kept: Mutex<Kept>,
}

struct Kept {
    new: Receiver<(bool, Vec<u8>)>,
    important: VecDeque<(u64, Vec<u8>)>,
    others: VecDeque<(u64, Vec<u8>)>,
    count: u64,
    left_out: u64,
}

/// How many lines are kept at most: more than anybody reads.
const MOST_IMPORTANT: usize = 10_000;
const MOST_OTHERS: usize = 1_000;

impl Stderr {
    /// Something else is going to be on the terminal of this process. If that is where
    /// stderr goes, keep everything from now on.
    pub fn cover(&self) {
        if self.lock().is_own_terminal {
            self.keep();
        }
    }

    fn keep(&self) {
        let keeper = self.keeper.get_or_init(Keeper::new);
        keeper.is_covered.store(true, SeqCst);
    }

    /// To be called now and then, as only so many lines can wait for it.
    pub fn take_in(&self) {
        if let Some(keeper) = self.keeper.get() {
            drop(keeper.take_in());
        }
    }

    /// The terminal is there again. It gets what was kept, and has this much time for
    /// that. Later, it gets the rest.
    pub fn uncover(&self, patience: Duration) {
        let Some(keeper) = self.keeper.get() else {
            return;
        };
        let mut kept = keeper.take_in();
        // Nobody else can write before that is done.
        let mut waiting = self.lock();
        keeper.is_covered.store(false, SeqCst);
        // However much there is, as warnings are among it.
        waiting.add(&kept.take());
        drop(waiting);
        self.flush_until(Some(Instant::now() + patience));
        self.flush_later();
    }
}

impl Keeper {
    fn new() -> Self {
        let (sender, new) = sync_channel(4_096);
        Self {
            is_covered: AtomicBool::new(false),
            new: sender,
            lost: AtomicU64::new(0),
            kept: Mutex::new(Kept {
                new,
                important: VecDeque::new(),
                others: VecDeque::new(),
                count: 0,
                left_out: 0,
            }),
        }
    }

    /// Threads that send requests come here, so nobody may wait.
    fn keep(&self, is_important: bool, bytes: &[u8]) {
        if self.new.try_send((is_important, bytes.into())).is_err() {
            self.lost.fetch_add(1, SeqCst);
        }
    }

    fn take_in(&self) -> MutexGuard<'_, Kept> {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.take_in();
        kept.left_out += self.lost.swap(0, SeqCst);
        kept
    }

    fn take(&self) -> Vec<u8> {
        self.take_in().take()
    }
}

impl Kept {
    fn take_in(&mut self) {
        for (is_important, line) in self.new.try_iter() {
            self.count += 1;
            let (lines, most) = match is_important {
                true => (&mut self.important, MOST_IMPORTANT),
                false => (&mut self.others, MOST_OTHERS),
            };
            if lines.len() == most {
                lines.pop_front();
                self.left_out += 1;
            }
            lines.push_back((self.count, line));
        }
    }

    fn take(&mut self) -> Vec<u8> {
        self.take_in();
        let lines = self.important.drain(..).chain(self.others.drain(..));
        let mut lines: Vec<_> = lines.collect();
        lines.sort_by_key(|(number, _)| *number);
        let mut text = Vec::new();
        let left_out = std::mem::take(&mut self.left_out);
        if left_out > 0 {
            let note = format!(
                "({left_out} lines of the log are left out here; to keep all, write stderr to a \
                 file: 2> FILE)\n"
            );
            text.extend_from_slice(note.as_bytes());
        }
        lines
            .iter()
            .for_each(|(_, line)| text.extend_from_slice(line));
        text
    }
}

impl Waiting {
    /// Whether something waits for the terminal, and not for the view on it.
    fn is_behind(&self) -> bool {
        !self.bytes.is_empty() && !(self.is_own_terminal && netanvil_dashboard::is_shown())
    }

    fn write(&mut self, bytes: &[u8]) {
        self.send();
        if !self.bytes.is_empty() && self.bytes.len() + bytes.len() > MOST {
            self.lost += 1;
            return;
        }
        self.add(bytes);
    }

    fn add(&mut self, bytes: &[u8]) {
        if self.file.is_none() {
            if self.is_own_terminal {
                netanvil_dashboard::wait_until_gone();
            }
            let _ = io::stderr().write_all(bytes);
            return;
        }
        self.bytes.extend_from_slice(bytes);
        self.send();
    }

    /// As much as it takes now.
    fn send(&mut self) {
        let Some(file) = &mut self.file else {
            return;
        };
        if self.is_own_terminal && !netanvil_dashboard::is_gone() {
            return;
        }
        let mut sent = 0;
        loop {
            if sent == self.bytes.len() && self.lost > 0 {
                let lost = std::mem::take(&mut self.lost);
                let text = format!("({lost} messages are missing here)\n");
                self.bytes.extend_from_slice(text.as_bytes());
            }
            if sent == self.bytes.len() {
                break;
            }
            match file.write(&self.bytes[sent..]) {
                Ok(written) => sent += written,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                // Nobody will ever see it.
                Err(_) => sent = self.bytes.len(),
            }
        }
        self.bytes.drain(..sent);
        if self.bytes.is_empty() {
            self.bytes.shrink_to(4096);
        }
    }
}

/// Only terminals and pipes: a file opened again would be written from its start.
fn open_again() -> Option<File> {
    use std::os::unix::fs::FileTypeExt;
    let kind = metadata(&io::stderr())?.file_type();
    if !kind.is_char_device() && !kind.is_fifo() {
        return None;
    }
    let open = |path: &str| {
        let mut options = OpenOptions::new();
        options.write(true);
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
        options.open(path).ok()
    };
    // The terminal belongs to somebody else after `su`, but this one is for everybody.
    open("/proc/self/fd/2").or_else(|| is_own_terminal().then(|| open("/dev/tty"))?)
}

/// Whether stderr is the terminal that controls this process.
fn is_own_terminal() -> bool {
    // SAFETY: it only returns a number.
    unsafe { libc::tcgetpgrp(libc::STDERR_FILENO) >= 0 }
}

fn metadata(stream: &impl AsFd) -> Option<std::fs::Metadata> {
    let copy = stream.as_fd().try_clone_to_owned().ok()?;
    File::from(copy).metadata().ok()
}

/// Whether stdout is the same terminal, pipe or file.
pub fn is_stdout() -> bool {
    let id = |file: std::fs::Metadata| (file.dev(), file.ino());
    let (out, err) = (metadata(&io::stdout()), metadata(&io::stderr()));
    out.map(id)
        .zip(err.map(id))
        .is_some_and(|(out, err)| out == err)
}

/// Wait until it takes something, or is gone, or the time is over.
fn wait_for(fd: RawFd, time: Option<Duration>) {
    let mut wanted = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    let ms = time.map_or(-1, |time| time.as_micros().div_ceil(1_000) as i32);
    // SAFETY: the pointer is that of one valid entry.
    unsafe { libc::poll(&mut wanted, 1, ms) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};

    /// The end to read from is an ordinary file, so it waits for what comes.
    fn pipe() -> (Stderr, File) {
        let mut ends = [0; 2];
        // SAFETY: the pointer is that of two numbers. Both belong to nobody else.
        let (read, write) = unsafe {
            assert_eq!(libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC), 0);
            assert_eq!(libc::fcntl(ends[1], libc::F_SETFL, libc::O_NONBLOCK), 0);
            use std::os::fd::FromRawFd;
            (File::from_raw_fd(ends[0]), File::from_raw_fd(ends[1]))
        };
        (Stderr::of(Some(write), false), read)
    }

    fn line(n: usize) -> String {
        format!("line {n:>6} {}\n", "x".repeat(100))
    }

    #[test]
    fn nobody_waits_for_a_reader_and_nothing_is_lost() {
        let (stderr, mut reader) = pipe();
        for n in 0..5_000 {
            stderr.write(line(n).as_bytes());
        }
        assert!(stderr.is_behind(), "a pipe has not so much room");
        let expected: String = (0..5_000).map(line).collect();
        let read = std::thread::scope(|scope| {
            scope.spawn(|| stderr.flush());
            let mut read = vec![0; expected.len()];
            reader.read_exact(&mut read).unwrap();
            read
        });
        assert!(read == expected.as_bytes());
        assert!(!stderr.is_behind());
        stderr.write(b"and on\n");
        let mut read = [0; 7];
        reader.read_exact(&mut read).unwrap();
        assert_eq!(&read, b"and on\n");
    }

    #[test]
    fn what_is_too_much_is_counted() {
        let (stderr, mut reader) = pipe();
        let lines = 2 * MOST / line(0).len();
        for n in 0..lines {
            stderr.write(line(n).as_bytes());
        }
        assert!(stderr.lock().bytes.len() <= MOST);
        let mut text = String::new();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                stderr.flush();
                stderr.write(b"the last one\n");
            });
            reader.read_to_string(&mut text).unwrap();
        });
        let mut read: Vec<_> = text.lines().collect();
        assert_eq!(read.pop(), Some("the last one"));
        let missing = read.pop().unwrap();
        let expected = format!("({} messages are missing here)", lines - read.len());
        assert_eq!(missing, expected);
        assert!(read.iter().enumerate().all(|(n, l)| *l == line(n).trim()));
    }

    fn read(reader: &mut File, length: usize) -> String {
        let mut read = vec![0; length];
        reader.read_exact(&mut read).unwrap();
        String::from_utf8(read).unwrap()
    }

    #[test]
    fn everything_is_kept_while_the_terminal_is_covered() {
        let (stderr, mut reader) = pipe();
        for _ in 0..2 {
            // Nothing happens if it is not covered.
            stderr.uncover(Duration::ZERO);
            stderr.write(b"before\n");
            stderr.keep();
            stderr.say(false, b"one\n");
            stderr.say(true, b"two\n");
            stderr.take_in();
            stderr.write(b"three\n");
            assert_eq!(read(&mut reader, 7), "before\n");
            assert!(!stderr.is_behind());
            stderr.uncover(Duration::ZERO);
            stderr.say(false, b"after\n");
            assert_eq!(read(&mut reader, 20), "one\ntwo\nthree\nafter\n");
        }
    }

    #[test]
    fn nothing_is_lost_or_in_disorder_when_the_view_ends() {
        let (stderr, mut reader) = pipe();
        for _ in 0..200 {
            stderr.keep();
            let is_running = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    is_running.wait();
                    for n in 0..100 {
                        stderr.say(n % 2 == 0, format!("{n:>3}\n").as_bytes());
                    }
                });
                is_running.wait();
                stderr.uncover(Duration::ZERO);
            });
            let numbers: String = (0..100).map(|n| format!("{n:>3}\n")).collect();
            assert_eq!(read(&mut reader, numbers.len()), numbers);
        }
    }

    #[test]
    fn what_was_kept_is_never_too_much() {
        let (stderr, mut reader) = pipe();
        // There is more than enough that waits already.
        stderr.write(&vec![b'x'; 2 * MOST]);
        stderr.keep();
        stderr.write(b"a warning\n");
        stderr.uncover(Duration::ZERO);
        std::thread::scope(|scope| {
            scope.spawn(|| stderr.flush());
            let text = read(&mut reader, 2 * MOST + 10);
            assert!(text.ends_with("xa warning\n"));
        });
    }

    #[test]
    fn warnings_outlast_other_lines() {
        let (stderr, mut reader) = pipe();
        let mut kept = || {
            stderr.uncover(Duration::ZERO);
            stderr.write(b"the end\n");
            let mut lines = Vec::new();
            for line in BufReader::new(&mut reader).lines() {
                let line = line.unwrap();
                if line == "the end" {
                    break;
                }
                lines.push(line);
            }
            lines
        };
        stderr.keep();
        for n in 0..3_000 {
            stderr.say(n % 1_000 == 0, format!("line {n}\n").as_bytes());
        }
        let lines = kept();
        assert!(lines[0].starts_with("(1997 lines of the log are left out here"));
        assert_eq!(lines[1..4], ["line 0", "line 1000", "line 1999"]);
        assert_eq!((&*lines[4], lines.len()), ("line 2000", 1 + 3 + 1_000));
        // Nobody waits, whatever happens to the one who has to take them.
        stderr.keep();
        for _ in 0..10_000 {
            stderr.say(false, b"x\n");
        }
        let first = kept().swap_remove(0);
        assert!(first.starts_with("(9000 lines"), "{first}");
    }

    #[test]
    fn nobody_waits_for_a_reader_that_is_gone() {
        let (stderr, reader) = pipe();
        for n in 0..5_000 {
            stderr.write(line(n).as_bytes());
        }
        assert!(stderr.is_behind());
        drop(reader);
        stderr.flush();
        assert!(!stderr.is_behind());
        stderr.write(b"to nobody\n");
        assert!(!stderr.is_behind());
    }
}
