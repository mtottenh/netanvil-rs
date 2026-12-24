//! Room for the sockets of a test in the kernel's table of open files.
//!
//! The table starts with 64 entries and is replaced by a larger one when it is
//! full. In a process with several threads, the one that opens the next file
//! then sleeps until no CPU can still be looking at the old table. That takes 10
//! to 35 ms, and other threads that open a file have to wait as well. An I/O
//! worker is far behind afterwards, opens more connections to catch up, and
//! fills the next table. So the table gets its final size before the start.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// More would take over 8 MB of the kernel's memory.
const MAX_ROOM: usize = 1 << 20;

/// Make room for this many files, as far as the process may open them. The
/// table never shrinks.
pub(crate) fn make_room(files: usize) -> io::Result<()> {
    let files = files.min(limit()?).clamp(1, MAX_ROOM);
    // SAFETY: a new file, which nobody else owns.
    let any = unsafe { own(libc::eventfd(0, libc::EFD_CLOEXEC))? };
    // A file with the highest number needs a table that is large enough.
    let highest = files as libc::c_int - 1;
    // SAFETY: as above.
    unsafe { own(libc::fcntl(any.as_raw_fd(), libc::F_DUPFD_CLOEXEC, highest))? };
    Ok(())
}

/// # Safety
///
/// `result` is that of a system call that opens a file.
unsafe fn own(result: libc::c_int) -> io::Result<OwnedFd> {
    match result {
        -1 => Err(io::Error::last_os_error()),
        fd => Ok(OwnedFd::from_raw_fd(fd)),
    }
}

/// How many files the process may open.
fn limit() -> io::Result<usize> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointer is to a valid, writable struct.
    match unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } {
        0 => Ok(usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX)),
        _ => Err(io::Error::last_os_error()),
    }
}
