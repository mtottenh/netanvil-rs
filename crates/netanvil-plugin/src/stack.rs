//! A second, large stack for interpreters that recurse as deeply as the values
//! of a script are nested. The stacks of threads usually have 2 MiB.

use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::ptr;

/// Only what is used becomes real memory.
const STACK_BYTES: usize = 64 << 20;

/// Not writable, so that an overflow ends the process instead of overwriting
/// other memory. At least as large as the pages of any system.
const GUARD_BYTES: usize = 64 << 10;

struct Stack(*mut libc::c_void);

impl Stack {
    fn new() -> std::io::Result<Self> {
        // SAFETY: creates a new mapping, and then only changes a part of it.
        unsafe {
            let memory = libc::mmap(
                ptr::null_mut(),
                STACK_BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            );
            if memory == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error());
            }
            let stack = Self(memory);
            if libc::mprotect(memory, GUARD_BYTES, libc::PROT_NONE) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(stack)
        }
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        // SAFETY: the mapping belongs to `self`, and nothing runs on it.
        unsafe { libc::munmap(self.0, STACK_BYTES) };
    }
}

thread_local! {
    /// Taken while it is in use.
    static STACK: std::cell::Cell<Option<Stack>> = const { std::cell::Cell::new(None) };
}

/// Run `f` on the large stack of this thread.
pub(crate) fn with_large_stack<R>(f: impl FnOnce() -> R) -> std::io::Result<R> {
    let stack = match STACK.take() {
        Some(stack) => stack,
        None => Stack::new()?,
    };
    // Unwinding must not cross from one stack to the other.
    // SAFETY: the memory is aligned to pages, large enough, and nothing else
    // uses it, because it was taken out of `STACK`.
    let result = unsafe {
        psm::on_stack(stack.0.cast(), STACK_BYTES, || {
            catch_unwind(AssertUnwindSafe(f))
        })
    };
    STACK.set(Some(stack));
    Ok(result.unwrap_or_else(|panic| resume_unwind(panic)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recurse(levels: usize) -> usize {
        let frame = std::hint::black_box([levels; 128]);
        match levels {
            0 => 0,
            _ => recurse(levels - 1) + frame[1] - levels + 1,
        }
    }

    #[test]
    fn allows_deep_recursion() {
        // Over 20 MB of frames. Threads of tests have 2 MiB.
        assert_eq!(with_large_stack(|| recurse(20_000)).unwrap(), 20_000);
        // Calls can nest, and panics arrive.
        let nested = with_large_stack(|| with_large_stack(|| recurse(20_000)).unwrap());
        assert_eq!(nested.unwrap(), 20_000);
        let panic = catch_unwind(|| with_large_stack(|| panic!("expected")));
        assert_eq!(panic.unwrap_err().downcast_ref(), Some(&"expected"));
        assert_eq!(with_large_stack(|| recurse(20_000)).unwrap(), 20_000);
    }
}
