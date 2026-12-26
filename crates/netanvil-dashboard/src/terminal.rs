//! The terminal itself.
//!
//! It is opened a second time here, non-blocking, which does not reach the shell or
//! the other output of this process. Nothing waits for it: what it does not take
//! stays here until it does, and meanwhile nothing new is drawn.
//!
//! Whatever ends the view or this process has to leave the terminal as it was.
//! [`restore`] does that, from every thread and from a signal handler.

use std::cell::UnsafeCell;
use std::ffi::c_int;
use std::io;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use crate::paint::{self, Painter};

/// The view is on the screen. Whoever clears this restores the terminal.
static IS_SHOWN: AtomicBool = AtomicBool::new(false);
/// Somebody writes to the terminal or changes its settings.
static IS_BUSY: AtomicBool = AtomicBool::new(false);
/// Never closed, so that a signal handler cannot hit another file with this number.
static TTY: AtomicI32 = AtomicI32::new(-1);
static BEFORE: Settings = Settings(UnsafeCell::new(MaybeUninit::uninit()));
/// BEFORE can be read.
static IS_KNOWN: AtomicBool = AtomicBool::new(false);

/// The settings of the terminal before the view.
struct Settings(UnsafeCell<MaybeUninit<libc::termios>>);

// SAFETY: `enter` writes them while it has IS_BUSY, and not while IS_KNOWN is set. All
// others only read them, and only while it is.
unsafe impl Sync for Settings {}

/// Another screen, no cursor, pasted text with marks, and no new line behind the last
/// column.
const BEGIN: &[u8] = b"\x1b[?1049h\x1b[?25l\x1b[?2004h\x1b[?7l\x1b[0m\x1b[2J";
/// All of that back. The screen is cleared for terminals that have only one.
const END: &[u8] = b"\x1b[0m\x1b[2J\x1b[H\x1b[?7h\x1b[?2004l\x1b[?25h\x1b[?1049l";
/// How much of END the terminal has not taken yet, after the view.
static LEFT: AtomicUsize = AtomicUsize::new(0);

/// How long a terminal has that takes nothing. Then [`is_gone`] does the rest.
pub const PATIENCE: Duration = Duration::from_secs(1);

/// Whether the view is on the screen, so that nothing else may be written there.
pub fn is_shown() -> bool {
    IS_SHOWN.load(SeqCst)
}

/// Take IS_BUSY. Returns whether that was possible: others have it for much less than a
/// millisecond, unless this has interrupted them, or the terminal takes nothing. Then
/// there is no use in waiting.
fn lock() -> bool {
    for _ in 0..100 {
        if !IS_BUSY.swap(true, SeqCst) {
            return true;
        }
        // SAFETY: without descriptors, this only waits.
        unsafe { libc::poll(std::ptr::null_mut(), 0, 1) };
    }
    false
}

/// Only for whoever has it.
fn unlock() {
    IS_BUSY.store(false, SeqCst);
}

/// Leave the view, if it is there. Calls nothing that a signal handler may not call.
/// Returns whether there was something to do.
pub fn restore(patience: Duration) -> bool {
    // The process can end as soon as this returns. So if somebody else is at it, let them
    // finish, or do what matters most in their place.
    let is_alone = lock();
    let was_shown = IS_SHOWN.swap(false, SeqCst);
    let (tty, until) = (TTY.load(SeqCst), Instant::now() + patience);
    // First, because it never waits: another signal may end the process meanwhile.
    if (was_shown || !is_alone) && IS_KNOWN.load(SeqCst) {
        // SAFETY: see `Settings`. What was typed for the view is not for the shell.
        unsafe {
            libc::tcflush(tty, libc::TCIFLUSH);
            libc::tcsetattr(tty, libc::TCSANOW, (*BEFORE.0.get()).as_ptr());
        }
    }
    if was_shown {
        LEFT.store(END.len(), SeqCst);
        while !send_end() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            wait_for_room(Some(left));
        }
    }
    if is_alone {
        unlock();
    }
    was_shown
}

/// Go on with END. Returns whether that was all.
fn send_end() -> bool {
    let left = LEFT.load(SeqCst);
    if left > 0 {
        // If the terminal is gone, there is nothing to restore.
        let written = write(TTY.load(SeqCst), &END[END.len() - left..]).unwrap_or(left);
        LEFT.store(left - written, SeqCst);
    }
    LEFT.load(SeqCst) == 0
}

fn wait_for_room(time: Option<Duration>) {
    let mut wanted = [libc::pollfd {
        fd: TTY.load(SeqCst),
        events: libc::POLLOUT,
        revents: 0,
    }];
    poll(&mut wanted, time);
}

/// Whether the normal screen is there, or was never gone, so that something can be
/// printed. If the terminal took nothing for so long that [`restore`] gave up, this
/// goes on with it, and does not wait.
pub fn is_gone() -> bool {
    if LEFT.load(SeqCst) == 0 {
        return !is_shown();
    }
    // Else somebody else is at it.
    let is_free = !IS_BUSY.swap(true, SeqCst);
    if is_free {
        send_end();
        unlock();
    }
    is_free && LEFT.load(SeqCst) == 0
}

/// Wait until the terminal has taken all that [`restore`] had to leave out. `None` waits as
/// long as it takes.
pub fn wait_until_gone(patience: Option<Duration>) {
    let until = patience.map(|patience| Instant::now() + patience);
    while LEFT.load(SeqCst) > 0 && !is_gone() {
        let left = until.map(|until| until.saturating_duration_since(Instant::now()));
        if left.is_some_and(|left| left.is_zero()) {
            return;
        }
        wait_for_room(left);
    }
}

/// As many as it takes at once, which can be none.
fn write(tty: c_int, bytes: &[u8]) -> io::Result<usize> {
    // SAFETY: the pointer and the length are those of a slice.
    let written = unsafe { libc::write(tty, bytes.as_ptr().cast(), bytes.len()) };
    usize::try_from(written).or_else(|_| not_now())
}

/// Nothing is wrong if a terminal does not take or have anything.
fn not_now() -> io::Result<usize> {
    let error = io::Error::last_os_error();
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(0),
        _ => Err(error),
    }
}

/// Wait until one of them is ready, a signal comes, or the time is over. `None` waits
/// as long as it takes.
pub fn poll(wanted: &mut [libc::pollfd], time: Option<Duration>) {
    let time = time.map_or(-1, |time| {
        let ms = time.as_micros().div_ceil(1_000);
        c_int::try_from(ms).unwrap_or(c_int::MAX)
    });
    // SAFETY: the pointer and the length are those of a slice.
    unsafe { libc::poll(wanted.as_mut_ptr(), wanted.len() as _, time) };
}

pub struct Terminal {
    tty: c_int,
    painter: Painter,
    /// What it has not taken yet.
    unsent: Vec<u8>,
}

impl Terminal {
    /// Why the view cannot be shown here, if that is so. Changes nothing yet.
    pub fn open() -> Result<Self, String> {
        if !cfg!(target_os = "linux") {
            return Err("it needs Linux".into());
        }
        match std::env::var_os("TERM") {
            Some(term) if term == "dumb" => {
                return Err("this terminal cannot show it (TERM=dumb)".into())
            }
            Some(term) if !term.is_empty() => {}
            _ => return Err("TERM is not set, so there is no terminal".into()),
        }
        if TTY.load(SeqCst) < 0 {
            let flags = libc::O_RDWR | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC;
            // SAFETY: the path ends with a zero.
            let tty = unsafe { libc::open(c"/dev/tty".as_ptr(), flags) };
            if tty < 0 {
                let error = io::Error::last_os_error();
                return Err(match error.raw_os_error() {
                    Some(libc::ENXIO) => "there is no terminal".into(),
                    _ => format!("cannot open /dev/tty: {error}"),
                });
            }
            TTY.store(tty, SeqCst);
        }
        let this = Self {
            tty: TTY.load(SeqCst),
            painter: Painter::default(),
            unsent: Vec::new(),
        };
        match this.is_ours() {
            true => Ok(this),
            false => Err("this runs in the background".into()),
        }
    }

    /// Whether this process is in the foreground. If not, touching the terminal would
    /// stop it.
    pub fn is_ours(&self) -> bool {
        // SAFETY: both only return a number.
        unsafe { libc::tcgetpgrp(self.tty) == libc::getpgrp() }
    }

    /// Begin to show the view.
    pub fn enter(&mut self) -> io::Result<()> {
        if !lock() {
            return Err(io::ErrorKind::ResourceBusy.into());
        }
        let mut settings = MaybeUninit::uninit();
        // SAFETY: the pointers are valid. Settings are written only if they are read
        // successfully, and `BEFORE` is ours, see `Settings`.
        let result = unsafe {
            match libc::tcgetattr(self.tty, settings.as_mut_ptr()) {
                0 => {
                    let mut raw = settings.assume_init();
                    IS_KNOWN.store(false, SeqCst);
                    *BEFORE.0.get() = settings;
                    IS_KNOWN.store(true, SeqCst);
                    LEFT.store(0, SeqCst);
                    libc::cfmakeraw(&mut raw);
                    // Before the change, so that nothing can happen in between.
                    IS_SHOWN.store(true, SeqCst);
                    libc::tcsetattr(self.tty, libc::TCSANOW, &raw)
                }
                error => error,
            }
        };
        let result = match result {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        };
        unlock();
        if result.is_ok() {
            self.unsent = BEGIN.to_vec();
            self.painter.forget();
        }
        result
    }

    pub fn fd(&self) -> c_int {
        self.tty
    }

    /// Whether there is something that it has not taken yet.
    pub fn is_behind(&self) -> bool {
        !self.unsent.is_empty()
    }

    pub fn area(&self) -> Rect {
        let mut size = MaybeUninit::<libc::winsize>::zeroed();
        // SAFETY: the pointer is valid, and all zeros is a size.
        let size = unsafe {
            libc::ioctl(self.tty, libc::TIOCGWINSZ, size.as_mut_ptr());
            size.assume_init()
        };
        paint::area(size.ws_col, size.ws_row)
    }

    /// Draw everything again, whatever is on the screen.
    pub fn forget(&mut self) {
        self.painter.forget();
    }

    /// Only if nothing [`is_behind`](Self::is_behind). Sent with [`Self::send`].
    pub fn draw(&mut self, screen: Buffer) {
        self.painter.paint(screen, &mut self.unsent);
    }

    /// Give the terminal what it takes. An error means that it is gone, or that the
    /// view was left.
    pub fn send(&mut self) -> io::Result<()> {
        if self.unsent.is_empty() {
            return Ok(());
        }
        // Whoever has it for so long restores the terminal.
        let is_alone = lock();
        let written = match is_alone && is_shown() {
            true => write(self.tty, &self.unsent),
            false => Err(io::ErrorKind::NotConnected.into()),
        };
        if is_alone {
            unlock();
        }
        self.unsent.drain(..written?);
        Ok(())
    }

    /// What was typed. Empty if there is nothing, an error if the terminal is gone.
    pub fn read<'a>(&self, buf: &'a mut [u8]) -> io::Result<&'a [u8]> {
        // SAFETY: the pointer and the length are those of a slice.
        let read = unsafe { libc::read(self.tty, buf.as_mut_ptr().cast(), buf.len()) };
        match usize::try_from(read) {
            // In this mode, a terminal that has nothing says so with an error.
            Ok(0) if !buf.is_empty() => Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => Ok(&buf[..read]),
            Err(_) => not_now().map(|none| &buf[..none]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The process ends when this returns, for example because of a second signal. Then
    /// whoever has begun to restore the terminal has to be done with that.
    #[test]
    fn restoring_waits_for_whoever_is_at_it() {
        assert!(lock());
        let begin = Instant::now();
        assert!(!restore(Duration::ZERO));
        assert!(begin.elapsed() >= Duration::from_millis(100));
        assert!(!lock(), "it is still theirs");
        unlock();
        assert!(!restore(Duration::ZERO));
        assert!(lock(), "it is free again");
        unlock();
    }
}
