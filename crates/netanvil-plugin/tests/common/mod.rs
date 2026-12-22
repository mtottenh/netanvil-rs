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
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is a valid rlimit for the duration of both calls.
        let result = unsafe {
            libc::getrlimit(libc::RLIMIT_DATA, &mut limit);
            // Keep a lower limit from outside, which must not be raised.
            limit.rlim_max = limit.rlim_max.min(3 << 30);
            limit.rlim_cur = limit.rlim_max;
            libc::setrlimit(libc::RLIMIT_DATA, &limit)
        };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    });
}
