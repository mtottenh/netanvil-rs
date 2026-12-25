//! Writes to stderr that a signal can call off. If nobody reads a pipe or a terminal
//! is paused, a write waits, and with it the thread that should react to the signal.

use std::fs::File;
use std::io::{ErrorKind, Write};
use std::mem::ManuallyDrop;
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Mutex, PoisonError};

/// A pipe that takes anything takes this much.
const CHUNK: usize = libc::PIPE_BUF;

/// How long a reader may take once a signal has arrived, in milliseconds. If one
/// write has waited that long, the others do not wait at all.
const PATIENCE: libc::c_int = 100;

/// Can be read after a signal. Negative until [`prepare`] is called, which `poll`
/// ignores.
static HURRY: AtomicI32 = AtomicI32::new(-1);

/// Before the first signal is handled.
pub fn prepare() -> std::io::Result<()> {
    // SAFETY: it has no requirements.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // It stays open until the program ends.
    HURRY.store(fd, Ordering::SeqCst);
    Ok(())
}

/// From now on, do not wait for the reader. Can be called by a signal handler.
pub fn hurry() {
    let one = 1u64.to_ne_bytes();
    // SAFETY: `write` may be used in handlers, and the buffer is large enough. An
    // error, for which there is no remedy, does not matter to anybody else here.
    unsafe { libc::write(HURRY.load(Ordering::SeqCst), one.as_ptr().cast(), one.len()) };
}

/// What is given to one `write` stays together.
pub struct Stderr;

impl Write for Stderr {
    fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
        static WRITING: Mutex<()> = Mutex::new(());
        // Whoever holds it does not wait after a signal either.
        let _alone = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
        // SAFETY: it is not closed when this is dropped. If somebody else has closed
        // it, writing fails.
        let mut stderr = ManuallyDrop::new(unsafe { File::from_raw_fd(libc::STDERR_FILENO) });
        for mut chunk in text.chunks(CHUNK) {
            while !chunk.is_empty() {
                if !wait_for_reader() {
                    return Err(ErrorKind::TimedOut.into());
                }
                match stderr.write(chunk) {
                    Ok(written) => chunk = &chunk[written..],
                    Err(e)
                        if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(text.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Whether the next write returns at once, with an error or without.
fn wait_for_reader() -> bool {
    static GONE: AtomicBool = AtomicBool::new(false);
    let poll = |hurry: libc::c_int, timeout: libc::c_int| {
        let of = |fd, events| libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let mut fds = [
            of(libc::STDERR_FILENO, libc::POLLOUT),
            of(hurry, libc::POLLIN),
        ];
        // SAFETY: there are two of them.
        unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        fds.map(|fd| fd.revents != 0)
    };
    loop {
        // A handler that interrupts this has called `hurry`.
        match poll(HURRY.load(Ordering::SeqCst), -1) {
            [true, _] => return true,
            [false, true] => break,
            [false, false] => {}
        }
    }
    let patience = match GONE.load(Ordering::Relaxed) {
        true => 0,
        false => PATIENCE,
    };
    let [is_ready, _] = poll(-1, patience);
    GONE.store(!is_ready, Ordering::Relaxed);
    is_ready
}
