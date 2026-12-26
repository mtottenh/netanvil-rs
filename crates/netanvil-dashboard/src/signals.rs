//! Signals, as far as the terminal has to be restored for them, or a view has an
//! answer to them.
//!
//! Handlers only write a byte to a pipe, which the thread of the view reads. If that
//! thread should ever hang, handlers can still end the process.

use std::ffi::c_int;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::SeqCst};
use std::time::Duration;

use crate::terminal::{self, poll};

/// What the thread of the view is woken up for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// The process has received SIGINT, and handles that itself.
    Interrupted,
    /// The same for any other signal.
    Terminated,
    /// A signal whose default action ends the process.
    End(c_int),
    /// SIGTSTP.
    Stop,
    /// SIGCONT: it goes on after it was stopped.
    GoesOn,
    /// Somebody has something to tell with other means.
    Look,
}

/// Handlers write to the second end, and the thread of the view reads from the first one.
/// Both are -1 before that is opened. It is never closed.
static PIPE: [AtomicI32; 2] = [const { AtomicI32::new(-1) }; 2];
/// How often one came that ends the process.
static ENDS: AtomicU32 = AtomicU32::new(0);
/// Ctrl-C was pressed in the view, and only this process knows it.
static IS_CTRL_C_OURS: AtomicBool = AtomicBool::new(false);

// These are no numbers of signals.
const LOOK: u8 = 0;
const INTERRUPTED: u8 = 254;
const TERMINATED: u8 = 255;

/// The end of the pipe that is read.
pub struct Wakes(c_int);

/// Calls nothing that a signal handler may not call.
fn wake(signal: u8) {
    // SAFETY: the pointer is valid. If the pipe is full, there is enough to wake up for.
    unsafe { libc::write(PIPE[1].load(SeqCst), std::ptr::from_ref(&signal).cast(), 1) };
}

/// Wake up the thread of the view.
pub fn look() {
    wake(LOOK);
}

/// The process handles this signal itself, and stops the test because of it. That is said
/// in the view, if there is one. Whoever has pressed Ctrl-C there wants to see the end, but
/// any other signal can be followed by one that nobody can handle, so the view goes. Can be
/// called by a signal handler.
pub fn received(signal: c_int) {
    let byte = match signal {
        libc::SIGINT => INTERRUPTED,
        _ => TERMINATED,
    };
    undisturbed(|| wake(byte));
}

impl Wakes {
    /// Of all that comes from now on.
    pub fn new() -> io::Result<Self> {
        if PIPE[1].load(SeqCst) < 0 {
            let mut ends = [-1; 2];
            // SAFETY: there is room for both. Neither may block or be inherited.
            unsafe {
                if libc::pipe(ends.as_mut_ptr()) != 0 {
                    return Err(io::Error::last_os_error());
                }
                for end in ends {
                    libc::fcntl(end, libc::F_SETFL, libc::O_NONBLOCK);
                    libc::fcntl(end, libc::F_SETFD, libc::FD_CLOEXEC);
                }
            }
            for (end, new) in PIPE.iter().zip(ends) {
                end.store(new, SeqCst);
            }
        }
        ENDS.store(0, SeqCst);
        let this = Self(PIPE[0].load(SeqCst));
        while !this.read().is_empty() {}
        Ok(this)
    }

    pub fn fd(&self) -> c_int {
        self.0
    }

    /// All that came since the last time.
    pub fn read(&self) -> Vec<Wake> {
        let mut buf = [0_u8; 64];
        // SAFETY: the pointer and the length are those of a slice.
        let read = unsafe { libc::read(self.0, buf.as_mut_ptr().cast(), buf.len()) };
        let read = &buf[..usize::try_from(read).unwrap_or(0)];
        let wakes = read.iter().map(|byte| match *byte {
            LOOK => Wake::Look,
            INTERRUPTED => Wake::Interrupted,
            TERMINATED => Wake::Terminated,
            signal => match c_int::from(signal) {
                libc::SIGTSTP => Wake::Stop,
                libc::SIGCONT => Wake::GoesOn,
                signal => Wake::End(signal),
            },
        });
        wakes.collect()
    }
}

/// Keep the number of the last error for what was interrupted.
fn undisturbed(work: impl FnOnce()) {
    #[cfg(target_os = "linux")]
    // SAFETY: the pointer is valid in every thread.
    let errno = unsafe { &mut *libc::__errno_location() };
    #[cfg(target_os = "linux")]
    let before = *errno;
    work();
    #[cfg(target_os = "linux")]
    {
        *errno = before;
    }
}

extern "C" fn tell(signal: c_int) {
    undisturbed(|| wake(signal as u8));
}

/// The thread of the view has something to print before the process ends. The second
/// signal does not wait for that.
extern "C" fn end(signal: c_int) {
    undisturbed(|| match ENDS.fetch_add(1, SeqCst) {
        0 => wake(signal as u8),
        _ => end_now(signal),
    });
}

/// Something is so wrong that nobody can be asked for anything.
extern "C" fn end_at_once(signal: c_int) {
    end_now(signal);
}

/// What a signal does if nobody handles it, without the view on the screen. Calls
/// nothing that a signal handler may not call.
pub fn end_now(signal: c_int) {
    terminal::restore(terminal::PATIENCE);
    pass_ctrl_c_on();
    // SAFETY: the default action runs no code of this process.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
        // In a handler of the same signal, it waits until this returns. In a thread
        // that blocks signals, it does not come at all.
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, signal);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

/// Handles signals until it is dropped. Those that were ignored, as with `nohup`,
/// stay ignored.
#[derive(Default)]
pub struct Handlers(Vec<(c_int, libc::sigaction)>);

impl Handlers {
    fn add(&mut self, signal: c_int, handler: extern "C" fn(c_int)) {
        if is_ignored(signal) {
            return;
        }
        // SAFETY: all zeros is a valid action, the pointers are valid, and handlers
        // only call what is allowed there.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            let mut before: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, &action, &mut before);
            self.0.push((signal, before));
        }
    }

    /// For the time that the view is on the screen.
    pub fn of_view() -> Self {
        let mut this = Self::default();
        this.add(libc::SIGTSTP, tell);
        this.add(libc::SIGCONT, tell);
        this
    }

    /// For the whole test. `ends` are signals that end the process.
    pub fn of_test(ends: &[c_int]) -> Self {
        let mut this = Self::default();
        for signal in ends {
            this.add(*signal, end);
        }
        this.add(libc::SIGABRT, end_at_once);
        this
    }
}

impl Drop for Handlers {
    fn drop(&mut self) {
        for (signal, before) in &self.0 {
            // SAFETY: the pointer is valid.
            unsafe { libc::sigaction(*signal, before, std::ptr::null_mut()) };
        }
    }
}

/// Signals are for other threads. So a handler never interrupts the one of the view
/// while it writes to the terminal.
pub fn block() {
    let own = [
        libc::SIGABRT,
        libc::SIGBUS,
        libc::SIGFPE,
        libc::SIGILL,
        libc::SIGSEGV,
        libc::SIGTRAP,
    ];
    // SAFETY: the pointers are valid.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigfillset(&mut set);
        for signal in own {
            libc::sigdelset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
}

/// Send the signal of a key that sends none in the view. As without the view, it is for
/// all processes in front of the terminal.
pub fn send_to_all(signal: c_int) {
    // SAFETY: this only sends a signal.
    unsafe { libc::kill(0, signal) };
}

/// Ctrl-C, which only this process gets for now: it needs some time to end its test, and
/// whoever runs it may not wait for that. Python's `subprocess.run` kills it 0.25 seconds
/// after this signal, and then nobody could restore the terminal.
pub fn interrupt() {
    if is_ignored(libc::SIGINT) {
        // Then the end of this process has nothing to do with it.
        return send_to_all(libc::SIGINT);
    }
    IS_CTRL_C_OURS.store(true, SeqCst);
    // SAFETY: this only sends a signal.
    unsafe { libc::kill(libc::getpid(), libc::SIGINT) };
}

/// To be called when a signal ends this process. If that is Ctrl-C from the view, the others
/// in front of the terminal get it now, after `work`, and this process gets it once more: a
/// script that runs it ends as well.
pub fn interrupt_others(work: impl FnOnce()) {
    if IS_CTRL_C_OURS.load(SeqCst) {
        // Something else may end this process before `work` is done.
        let mut handlers = Handlers::default();
        for signal in [libc::SIGHUP, libc::SIGQUIT, libc::SIGTERM] {
            handlers.add(signal, end_at_once);
        }
        work();
        pass_ctrl_c_on();
    }
}

/// Calls nothing that a signal handler may not call.
fn pass_ctrl_c_on() {
    if IS_CTRL_C_OURS.swap(false, SeqCst) {
        send_to_all(libc::SIGINT);
    }
}

/// Stop, as Ctrl-Z does it, and return when it goes on. `everybody` stops the other
/// processes of this pipeline, too. Returns what came meanwhile. If there is no
/// [`Wake::GoesOn`] in it, the process was not stopped: nothing can stop one that has
/// nobody who would let it go on.
pub fn stop(wakes: &Wakes, everybody: bool) -> Vec<Wake> {
    // SAFETY: the default action runs no code of this process.
    let before = unsafe { libc::signal(libc::SIGTSTP, libc::SIG_DFL) };
    match everybody {
        true => send_to_all(libc::SIGTSTP),
        // SAFETY: this only sends a signal.
        false => unsafe {
            libc::kill(libc::getpid(), libc::SIGTSTP);
        },
    }
    let mut came = Vec::new();
    // The signal takes a moment to arrive. The process then stands still in here, and
    // when it goes on, the time may be over before the handler has run.
    for ms in [1_000, 100] {
        let mut wanted = [libc::pollfd {
            fd: wakes.fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        poll(&mut wanted, Some(Duration::from_millis(ms)));
        came.extend(wakes.read());
        if came.contains(&Wake::GoesOn) {
            break;
        }
    }
    // SAFETY: it is what was there before.
    unsafe { libc::signal(libc::SIGTSTP, before) };
    came
}

/// Whether somebody has decided that this signal does nothing here.
pub fn is_ignored(signal: c_int) -> bool {
    // SAFETY: all zeros is a valid action, and this only reads.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut action);
        action.sa_sigaction == libc::SIG_IGN
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shells send SIGCONT together with the signal that ends a stopped job, and so
    /// does the kernel when a terminal is gone.
    #[test]
    fn signals_that_come_together_are_told_apart() {
        let _alone = ALONE.lock();
        let wakes = Wakes::new().unwrap();
        assert_eq!(wakes.read(), []);
        for signal in [libc::SIGTERM, libc::SIGCONT, libc::SIGINT] {
            tell(signal);
        }
        look();
        // These are not for the view, which only hears of them.
        received(libc::SIGINT);
        received(libc::SIGTERM);
        let expected = [
            Wake::End(libc::SIGTERM),
            Wake::GoesOn,
            Wake::End(libc::SIGINT),
            Wake::Look,
            Wake::Interrupted,
            Wake::Terminated,
        ];
        assert_eq!(wakes.read(), expected);
        assert_eq!(wakes.read(), []);
    }

    /// They may come between a call that fails and the look at its error.
    #[cfg(target_os = "linux")]
    #[test]
    fn handlers_do_not_change_the_last_error() {
        let _alone = ALONE.lock();
        let _wakes = Wakes::new().unwrap();
        // SAFETY: the pointer is valid in this thread.
        let last = |new| unsafe { std::mem::replace(&mut *libc::__errno_location(), new) };
        // Until the pipe takes nothing more, so that writing to it fails.
        last(0);
        while last(0) == 0 {
            wake(LOOK);
        }
        for (handler, signal) in [
            (tell as extern "C" fn(c_int), libc::SIGCONT),
            (end, libc::SIGTERM),
        ] {
            last(libc::EXDEV);
            handler(signal);
            assert_eq!(last(0), libc::EXDEV, "{signal}");
        }
        last(libc::EXDEV);
        received(libc::SIGINT);
        assert_eq!(last(0), libc::EXDEV);
    }

    /// There is one pipe for the whole process.
    static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
}
