//! What is specific to Lua 5.4.
//!
//! Setting a hook from another thread is not safe here, because it writes to the
//! list of active functions. So a hook is there from the start and looks at
//! regular intervals whether the time is up.

use std::os::raw::c_int;

use mlua::{ffi, prelude::*, StdLib};

use netanvil_plugin::watchdog::Expired;
use netanvil_plugin::Watch;

pub(crate) fn libraries() -> StdLib {
    StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8 | StdLib::COROUTINE | StdLib::OS
}

pub(crate) const NUL_ENDS_PATTERN: bool = false;

/// The memory limit. Lua 5.4 copes with allocations that fail.
pub(crate) struct MemoryLimit;

impl MemoryLimit {
    pub(crate) fn new(lua: &Lua, bytes: usize) -> LuaResult<Box<Self>> {
        lua.set_memory_limit(bytes)?;
        Ok(Box::new(Self))
    }
}

/// Instructions between two looks at the time.
const INTERVAL: c_int = 1000;

/// Its address is the key of a pointer to `Expired` in the registry.
static EXPIRED: u8 = 0;

/// Stops scripts when their time is up. Has to outlive the state.
pub(crate) struct Interrupts {
    _expired: Box<Expired>,
}

impl Interrupts {
    pub(crate) fn new(lua: &Lua) -> LuaResult<(Watch, Self)> {
        // The hook does everything.
        let watch = Watch::new(|| ());
        let expired = Box::new(watch.expired());
        let pointer: *const Expired = &*expired;
        // SAFETY: leaves the stack as it was. New coroutines inherit the hook.
        unsafe {
            lua.exec_raw::<()>((), |state| {
                ffi::lua_pushlightuserdata(state, pointer.cast_mut().cast());
                ffi::lua_rawsetp(state, ffi::LUA_REGISTRYINDEX, (&raw const EXPIRED).cast());
                ffi::lua_sethook(state, Some(look), ffi::LUA_MASKCOUNT, INTERVAL);
            })
        }?;
        Ok((watch, Self { _expired: expired }))
    }

    /// Nothing to undo: the hook goes back to its interval by itself.
    pub(crate) fn reset(&self) {}
}

unsafe extern "C-unwind" fn look(state: *mut ffi::lua_State, _: *mut ffi::lua_Debug) {
    // SAFETY: hooks may use the stack, change the hook and raise errors. The
    // pointer is valid as long as the state.
    unsafe {
        ffi::lua_rawgetp(state, ffi::LUA_REGISTRYINDEX, (&raw const EXPIRED).cast());
        let expired = &*ffi::lua_touserdata(state, -1).cast::<Expired>();
        ffi::lua_pop(state, 1);
        if expired.get() {
            // At the next instruction again, in case the script catches this.
            ffi::lua_sethook(state, Some(look), ffi::LUA_MASKCOUNT, 1);
            ffi::luaL_error(state, c"time limit exceeded".as_ptr());
        } else if ffi::lua_gethookcount(state) != INTERVAL {
            ffi::lua_sethook(state, Some(look), ffi::LUA_MASKCOUNT, INTERVAL);
        }
    }
}
