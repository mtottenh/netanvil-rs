//! Counts the memory that each thread allocates, for runtimes that cannot limit
//! the memory of a plugin by themselves.
//!
//! The counter belongs to the thread and needs no synchronization, so it costs
//! an addition per allocation.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    // Constant and without a destructor: using it never allocates.
    static ALLOCATED: Cell<isize> = const { Cell::new(0) };
}

/// The bytes that this thread allocated minus those it freed. Only differences
/// have a meaning, because memory moves between threads.
pub(crate) fn allocated() -> isize {
    ALLOCATED.get()
}

fn count(bytes: isize) {
    ALLOCATED.set(ALLOCATED.get().wrapping_add(bytes));
}

struct Counting;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

// SAFETY: everything is left to `System`. Sizes of layouts fit into `isize`.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as isize);
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as isize);
        System.alloc_zeroed(layout)
    }

    unsafe fn dealloc(&self, memory: *mut u8, layout: Layout) {
        count(-(layout.size() as isize));
        System.dealloc(memory, layout)
    }

    unsafe fn realloc(&self, memory: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size as isize - layout.size() as isize);
        System.realloc(memory, layout, size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_what_is_held() {
        let start = allocated();
        let mut bytes: Vec<u8> = Vec::with_capacity(1000);
        assert_eq!(allocated() - start, 1000);
        bytes.reserve_exact(3000);
        assert_eq!(allocated() - start, 3000);
        let zeros = vec![0_u8; 500];
        assert_eq!(allocated() - start, 3500);
        drop(bytes);
        drop(zeros);
        assert_eq!(allocated() - start, 0);
        // Other threads have their own counters.
        let elsewhere = std::thread::spawn(|| {
            let start = allocated();
            std::mem::forget(vec![0_u8; 700]);
            allocated() - start
        });
        assert_eq!(elsewhere.join().unwrap(), 700);
    }
}
