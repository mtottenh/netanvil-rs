//! What is specific to LuaJIT.
//!
//! The watchdog sets a hook that raises an error at the next instruction, over
//! and over if the script catches it. LuaJIT allows that from another thread.
//! Compiled code looks for hooks at the start of every trace and in every
//! iteration of a loop, because LuaJIT is built with an option for this (see
//! `third_party/luajit-src`).

use std::os::raw::{c_int, c_void};

use mlua::{ffi, prelude::*, StdLib, WeakLua};

use netanvil_plugin::Watch;

/// The base library includes coroutines. Without the `jit` library, which
/// scripts do not see, nothing would be compiled.
pub(crate) fn libraries() -> StdLib {
    StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::BIT | StdLib::OS | StdLib::JIT
}

/// As in Lua 5.1, a NUL ends a pattern.
pub(crate) const NUL_ENDS_PATTERN: bool = true;

extern "C" {
    /// If this is missing, the program was built without `third_party/luajit-src`
    /// (see `[patch.crates-io]` and Cargo.lock). It could not stop compiled code
    /// either.
    fn netanvil_luajit_keep_intact(
        state: *mut ffi::lua_State,
        lift: unsafe extern "C" fn(*mut c_void, c_int),
        limit: *mut c_void,
    ) -> c_int;
}

/// The memory limit. Has to outlive the state.
///
/// Some allocations of LuaJIT must not fail (see `third_party/luajit-src`). The
/// limit is lifted for them, and the next allocation of the script fails.
pub(crate) struct MemoryLimit {
    lua: WeakLua,
    bytes: usize,
}

impl MemoryLimit {
    pub(crate) fn new(lua: &Lua, bytes: usize) -> LuaResult<Box<Self>> {
        lua.set_memory_limit(bytes)?;
        let limit = Box::new(Self {
            lua: lua.weak(),
            bytes,
        });
        let mut done = 0;
        // SAFETY: leaves the stack alone. The box outlives the state.
        unsafe {
            lua.exec_raw::<()>((), |state| {
                let limit: *const Self = &*limit;
                done = netanvil_luajit_keep_intact(state, lift, limit.cast_mut().cast());
            })
        }?;
        if done == 0 {
            return Err(LuaError::runtime("LuaJIT has an unknown allocator"));
        }
        Ok(limit)
    }
}

/// For `Lua::set_memory_limit`. With zero, `mlua` would no longer expect errors.
const UNLIMITED: usize = isize::MAX as usize;

unsafe extern "C" fn lift(limit: *mut c_void, lifted: c_int) {
    // SAFETY: this is the pointer from above.
    let limit = unsafe { &*limit.cast::<MemoryLimit>() };
    let bytes = if lifted != 0 { UNLIMITED } else { limit.bytes };
    // Without a state there is no limit to lift, and with one this cannot fail:
    // `mlua` has created its allocator.
    if let Some(lua) = limit.lua.try_upgrade() {
        let _ = lua.set_memory_limit(bytes);
    }
}

/// Stops scripts when their time is up.
pub(crate) struct Interrupts {
    /// The main coroutine.
    state: *mut ffi::lua_State,
}

impl Interrupts {
    pub(crate) fn new(lua: &Lua) -> LuaResult<(Watch, Self)> {
        let mut state = std::ptr::null_mut();
        // SAFETY: leaves the stack alone.
        unsafe { lua.exec_raw::<()>((), |main| state = main) }?;
        Ok((Watch::new(interrupt(State(state))), Self { state }))
    }

    /// Undo an interruption. Needs no memory, of which there may be none left.
    pub(crate) fn reset(&self) {
        // SAFETY: the script and the watchdog are done with the state.
        unsafe {
            ffi::lua_sethook(self.state, None, 0, 0);
        }
    }
}

struct State(*mut ffi::lua_State);

// SAFETY: only used by the watchdog, see `interrupt`.
unsafe impl Send for State {}
unsafe impl Sync for State {}

/// The function with which the watchdog stops the script.
fn interrupt(state: State) -> impl Fn() + Send + Sync + 'static {
    move || {
        let State(state) = &state;
        // SAFETY: the watchdog only calls this while the script is running,
        // so the state exists. LuaJIT supports setting a hook from another
        // thread. Hooks belong to all coroutines together. Once it is set it
        // stays: setting it again could overwrite the mark that LuaJIT makes
        // while a hook runs.
        unsafe {
            if ffi::lua_gethookmask(*state) == 0 {
                ffi::lua_sethook(*state, Some(time_is_up), ffi::LUA_MASKCOUNT, 1);
            }
        }
    }
}

unsafe extern "C-unwind" fn time_is_up(state: *mut ffi::lua_State, _: *mut ffi::lua_Debug) {
    // SAFETY: hooks may raise errors.
    unsafe {
        ffi::luaL_error(state, c"time limit exceeded".as_ptr());
    }
}
