//! How long a single call of a library function can take.
//!
//! This is the only test in this file, and so in its process: `os.clock` counts
//! the time of all threads, also of those that run other tests.

#[path = "../../netanvil-plugin/tests/common/mod.rs"]
mod common;

use std::time::{Duration, Instant};

use netanvil_plugin::PluginSetup;
use netanvil_plugin_luajit::LuaJitGenerator;
use netanvil_types::{HttpRequestSpec, PluginLimits, RequestContext, RequestGenerator};

fn context() -> RequestContext {
    let now = Instant::now();
    RequestContext {
        request_id: 0,
        intended_time: now,
        actual_time: now,
        sent_time: now,
        dispatch_time: now,
        core_id: 0,
        is_sampled: false,
        session_id: None,
    }
}

/// Every library function with every combination of odd arguments. They run in
/// C, where the time limit cannot interrupt them, so none may take long.
#[test]
fn no_library_function_takes_long() {
    let script = r#"
        local unpack = unpack or table.unpack
        local long, sparse = { "", "", "", "" }, {}
        for i = 27, 0, -1 do long[5 * 2 ^ i] = ""; long[4 * 2 ^ i] = "" end
        assert(#long >= 2 ^ 29)
        for i = 1, 10 do sparse[i * 1e8] = i end
        local numbers = { -2^63, -2^31, -1, 0, 1, 2, 2^29, 2^31 - 1, 2^31, 2^32 + 1, 2^53,
            1e308, 0/0, 1/0, "4294967297" }
        local values = { "", "x", ("x"):rep(5000), "%s%99.99f", long, sparse,
            { 1, 2, 3 }, function() end, false }
        for _, n in ipairs(numbers) do values[#values + 1] = n end

        local slowest, name = 0, "?"
        local function try(label, f, ...)
            local start = os.clock()
            pcall(f, ...)
            local took = os.clock() - start
            if took > slowest then
                slowest, name = took, label .. " " .. table.concat({ tostring((...)),
                    tostring((select(2, ...))), tostring((select(3, ...))) }, ", "):sub(1, 200)
            end
        end
        local libraries = { base = { next = next, rawget = rawget, select = select,
            tonumber = tonumber, tostring = tostring, unpack = unpack } }
        for _, library in ipairs { "bit", "math", "os", "string", "table", "utf8" } do
            libraries[library] = _G[library] or {}
        end
        local calls = {}
        for library, functions in pairs(libraries) do
            for f, call in pairs(functions) do
                -- These can be interrupted: they are Lua code or check the time.
                local limited = f == "move" or f == "remove" or f == "foreachi"
                    or f == "foreach" or f == "insert" or f == "sort" or f == "gsub"
                    or f == "gmatch" or f == "match" or f == "find"
                if type(call) == "function" and not limited then
                    for _, a in ipairs(values) do calls[#calls + 1] = { f, call, a } end
                end
            end
        end
        assert(#calls > 100)
        -- In small parts, as only a single call of a function has to be quick.
        local done = 0
        function generate()
            if done == #calls then return { url = "http://t/" .. slowest .. " " .. name } end
            done = done + 1
            local f, call, a = unpack(calls[done])
            for _, b in ipairs(values) do
                try(f, call, a, b)
                for _, c in ipairs(numbers) do try(f, call, a, b, c) end
            end
            return { url = "http://t/more" }
        end"#;
    let limits = PluginLimits {
        load_timeout: Duration::from_millis(60_000),
        call_timeout: Duration::from_millis(10_000),
        memory_mb: 64,
    };
    common::cap_memory();
    let setup = PluginSetup::new(&["http://target/".into()], ())
        .unwrap()
        .with_limits(limits);
    let mut generator = LuaJitGenerator::<HttpRequestSpec>::with_setup(script, setup).unwrap();
    let slowest = loop {
        let url = generator.generate(&context()).unwrap().url;
        let result = url.strip_prefix("http://t/").unwrap().to_string();
        if result != "more" {
            break result;
        }
    };
    let seconds: f64 = slowest.split(' ').next().unwrap().parse().unwrap();
    assert!(seconds < 0.1, "{slowest}");
}
