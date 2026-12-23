//! What is specific to LuaJIT.
//!
//! The watchdog sets a hook that raises an error at the next instruction, over
//! and over if the script catches it. LuaJIT allows that from another thread.
//! Compiled code looks for hooks at the start of every trace and in every
//! iteration of a loop, because LuaJIT is built with an option for this (see
//! `third_party/luajit-src`).

use mlua::{ffi, prelude::*, StdLib};

use netanvil_plugin::Watch;

/// The base library includes coroutines. Without the `jit` library, which
/// scripts do not see, nothing would be compiled.
pub(crate) fn libraries() -> StdLib {
    StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::BIT | StdLib::OS | StdLib::JIT
}

/// As in Lua 5.1, a NUL ends a pattern.
pub(crate) const NUL_ENDS_PATTERN: bool = true;

extern "C" {
    static netanvil_luajit_checks_hooks: std::ffi::c_char;
}

/// If this symbol is missing, the program was built without
/// `third_party/luajit-src` (see `[patch.crates-io]` and Cargo.lock), and could
/// not stop compiled code.
// SAFETY: a constant.
#[used]
static BUILT_WITH_HOOK_CHECKS: &std::ffi::c_char = unsafe { &netanvil_luajit_checks_hooks };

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
