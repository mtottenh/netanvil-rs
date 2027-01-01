//! Counts the memory of each interpreter.
//!
//! Python has an allocator for small objects, which gets its memory in large
//! pieces, and takes everything else from the C library. Both are replaced with
//! functions that count and then call the original, so that most allocations of
//! a script cost nothing more.
//!
//! What is allocated belongs to the interpreter that this thread runs at that
//! moment. Extension modules can have allocators of their own, which are not
//! seen here.

use std::cell::{Cell, UnsafeCell};
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::ptr::{null, null_mut};

#[cfg(target_vendor = "apple")]
use libc::malloc_size as usable_size;
#[cfg(not(target_vendor = "apple"))]
use libc::malloc_usable_size as usable_size;
use pyo3_ffi::*;

/// What an interpreter holds and may hold.
#[derive(Default)]
pub(crate) struct Account {
    /// Less than zero if it has freed what it did not allocate.
    held: Cell<isize>,
    /// `None` while the host works for the interpreter.
    limit: Cell<Option<isize>>,
    refused: Cell<bool>,
}

impl Account {
    /// Refuse what goes beyond `limit` bytes from now on.
    pub(crate) fn limit_to(&self, limit: usize) {
        self.limit.set(Some(limit as isize));
        self.refused.set(false);
    }

    pub(crate) fn lift_limit(&self) {
        self.limit.set(None);
    }

    /// Whether anything was refused since the last `limit_to`.
    pub(crate) fn has_refused(&self) -> bool {
        self.refused.get()
    }

    pub(crate) fn held(&self) -> usize {
        self.held.get().max(0) as usize
    }

    fn admit(&self, more: usize) -> bool {
        let fits = match self.limit.get() {
            Some(limit) => isize::try_from(more)
                .ok()
                .and_then(|more| self.held.get().checked_add(more))
                .is_some_and(|sum| sum <= limit),
            None => true,
        };
        if !fits {
            self.refused.set(true);
        }
        fits
    }
}

thread_local! {
    static CURRENT: Cell<*const Account> = const { Cell::new(null()) };
}

/// Let `account` pay for the allocations of this thread, and return who did so
/// before. It has to stay where it is until it is replaced.
pub(crate) fn charge(account: *const Account) -> *const Account {
    CURRENT.replace(account)
}

fn with_account<R>(f: impl FnOnce(&Account) -> R) -> Option<R> {
    // SAFETY: whoever has set it keeps it in its place until it is replaced.
    unsafe { CURRENT.get().as_ref() }.map(f)
}

fn admit(more: usize) -> bool {
    with_account(|account| account.admit(more)).unwrap_or(true)
}

fn add(bytes: isize) {
    with_account(|account| account.held.set(account.held.get() + bytes));
}

/// The size of what the C library has allocated.
fn size(memory: *mut c_void) -> isize {
    // SAFETY: null, or from the allocator of the C library.
    unsafe { usable_size(memory) as isize }
}

/// The functions that were there before.
struct Originals {
    raw: UnsafeCell<MaybeUninit<PyMemAllocatorEx>>,
    arena: UnsafeCell<MaybeUninit<PyObjectArenaAllocator>>,
}

// SAFETY: written once by `install`, before Python has any thread.
unsafe impl Sync for Originals {}

static ORIGINALS: Originals = Originals {
    raw: UnsafeCell::new(MaybeUninit::uninit()),
    arena: UnsafeCell::new(MaybeUninit::uninit()),
};

fn raw() -> &'static PyMemAllocatorEx {
    // SAFETY: only called by the functions that `install` has put in place.
    unsafe { (*ORIGINALS.raw.get()).assume_init_ref() }
}

fn arena() -> &'static PyObjectArenaAllocator {
    // SAFETY: as above.
    unsafe { (*ORIGINALS.arena.get()).assume_init_ref() }
}

/// Call an original function. Python always sets all of them.
macro_rules! original {
    ($allocator:expr, $function:ident, $($argument:expr),*) => {{
        let allocator = $allocator;
        allocator.$function.expect("set by Python")(allocator.ctx, $($argument),*)
    }};
}

extern "C" fn malloc(_: *mut c_void, bytes: usize) -> *mut c_void {
    if !admit(bytes) {
        return null_mut();
    }
    let memory = original!(raw(), malloc, bytes);
    add(size(memory));
    memory
}

extern "C" fn calloc(_: *mut c_void, count: usize, each: usize) -> *mut c_void {
    if !admit(count.saturating_mul(each)) {
        return null_mut();
    }
    let memory = original!(raw(), calloc, count, each);
    add(size(memory));
    memory
}

extern "C" fn realloc(_: *mut c_void, old: *mut c_void, bytes: usize) -> *mut c_void {
    let before = size(old);
    if !admit(bytes.saturating_sub(before as usize)) {
        return null_mut();
    }
    let memory = original!(raw(), realloc, old, bytes);
    if !memory.is_null() {
        add(size(memory) - before);
    }
    memory
}

extern "C" fn free(_: *mut c_void, memory: *mut c_void) {
    add(-size(memory));
    original!(raw(), free, memory);
}

extern "C" fn allocate_arena(_: *mut c_void, bytes: usize) -> *mut c_void {
    if !admit(bytes) {
        return null_mut();
    }
    let memory = original!(arena(), alloc, bytes);
    if !memory.is_null() {
        add(bytes as isize);
    }
    memory
}

extern "C" fn free_arena(_: *mut c_void, memory: *mut c_void, bytes: usize) {
    add(-(bytes as isize));
    original!(arena(), free, memory, bytes);
}

/// Count all memory from now on.
///
/// # Safety
/// To be called once, between `Py_PreInitialize` and the initialization.
pub(crate) unsafe fn install() {
    let mut counting = PyMemAllocatorEx {
        ctx: null_mut(),
        malloc: Some(malloc),
        calloc: Some(calloc),
        realloc: Some(realloc),
        free: Some(free),
    };
    let mut counting_arenas = PyObjectArenaAllocator {
        ctx: null_mut(),
        alloc: Some(allocate_arena),
        free: Some(free_arena),
    };
    // SAFETY: nothing else uses `ORIGINALS` yet, and Python copies what it gets.
    unsafe {
        let domain = PyMemAllocatorDomain::PYMEM_DOMAIN_RAW;
        PyMem_GetAllocator(domain, (*ORIGINALS.raw.get()).as_mut_ptr());
        PyMem_SetAllocator(domain, &mut counting);
        PyObject_GetArenaAllocator((*ORIGINALS.arena.get()).as_mut_ptr());
        PyObject_SetArenaAllocator(&mut counting_arenas);
    }
}
