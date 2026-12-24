//! Everything that goes to stderr: messages, the log, and how a test is going.
//!
//! A terminal can stop taking anything, after Ctrl-S or behind a slow connection, and
//! so can a pipe that nobody reads. Whoever writes there has to wait then, and that
//! can be the thread that controls a test. Therefore stderr is opened a second time
//! here, non-blocking, which others with the same terminal or pipe do not notice.
//! What it does not take now is written later.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::Thread;

static STDERR: OnceLock<Stderr> = OnceLock::new();

pub fn get() -> &'static Stderr {
    STDERR.get_or_init(Stderr::open)
}

pub struct Stderr {
    waiting: Mutex<Waiting>,
    /// Goes on when it takes something again.
    helper: OnceLock<Thread>,
}

struct Waiting {
    /// `None` for whatever does not make anybody wait, such as a file, or cannot be
    /// opened again.
    file: Option<File>,
    bytes: Vec<u8>,
    /// How many times something was too much to be kept.
    lost: u64,
}

/// More does not wait.
const MOST: usize = 1 << 20;

impl Stderr {
    fn open() -> Self {
        Self::of(open_again())
    }

    fn of(file: Option<File>) -> Self {
        Self {
            waiting: Mutex::new(Waiting {
                file,
                bytes: Vec::new(),
                lost: 0,
            }),
            helper: OnceLock::new(),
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
        let is_behind = {
            let mut waiting = self.lock();
            waiting.write(bytes);
            !waiting.bytes.is_empty()
        };
        if let Some(helper) = self.helper.get().filter(|_| is_behind) {
            helper.unpark();
        }
    }

    /// Whether something has to wait.
    pub fn is_behind(&self) -> bool {
        !self.lock().bytes.is_empty()
    }

    /// Wait until everything is written, however long that takes.
    pub fn flush(&self) {
        loop {
            let fd = {
                let mut waiting = self.lock();
                waiting.send();
                match &waiting.file {
                    Some(file) if !waiting.bytes.is_empty() => file.as_raw_fd(),
                    _ => return,
                }
            };
            wait_for(fd);
        }
    }
}

impl Waiting {
    fn write(&mut self, bytes: &[u8]) {
        if self.file.is_none() {
            let _ = io::stderr().write_all(bytes);
            return;
        }
        self.send();
        if !self.bytes.is_empty() && self.bytes.len() + bytes.len() > MOST {
            self.lost += 1;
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

/// For the log.
impl Write for &Stderr {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Stderr::write(self, bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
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
    // SAFETY: it only returns a number.
    let is_own_terminal = || unsafe { libc::tcgetpgrp(libc::STDERR_FILENO) } >= 0;
    open("/proc/self/fd/2").or_else(|| is_own_terminal().then(|| open("/dev/tty"))?)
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

/// Wait until it takes something, or is gone.
fn wait_for(fd: RawFd) {
    let mut wanted = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: the pointer is that of one valid entry.
    unsafe { libc::poll(&mut wanted, 1, -1) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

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
        (Stderr::of(Some(write)), read)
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
