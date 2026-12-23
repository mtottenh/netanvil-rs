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
//! Memory: the allocator of the state refuses what is over the limit.
//!
//! Access: `sandbox.lua` removes everything that reaches outside of the state.

use std::cell::Cell;
use std::time::Duration;

use memchr::memmem;
use mlua::{prelude::*, ChunkMode, MultiValue};
use rand::Rng;

use netanvil_plugin::error::{shorten, PluginError, Result};
use netanvil_plugin::watchdog::Expired;
use netanvil_plugin::Watch;
use netanvil_types::PluginLimits;

use crate::backend::{libraries, Interrupts};
use crate::pattern::{self, Capture};

/// Later output of `print` is dropped. Scripts often print for every request.
const MAX_PRINTED_LINES: u32 = 1000;

pub(crate) struct Sandbox {
    lua: Lua,
    /// After `lua`, which uses it until it is gone.
    interrupts: Interrupts,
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
        lua.set_memory_limit(limits.memory_bytes())
            .map_err(lua_error("setup"))?;
        let (watch, interrupts) = Interrupts::new(&lua).map_err(lua_error("setup"))?;
        let (generate, on_response) = prepare(&lua, watch.expired()).map_err(lua_error("setup"))?;
        let sandbox = Self {
            lua,
            interrupts,
            watch,
            limits,
            generate,
            on_response,
        };

        let limit = limits.load_timeout();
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
        self.run(name, self.limits.call_timeout(), f)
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
            let _ = self.lua.gc_collect();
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
            tracing::info!(target: "netanvil_plugin", "{}", shorten(line.display()));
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
    use rand::{rngs::SmallRng, SeedableRng};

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
            load_timeout_ms: 60_000,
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
            let padding = if i % 2 == 0 { 0 } else { 1100 };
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
}
