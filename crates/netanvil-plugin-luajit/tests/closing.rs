//! What happens to the memory of a state when a plugin is done.
//!
//! This is the only test in this file, and so in its process: it changes how
//! memory is allocated there. A failure ends the process.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

use netanvil_plugin_luajit::LuaJitGenerator;
use netanvil_types::HttpRequestSpec;

/// From this size on, a block is given back to the system as soon as it is
/// freed, if it did not come from memory that was there before. The largest
/// block of a new state has about 6000 bytes.
const MAPPED: usize = 4096;

/// Whether the system was asked for this block alone.
///
/// # Safety
///
/// It has to come from `malloc`.
unsafe fn is_mapped(block: *mut libc::c_void) -> bool {
    // The second lowest bit of the word in front of the block.
    block.cast::<usize>().sub(1).read() & 2 != 0
}

/// Reading what was freed is a crash here. Elsewhere that depends on what else
/// the process has allocated.
#[test]
fn closing_a_state_does_not_use_freed_memory() {
    // SAFETY: this changes parameters, and the blocks are not used.
    unsafe {
        assert_eq!(libc::mallopt(libc::M_MMAP_THRESHOLD, MAPPED as i32), 1);
        assert_eq!(libc::mallopt(libc::M_TOP_PAD, 0), 1);
        // Use up what could hold a state. They are never freed.
        while !is_mapped(libc::malloc(MAPPED)) {}
    }
    for _ in 0..20 {
        let script = "function generate() return { method = 'GET', url = 'http://a/' } end";
        let plugin = LuaJitGenerator::<HttpRequestSpec>::new(script, &[]).unwrap();
        drop(plugin);
    }
}
