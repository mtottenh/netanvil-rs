//! Shared by the sandbox tests of all runtimes.

use std::sync::Once;

/// Keep this process from exhausting the machine if a memory limit is broken:
/// allocations beyond 3 GB fail, which aborts the test.
///
/// Only counts writable private memory, not the address space that runtimes
/// reserve.
pub fn cap_memory() {
    static CAP: Once = Once::new();
    CAP.call_once(|| {
        let bytes = 3 << 30;
        let limit = libc::rlimit {
            rlim_cur: bytes,
            rlim_max: bytes,
        };
        // SAFETY: `limit` is a valid rlimit for the duration of the call.
        let result = unsafe { libc::setrlimit(libc::RLIMIT_DATA, &limit) };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    });
}
