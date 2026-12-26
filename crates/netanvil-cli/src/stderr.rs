//! Everything that goes to stderr: messages, the log, and how a test is going.
//!
//! A terminal can stop taking anything, after Ctrl-S or behind a slow connection, and
//! so can a pipe that nobody reads. Whoever writes there has to wait then, and that
//! can be the thread that controls a test. Therefore stderr is opened a second time
//! here, non-blocking, which others with the same terminal or pipe do not notice. A
//! socket cannot be opened again, but each write to it can say that it does not wait.
//! What it does not take now is written later, but the program does not wait for that
//! when a signal has asked it to end.
//!
//! While a view covers the terminal, everything is kept until it is gone.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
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
    hurry: Hurry,
}

struct Waiting {
    /// `None` for whatever does not make anybody wait, such as a file, or cannot be
    /// opened again.
    file: Option<File>,
    is_socket: bool,
    /// It is the terminal where a view can be.
    is_own_terminal: bool,
    bytes: Vec<u8>,
    /// How many times something was too much to be kept.
    lost: u64,
}

/// More does not wait.
const MOST: usize = 1 << 20;

/// How often whoever waits for a reader looks for a signal. To be woken by its handler
/// would take a file, and a program can be short of them.
const LOOK: Duration = Duration::from_millis(50);

impl Stderr {
    fn open() -> Self {
        Self::of(open_again(), is_own_terminal())
    }

    fn of(file: Option<File>, is_own_terminal: bool) -> Self {
        let kind = file
            .as_ref()
            .and_then(metadata)
            .map(|file| file.file_type());
        Self {
            waiting: Mutex::new(Waiting {
                file,
                is_socket: kind.is_some_and(|kind| kind.is_socket()),
                is_own_terminal,
                bytes: Vec::new(),
                lost: 0,
            }),
            helper: OnceLock::new(),
            keeper: OnceLock::new(),
            hurry: Hurry {
                is_on: AtomicBool::new(false),
                patience: Duration::from_millis(100),
                is_hopeless: AtomicBool::new(false),
            },
        }
    }

    /// A signal has asked this program to end: from now on, do not wait for somebody who
    /// reads nothing. Can be called by a signal handler.
    pub fn hurry(&self) {
        self.hurry.is_on.store(true, SeqCst);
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
            while let Some(fd) = self.send() {
                wait_for(fd, None);
            }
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
        self.lock().write(bytes, &self.hurry);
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

    /// Wait until the view is gone and everything is written, however long that takes, or
    /// after a signal, until nobody reads.
    pub fn flush(&self) {
        self.wait_for_terminal();
        while let Some(fd) = self.send() {
            if !self.hurry.wait_for_reader(fd) {
                return;
            }
        }
    }

    /// Wait until the view is gone from the terminal, unless a signal is more important.
    pub fn wait_for_terminal(&self) {
        netanvil_dashboard::wait_until_gone(self.hurry.patience());
    }

    /// Give up the second one for good, so that whoever reads it knows when the first one is
    /// closed, too, that this was all.
    pub fn close_again(&self) {
        self.lock().file = None;
    }

    /// Give it what it takes now. Returns whom to wait for if that was not all.
    fn send(&self) -> Option<RawFd> {
        let mut waiting = self.lock();
        waiting.send();
        let file = waiting.file.as_ref().filter(|_| waiting.is_behind());
        file.map(File::as_raw_fd)
    }
}

/// Whether a signal has asked this program to end, and what that means for whoever waits
/// for a reader.
struct Hurry {
    is_on: AtomicBool,
    /// How long a reader may take nothing then.
    patience: Duration,
    /// One of them took nothing for that long. Then the others do not wait at all.
    is_hopeless: AtomicBool,
}

impl Hurry {
    /// `None` is as long as it takes.
    fn patience(&self) -> Option<Duration> {
        self.is_on.load(SeqCst).then_some(self.patience)
    }

    /// Wait until somebody has read something, or is gone. Returns false if that takes too
    /// long.
    fn wait_for_reader(&self, fd: RawFd) -> bool {
        while !self.is_on.load(SeqCst) {
            if wait_for(fd, Some(LOOK)) {
                return true;
            }
        }
        wait_for(fd, Some(self.patience))
    }

    /// For what cannot be opened again, such as the terminal of another user.
    fn write_all(&self, bytes: &[u8]) {
        // Whatever takes anything takes this much.
        for part in bytes.chunks(libc::PIPE_BUF) {
            let is_ready = match self.is_hopeless.load(SeqCst) {
                true => wait_for(libc::STDERR_FILENO, Some(Duration::ZERO)),
                false => self.wait_for_reader(libc::STDERR_FILENO),
            };
            self.is_hopeless.store(!is_ready, SeqCst);
            if !is_ready || io::stderr().write_all(part).is_err() {
                return;
            }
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
        waiting.add(&kept.take(), &self.hurry);
        drop(waiting);
        let end = Instant::now() + patience;
        while let Some(fd) = self.send() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            wait_for(fd, Some(left));
        }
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

    fn write(&mut self, bytes: &[u8], hurry: &Hurry) {
        self.send();
        if !self.bytes.is_empty() && self.bytes.len() + bytes.len() > MOST {
            self.lost += 1;
            return;
        }
        self.add(bytes, hurry);
    }

    fn add(&mut self, bytes: &[u8], hurry: &Hurry) {
        if self.file.is_none() {
            if self.is_own_terminal {
                netanvil_dashboard::wait_until_gone(hurry.patience());
            }
            hurry.write_all(bytes);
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
            let written = match self.is_socket {
                true => send_now(file, &self.bytes[sent..]),
                false => file.write(&self.bytes[sent..]),
            };
            match written {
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

/// Give this socket what it takes now. The others that have it would notice if it was
/// non-blocking itself.
fn send_now(socket: &File, bytes: &[u8]) -> io::Result<usize> {
    let (start, length) = (bytes.as_ptr().cast(), bytes.len());
    // SAFETY: there are so many bytes.
    let sent = unsafe { libc::send(socket.as_raw_fd(), start, length, libc::MSG_DONTWAIT) };
    usize::try_from(sent).map_err(|_| io::Error::last_os_error())
}

/// Not a file: opened again, it would be written from its start.
fn open_again() -> Option<File> {
    let kind = metadata(&io::stderr())?.file_type();
    if kind.is_socket() {
        let copy = io::stderr().as_fd().try_clone_to_owned();
        return copy.ok().map(File::from);
    }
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

pub fn metadata(stream: &impl AsFd) -> Option<std::fs::Metadata> {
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

/// Wait until it takes something or is gone. Returns false if the time is over before.
fn wait_for(fd: RawFd, time: Option<Duration>) -> bool {
    let mut wanted = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    let ms = time.map_or(-1, |time| time.as_micros().div_ceil(1_000) as i32);
    // SAFETY: the pointer is that of one valid entry.
    unsafe { libc::poll(&mut wanted, 1, ms) };
    wanted.revents != 0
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

    /// Like the one that systemd gives to a service.
    fn socket() -> (Stderr, File) {
        let (write, read) = std::os::unix::net::UnixStream::pair().unwrap();
        let [write, read] = [write, read].map(|end| File::from(std::os::fd::OwnedFd::from(end)));
        (Stderr::of(Some(write), false), read)
    }

    fn line(n: usize) -> String {
        format!("line {n:>6} {}\n", "x".repeat(100))
    }

    #[test]
    fn nobody_waits_for_a_reader_and_nothing_is_lost() {
        for (stderr, mut reader) in [pipe(), socket()] {
            for n in 0..5_000 {
                stderr.write(line(n).as_bytes());
            }
            assert!(stderr.is_behind(), "there is not so much room");
            let expected: String = (0..5_000).map(line).collect();
            let text = std::thread::scope(|scope| {
                scope.spawn(|| stderr.flush());
                read(&mut reader, expected.len())
            });
            assert!(text == expected);
            assert!(!stderr.is_behind());
            stderr.write(b"and on\n");
            assert_eq!(read(&mut reader, 7), "and on\n");
        }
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

    /// Such as a pager that nobody scrolls.
    #[test]
    fn after_a_signal_nobody_waits_for_a_reader_who_takes_nothing() {
        let (stderr, _reader) = pipe();
        (0..5_000).for_each(|n| stderr.write(line(n).as_bytes()));
        let (done, is_done) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                // It begins before the signal, and the next one afterwards.
                for _ in 0..2 {
                    stderr.flush();
                    done.send(()).unwrap();
                }
            });
            let a_while = Duration::from_millis(200);
            assert!(is_done.recv_timeout(a_while).is_err());
            stderr.hurry();
            for _ in 0..2 {
                // If this hangs, so does the test, and says where.
                is_done.recv().unwrap();
            }
        });
        assert!(stderr.is_behind());
    }

    #[test]
    fn after_a_signal_whoever_reads_gets_the_rest() {
        let (mut stderr, mut reader) = pipe();
        // Such a reader may be slow, too.
        stderr.hurry.patience = Duration::from_secs(60);
        stderr.hurry();
        (0..5_000).for_each(|n| stderr.write(line(n).as_bytes()));
        assert!(stderr.is_behind());
        let expected: String = (0..5_000).map(line).collect();
        std::thread::scope(|scope| {
            let read = scope.spawn(|| read(&mut reader, expected.len()));
            stderr.flush();
            assert!(!stderr.is_behind());
            assert!(read.join().unwrap() == expected);
        });
    }

    #[test]
    fn nobody_waits_for_a_reader_that_is_gone() {
        for (stderr, reader) in [pipe(), socket()] {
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
}
