//! A Lua state for scripts that nobody has checked.
//!
//! Time: hooks stop scripts when the time is up. How depends on the
//! interpreter, see `luajit` and `lua54`. Library functions that take long
//! without executing instructions are replaced in `sandbox.lua`.
//!
//! This does not stop a script that was built to evade it. Some instructions,
//! such as those that make a table grow, can take many seconds for certain
//! contents. Preventing that would take a changed interpreter or a process per
//! script. The engine copes with threads that do not stop in time instead.
//!
//! Memory: the allocator of the state refuses what is over the limit, except
//! where LuaJIT does not cope with that (see `luajit::MemoryLimit`).
//!
//! Access: `sandbox.lua` removes everything that reaches outside of the state.

use std::cell::Cell;
use std::time::Duration;

use memchr::memmem;
use mlua::{ffi, prelude::*, ChunkMode, MultiValue};
use rand::Rng;

use netanvil_plugin::error::{shorten, PluginError, Result};
use netanvil_plugin::watchdog::Expired;
use netanvil_plugin::Watch;
use netanvil_types::text::printable;
use netanvil_types::PluginLimits;

use crate::backend::{libraries, Interrupts, MemoryLimit};
use crate::pattern::{self, Capture};

/// Later output of `print` is dropped. Scripts often print for every request.
const MAX_PRINTED_LINES: u32 = 1000;

pub(crate) struct Sandbox {
    lua: Lua,
    /// These two after `lua`, which uses them until it is gone.
    interrupts: Interrupts,
    _memory: Box<MemoryLimit>,
    watch: Watch,
    limits: PluginLimits,
    generate: LuaFunction,
    on_response: LuaFunction,
}

impl Sandbox {
    /// Create a state and run `script` and then `init` in it.
    pub(crate) fn load<R>(
        script: &str,
        limits: PluginLimits,
        init: impl FnOnce(&Lua) -> Result<R>,
    ) -> Result<(Self, R)> {
        let lua = Lua::new_with(libraries(), LuaOptions::default()).map_err(lua_error("setup"))?;
        let memory = MemoryLimit::new(&lua, limits.memory_bytes()).map_err(lua_error("setup"))?;
        let (watch, interrupts) = Interrupts::new(&lua).map_err(lua_error("setup"))?;
        let (generate, on_response) = prepare(&lua, watch.expired()).map_err(lua_error("setup"))?;
        let sandbox = Self {
            lua,
            interrupts,
            _memory: memory,
            watch,
            limits,
            generate,
            on_response,
        };

        let limit = limits.load_timeout;
        let result = sandbox.run("loading the plugin", limit, |lua| {
            // Bytecode is not verified and can do anything.
            lua.load(script)
                .set_name("=plugin")
                .set_mode(ChunkMode::Text)
                .exec()
                .map_err(lua_error("script load"))?;
            init(lua)
        })?;
        Ok((sandbox, result))
    }

    /// Run script code within the time limit of a call. That includes
    /// reading the tables it returns, because their metatables can run code.
    pub(crate) fn call<R>(
        &self,
        name: &'static str,
        f: impl FnOnce(&Lua) -> Result<R>,
    ) -> Result<R> {
        self.run(name, self.limits.call_timeout, f)
    }

    fn run<R>(
        &self,
        name: &'static str,
        limit: Duration,
        f: impl FnOnce(&Lua) -> Result<R>,
    ) -> Result<R> {
        let mut out_of_memory = false;
        let call = || {
            let result = f(&self.lua);
            out_of_memory = result.is_err() && self.is_almost_full();
            result
        };
        let result = self
            .watch
            .run(limit, call, || self.interrupts.reset())
            .unwrap_or(Err(PluginError::TimeLimit { call: name, limit }));
        let result = result.map_err(|e| match e {
            PluginError::Lua(message) if message.contains("not enough memory") => {
                let limit = self.limits.memory_mb;
                PluginError::Lua(format!(
                    "{message} (the limit is {limit} MiB, see --plugin-memory)"
                ))
            }
            e => e,
        });
        if out_of_memory {
            // Otherwise the garbage could make the next calls fail as well.
            // Allocations of the collector itself may exceed the limit.
            self.lua.gc_collect().map_err(lua_error("freeing memory"))?;
        }
        result
    }

    pub(crate) fn limits(&self) -> PluginLimits {
        self.limits
    }

    fn is_almost_full(&self) -> bool {
        self.lua.used_memory() > self.limits.memory_bytes() / 2
    }

    /// Calls the script's `generate(ctx)`.
    pub(crate) fn generate(&self) -> &LuaFunction {
        &self.generate
    }

    /// Calls the script's `on_response(result)`.
    pub(crate) fn on_response(&self) -> &LuaFunction {
        &self.on_response
    }
}

/// Turns errors of Lua, which can carry values and text of the script.
pub(crate) fn lua_error(what: &'static str) -> impl Fn(LuaError) -> PluginError {
    move |e| PluginError::Lua(shorten(format_args!("{what}: {e}")))
}

/// A table with these names and values. If a name is there twice, the last one
/// counts.
///
/// `Lua::create_table_from` would do, but with a memory limit it makes three
/// protected calls for each entry. That takes longer than most scripts do. This
/// makes one for the whole table.
pub(crate) fn table_of_texts(lua: &Lua, entries: &[(String, String)]) -> LuaResult<LuaTable> {
    // Only saves the table from growing.
    let count = entries.len().try_into().unwrap_or(0);
    // SAFETY: uses three places of the stack, where a function has at least 20,
    // and leaves the table there as its result. An error, such as that memory has
    // run out, leaves the closure at once. It owns nothing that has to be dropped.
    unsafe {
        lua.exec_raw((), |state| {
            ffi::lua_createtable(state, 0, count);
            for (name, value) in entries {
                ffi::lua_pushlstring(state, name.as_ptr().cast(), name.len());
                ffi::lua_pushlstring(state, value.as_ptr().cast(), value.len());
                ffi::lua_rawset(state, -3);
            }
        })
    }
}

/// Run `sandbox.lua`. Returns the functions that call the script.
fn prepare(lua: &Lua, expired: Expired) -> LuaResult<(LuaFunction, LuaFunction)> {
    // LuaJIT starts every state with the same seed. All cores would send the
    // same "random" requests.
    let seed = rand::thread_rng().gen_range(0..1u64 << 52);
    let seed_random: LuaFunction = lua.globals().get::<LuaTable>("math")?.get("randomseed")?;
    seed_random.call::<()>(seed)?;

    let host_find = lua.create_function(
        move |lua, (s, p, init, anchor): (LuaString, LuaString, usize, bool)| {
            host_find(lua, &s, &p, init, anchor, &|| expired.get())
        },
    )?;
    let host_find_plain =
        lua.create_function(|_, (s, p, init): (LuaString, LuaString, usize)| {
            let (s, p) = (s.as_bytes(), p.as_bytes());
            let found = memmem::find(&s[init - 1..], &p);
            Ok(match found {
                Some(at) => (Some(at + init), Some(at + init + p.len() - 1)),
                None => (None, None),
            })
        })?;
    let printed = Cell::new(0);
    let host_log = lua.create_function(move |_, line: LuaString| {
        if printed.get() < MAX_PRINTED_LINES {
            printed.set(printed.get() + 1);
            let line = shorten(line.display());
            tracing::info!(target: "netanvil_plugin", "{}", printable(&line));
            if printed.get() == MAX_PRINTED_LINES {
                tracing::warn!("further output of the plugin is suppressed");
            }
        }
        Ok(())
    })?;
    lua.load(include_str!("sandbox.lua"))
        .set_name("=sandbox")
        .call((host_log, host_find, host_find_plain))
}

/// Positions count from one, like in Lua. Returns the start and end of the
/// match and the captures, nil, or false and a message.
fn host_find(
    lua: &Lua,
    s: &LuaString,
    p: &LuaString,
    init: usize,
    anchor: bool,
    expired: &dyn Fn() -> bool,
) -> LuaResult<MultiValue> {
    let (s, p) = (s.as_bytes(), p.as_bytes());
    let found = match pattern::find(&s, &p, init - 1, anchor, expired) {
        Ok(Some(found)) => found,
        Ok(None) => return LuaNil.into_lua_multi(lua),
        Err(message) => return (false, message).into_lua_multi(lua),
    };
    let mut values = vec![
        LuaValue::Integer(found.start as i64 + 1),
        LuaValue::Integer(found.end as i64),
    ];
    for capture in found.captures {
        values.push(match capture {
            Capture::Text(from, to) => LuaValue::String(lua.create_string(&s[from..to])?),
            Capture::Position(at) | Capture::Open(at) => LuaValue::Integer(at as i64 + 1),
        });
    }
    Ok(MultiValue::from_vec(values))
}

#[cfg(test)]
mod tests {
    use rand::{rngs::SmallRng, Rng, SeedableRng};

    use super::*;

    /// Everything that the string functions do with a subject and a pattern.
    const REPORT: &str = r#"
        local s, p, repl = ...
        local out = {}
        local function add(...)
            for i = 1, select('#', ...) do out[#out + 1] = tostring((select(i, ...))) end
            out[#out + 1] = ";"
        end
        -- The text of errors names different functions.
        local function try(f, ...)
            local function result(ok, ...)
                if ok then add(...) else add("error") end
            end
            result(pcall(f, ...))
        end
        try(string.find, s, p)
        try(string.find, s, p, -3)
        try(string.match, s, p)
        try(string.match, s, p, 5)
        try(function() for a, b in string.gmatch(s, p) do add(a, b) end end)
        -- Only Lua 5.4 looks at the position.
        try(function() for a, b in string.gmatch(s, p, 3) do add(a, b) end end)
        try(string.gsub, s, p, repl)
        try(string.gsub, s, p, repl, 2)
        try(string.gsub, s, p, { a = "1", b = false, ab = "2" })
        try(string.gsub, s, p, function(a, b) add(a, b); return b end)
        return table.concat(out, ",")
    "#;

    fn text(rng: &mut SmallRng, parts: &[&str], max: usize) -> String {
        (0..rng.gen_range(0..=max))
            .map(|_| parts[rng.gen_range(0..parts.len())])
            .collect()
    }

    #[test]
    fn patterns_work_like_the_native_ones() {
        let limits = PluginLimits {
            load_timeout: Duration::from_millis(60_000),
            ..Default::default()
        };
        let (sandbox, ()) = Sandbox::load("", limits, |_| Ok(())).unwrap();
        let replaced: LuaFunction = sandbox.lua.load(REPORT).into_function().unwrap();
        let native = Lua::new();
        let native: LuaFunction = native.load(REPORT).into_function().unwrap();

        const PATTERN: &[&str] = &[
            "a", "b", "c", ".", "%a", "%d", "%W", "%s", "%%", "[ab]", "[^a]", "[a-c]", "[%d_]",
            "[]]", "[^]b]", "*", "+", "-", "?", "*", "+", "-", "?", "(", ")", "(", ")", "()", "^",
            "$", "%1", "%2", "%b()", "%bab", "%f[%w]", "%f[^a]", "[", "%", "]", "\0",
        ];
        const SUBJECT: &[&str] = &["a", "b", "c", "ab", "1", " ", "(", ")", "_", "]", "%", "\0"];
        const REPLACEMENT: &[&str] = &["x", "%0", "%1", "%2", "%%", "%y", "1"];
        let mut rng = SmallRng::seed_from_u64(1);
        let mut matches = 0;
        for i in 0..1000 {
            // Long subjects are not left to the native functions.
            let padding = if i % 2 == 0 { 0 } else { 2100 };
            let subject = text(&mut rng, SUBJECT, 12) + "z".repeat(padding).as_str();
            let pattern = text(&mut rng, PATTERN, 6);
            let replacement = text(&mut rng, REPLACEMENT, 3);
            let args = (subject.as_str(), pattern.as_str(), replacement.as_str());
            let expected: LuaString = native.call(args).unwrap();
            let got: LuaString = replaced.call(args).unwrap();
            let expected = expected.to_string_lossy();
            let got = got.to_string_lossy();
            // The native functions only complain about an unfinished capture
            // when they use it.
            if expected.contains("error") {
                assert!(got.contains("error"), "{pattern:?} {replacement:?}");
                continue;
            }
            let differing = expected
                .split(';')
                .zip(got.split(';'))
                .find(|(e, g)| e != g);
            assert!(
                expected == got,
                "{padding} after {:?} with {pattern:?} {replacement:?}: {differing:?}",
                subject.trim_end_matches('z')
            );
            matches += 1;
        }
        assert!(matches > 250, "{matches} usable patterns");
    }

    /// Each round runs new code, so that it gets compiled again.
    const WORK: &str = r#"
        local work = {
            "local t = {} for i = 1, 3000 do t[i] = { i, i + 1 } end",
            "local t = {} for i = 1, 3000 do t['k' .. i .. ROUND] = i * 1.5 end",
            "local t = {} for i = 1, 2000 do t[i] = string.format('%d-%s', i, ROUND) end",
            "for i = 1, 3000 do local s = i .. 'x' .. ROUND end",
            "local s = 'x' for i = 1, 400 do s = s .. i .. 'abcdefghijklmnopqrstuvwxyz' end",
            "local t = {} for i = 1, 1500 do t[i] = function() return i end end",
            -- Compiled code avoids to create `p` until it is needed.
            [[local get
            local ok, message = pcall(function()
                local p, n = { 0 }, 0
                get = function() return p end
                for i = 1, 3000 do
                    p = { i }
                    if i % 3 == 0 then n = n + 1 end
                    if i % 7 == 0 then n = n + 2 end
                    if i % 11 == 0 then n = n + 3 end
                end
            end)
            if get then assert(type(get()[1]) == "number", "broken") end
            if not ok then error(message) end]],
            [[for i = 1, 300 do
                local c = coroutine.wrap(function(a)
                    for j = 1, 3 do a = coroutine.yield({ a, j }) end
                end)
                c(1) c(2)
            end]],
            [[local function f(n)
                if n == 0 then return {} end
                local r = f(n - 1)
                r[n] = n
                return r
            end
            for i = 1, 60 do f(60) end]],
            "for i = 1, 3000 do local s = i .. ROUND end collectgarbage() for i = 1, 3000 do local s = {} end",
        }
        local round = 0
        local function sum(n)
            local x = 0
            for i = 1, n do x = x + i % 7 end
            return x
        end
        return #work, function(i)
            round = round + 1
            if round % 4 == 0 then
                -- Leaves a large table of strings that the collector will shrink.
                local strings = {}
                for i = 1, 9000 do strings[i] = i .. " in round " .. round end
                strings = nil
                collectgarbage()
            end
            return (work[i]:gsub("ROUND", round))
        end, function() return sum(5000) == 14997 end
    "#;

    /// A crash ends the whole test program.
    #[test]
    fn scripts_can_run_out_of_memory_anywhere() {
        let mut failures = 0;
        for seed in 0..40 {
            let mut rng = SmallRng::seed_from_u64(seed);
            let sandbox = empty_sandbox();
            let lua = &sandbox.lua;
            let (kinds, source, works): (usize, LuaFunction, LuaFunction) =
                lua.load(WORK).eval().unwrap();
            for _ in 0..100 {
                let source: String = source.call(rng.gen_range(1..=kinds)).unwrap();
                let work = lua.load(source).into_function().unwrap();
                let headroom = 1 << rng.gen_range(4..19);
                let used = lua.used_memory();
                lua.set_memory_limit(used + rng.gen_range(0..headroom))
                    .unwrap();
                for _ in 0..2 {
                    if let Err(e) = work.call::<()>(()) {
                        assert!(e.to_string().contains("not enough memory"), "{e}");
                        failures += 1;
                    }
                }
                lua.set_memory_limit(sandbox.limits.memory_bytes()).unwrap();
                assert!(works.call::<bool>(()).unwrap());
            }
        }
        assert!(failures > 2500, "{failures}");
    }

    fn empty_sandbox() -> Sandbox {
        let limits = PluginLimits {
            load_timeout: Duration::from_millis(60_000),
            memory_mb: 64,
            ..Default::default()
        };
        Sandbox::load("", limits, |_| Ok(())).unwrap().0
    }

    /// The collector replaces the table of all strings by a smaller one, of
    /// 256 KiB here. A crash ends the whole test program.
    #[cfg(feature = "luajit")]
    #[test]
    fn a_collection_in_compiled_code_can_run_out_of_memory() {
        for headroom in (50_000..400_000).step_by(50_000) {
            let sandbox = empty_sandbox();
            let lua = &sandbox.lua;
            let loop_: LuaFunction = lua
                .load(
                    "local function loop() for i = 1, 3000 do local t = { i } end end
                    loop() -- Compiled from here on.
                    local kept = {}
                    for i = 1, 70000 do kept[i] = 'string ' .. i end
                    kept = nil
                    -- The next collection starts at once and is quick.
                    collectgarbage('setpause', 10)
                    collectgarbage('setstepmul', 10000)
                    collectgarbage()
                    return loop",
                )
                .eval()
                .unwrap();
            lua.set_memory_limit(lua.used_memory() + headroom).unwrap();
            loop_.call::<()>(()).unwrap();
        }
    }

    /// Otherwise the compiler would mix up the new trace with the last one.
    #[cfg(feature = "luajit")]
    #[test]
    fn the_compiler_may_exceed_the_limit() {
        let sandbox = empty_sandbox();
        let lua = &sandbox.lua;
        let loop_: LuaFunction = lua
            .load("return function() local x = 0 for i = 1, 1000 do x = x + i end return x end")
            .eval()
            .unwrap();
        // The call itself needs some memory, but much less than the compiler.
        let limit = lua.used_memory() + 100;
        lua.set_memory_limit(limit).unwrap();
        assert_eq!(loop_.call::<i64>(()).unwrap(), 500_500);
        assert!(lua.used_memory() > limit);
    }

    /// The compiler refers to the coroutine until the next instruction. Without
    /// `sandbox.lua`, whose coroutines do not allocate before that.
    #[cfg(feature = "luajit")]
    #[test]
    fn a_coroutine_can_run_out_of_memory_while_it_is_being_compiled() {
        let bytes = PluginLimits::default().memory_bytes();
        // In this order, so that the limit outlives the state.
        let (_limit, lua) = {
            let lua = Lua::new_with(libraries(), LuaOptions::default()).unwrap();
            (MemoryLimit::new(&lua, bytes).unwrap(), lua)
        };
        let mut failures = 0;
        let fill = "t = { t } ".repeat(200);
        // Compilation starts after about 56 iterations.
        for (iterations, headroom) in (50..70).flat_map(|i| (1..20).map(move |h| (i, h * 250))) {
            let coroutine: LuaFunction = lua
                .load(format!(
                    "return coroutine.wrap(function()
                        local t
                        for i = 1, 1000 do
                            if i == {iterations} then {fill} end
                        end
                    end)"
                ))
                .eval()
                .unwrap();
            // Not enough for the tables, and then not for the message either.
            lua.set_memory_limit(lua.used_memory() + headroom).unwrap();
            if let Err(e) = coroutine.call::<()>(()) {
                assert!(e.to_string().contains("not enough memory"), "{e}");
                failures += 1;
            }
            lua.set_memory_limit(bytes).unwrap();
        }
        assert!(failures > 100, "{failures}");
    }

    #[test]
    fn tables_of_texts_have_all_entries() {
        let sandbox = empty_sandbox();
        let entry = |name: &str, value: &str| (name.to_string(), value.to_string());
        let entries = [entry("a", "1"), entry("b\0", ""), entry("a", "2")];
        let table = table_of_texts(&sandbox.lua, &entries).unwrap();
        assert_eq!(table.get::<String>("a").unwrap(), "2");
        assert_eq!(table.get::<String>("b\0").unwrap(), "");
        assert_eq!(table.pairs::<String, String>().count(), 2);
        let empty = table_of_texts(&sandbox.lua, &[]).unwrap();
        assert!(empty.is_empty());
    }

    /// A crash ends the whole test program.
    #[test]
    fn tables_of_texts_can_run_out_of_memory_at_any_entry() {
        let sandbox = empty_sandbox();
        let lua = &sandbox.lua;
        let (mut failures, mut successes) = (0, 0);
        for headroom in (0..6000).step_by(24) {
            // New ones, so that Lua does not have them yet.
            let entries: Vec<_> = (0..20)
                .map(|i| {
                    (
                        format!("name {i} {headroom}"),
                        format!("{headroom:>90} {i}"),
                    )
                })
                .collect();
            lua.gc_collect().unwrap();
            lua.set_memory_limit(lua.used_memory() + headroom).unwrap();
            let table = table_of_texts(lua, &entries);
            lua.set_memory_limit(sandbox.limits.memory_bytes()).unwrap();
            match table {
                Ok(table) => {
                    for (name, value) in &entries {
                        assert_eq!(table.get::<String>(name.as_str()).unwrap(), *value);
                    }
                    successes += 1;
                }
                Err(e) => {
                    assert!(e.to_string().contains("not enough memory"), "{e}");
                    failures += 1;
                }
            }
        }
        assert!(failures > 50 && successes > 20, "{failures}, {successes}");
    }

    #[test]
    fn variables_survive_running_out_of_memory_in_compiled_code() {
        let sandbox = empty_sandbox();
        let lua = &sandbox.lua;
        let (work, check): (LuaFunction, LuaFunction) = lua
            .load(
                "local get
                return function()
                    local p, last, n = { a = 0, b = 0 }, 0, 0
                    get = function() return p, last end
                    for i = 1, 1000 do
                        last = i
                        p = { a = i, b = i }
                        if i % 3 == 0 then n = n + 1 end
                    end
                end, function()
                    local p, last = get()
                    return p.a == last or p.a == last - 1
                end",
            )
            .eval()
            .unwrap();
        work.call::<()>(()).unwrap();
        let mut failures = 0;
        for headroom in (0..2000).step_by(8) {
            lua.gc_collect().unwrap();
            lua.set_memory_limit(lua.used_memory() + headroom).unwrap();
            failures += u32::from(work.call::<()>(()).is_err());
            lua.set_memory_limit(sandbox.limits.memory_bytes()).unwrap();
            assert!(check.call::<bool>(()).unwrap(), "{headroom}");
        }
        assert!(failures > 10, "{failures}");
    }
}
