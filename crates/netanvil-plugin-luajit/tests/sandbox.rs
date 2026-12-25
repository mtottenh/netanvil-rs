//! Scripts that misbehave, and what they can reach.

#[path = "../../netanvil-plugin/tests/common/mod.rs"]
mod common;

use std::time::{Duration, Instant};

use netanvil_plugin::{PluginError, PluginSetup};
use netanvil_plugin_luajit::{config_from_lua, LuaJitGenerator};
use netanvil_types::{
    target::Targets, ExecutionResult, HttpRequestSpec, PluginLimits, Protocol, RequestContext,
    RequestGenerator, TimingBreakdown,
};

const LIMITS: PluginLimits = PluginLimits {
    load_timeout: Duration::from_millis(300),
    call_timeout: Duration::from_millis(100),
    memory_mb: 16,
};

/// For tests of something else than time, which may run on a busy machine.
const PATIENT: PluginLimits = PluginLimits {
    load_timeout: Duration::from_millis(60_000),
    call_timeout: Duration::from_millis(10_000),
    memory_mb: 64,
};

/// Generous, because other tests may keep the machine busy.
const SOON: Duration = Duration::from_secs(20);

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

fn response() -> ExecutionResult {
    let now = Instant::now();
    ExecutionResult {
        request_id: 0,
        intended_time: now,
        actual_time: now,
        sent_time: now,
        dispatch_time: now,
        timing: TimingBreakdown::default(),
        status: Some(200),
        bytes_sent: 0,
        response_size: 2,
        error: None,
        response_headers: Some(vec![("a".into(), "b".into())]),
        response_body: Some(b"ok"[..].into()),
    }
}

const LUA54: bool = cfg!(feature = "lua54");

/// Makes scripts that were written for LuaJIT run in Lua 5.4 as well.
const PRELUDE: &str = if LUA54 {
    "local unpack = table.unpack
    local function u32(x) return math.tointeger(x) & 0xffffffff end
    local bit = {
        band = function(a, b) return u32(a) & u32(b) end,
        bor = function(a, b) return u32(a) | u32(b) end,
        bxor = function(a, b) return u32(a) ~ u32(b) end,
        lshift = function(a, n) return u32(u32(a) << n) end,
        rshift = function(a, n) return u32(a) >> n end,
    } "
} else {
    ""
};

type Generator = LuaJitGenerator<HttpRequestSpec>;

fn load_with(script: &str, limits: PluginLimits) -> Result<Generator, PluginError> {
    common::cap_memory();
    let setup = PluginSetup::new(&["http://target/".into()], ())?.with_limits(limits);
    LuaJitGenerator::with_setup(&format!("{PRELUDE}{script}"), setup)
}

fn load(script: &str) -> Result<Generator, PluginError> {
    load_with(script, LIMITS)
}

#[track_caller]
fn load_error(script: &str) -> String {
    let start = Instant::now();
    let error = load(script).err().expect("must not load").to_string();
    assert!(start.elapsed() < SOON, "took {:?}", start.elapsed());
    error
}

fn url(generator: &mut Generator) -> Result<String, String> {
    let start = Instant::now();
    let result = generator.generate(&context());
    assert!(start.elapsed() < SOON, "took {:?}", start.elapsed());
    // Scripts pass other values in it, behind this.
    result
        .map(|spec| match spec.url.strip_prefix("http://t/") {
            Some(value) => value.to_string(),
            None => spec.url,
        })
        .map_err(|e| e.to_string())
}

/// The value of a Lua expression, converted with `tostring`.
#[track_caller]
fn eval(expression: &str) -> String {
    let script = format!(
        "function generate() return {{ method = 'GET', url = 'http://t/' .. tostring({expression}) }} end"
    );
    url(&mut load_with(&script, PATIENT).unwrap()).unwrap_or_else(|e| panic!("{expression}: {e}"))
}

/// Every way to spend time that a script has, as a statement.
const ENDLESS: &[(&str, &str)] = &[
    ("loop", "while true do end"),
    ("numeric loop", "for i = 1, math.huge do end"),
    ("goto", "::again:: goto again"),
    // These are compiled in different ways.
    ("empty numeric loop", "for i = 1, 1e15 do end"),
    (
        "floating point",
        "local x = 1.5; while x do x = x * 1.0000001 % 7 end",
    ),
    (
        "nested loops",
        "local x = 0; for i = 1, 1e15 do for j = 1, 10 do x = x + j % 3 end end",
    ),
    (
        "branches",
        "local x = 0; while true do if x % 3 == 0 then x = x + 2 else x = x - 1 end end",
    ),
    (
        "recursion",
        "local function f(n) if n == 0 then return 1 end return f(n - 1) + f(n - 1) end; f(100)",
    ),
    (
        "mutual tail calls",
        "local f, g; function f(x) return g(x + 1) end; function g(x) return f(x - 1) end; f(1)",
    ),
    (
        "table reads and writes",
        "local t = {}; for i = 1, 64 do t[i] = i end
        local i = 0
        while true do i = (i + 1) % 64; t[i + 1] = t[(i + 7) % 64 + 1] end",
    ),
    (
        "next",
        "local t = {}; for i = 1, 64 do t['k' .. i] = i end
        local n = 0; while true do for k, v in pairs(t) do n = n + v end end",
    ),
    (
        "short strings",
        "local n = 0; while true do n = (n + 1) % 100; local s = 'a' .. n; n = n + #s end",
    ),
    (
        "loop after it was compiled",
        "local function spin(n) local x = 0; for i = 1, n do x = bit.bxor(x, i) end return x end
        for i = 1, 100 do spin(1000) end
        spin(1e15)",
    ),
    (
        "compiled loop in a coroutine",
        "local co = coroutine.wrap(function()
            local x = 0; while true do x = x + 1; if x % 1e6 == 0 then coroutine.yield(x) end end
        end)
        while true do co() end",
    ),
    (
        "arithmetic",
        "local x = 0; while true do x = bit.bxor(x + 1, 3) end",
    ),
    ("tail call", "local function f() return f() end; f()"),
    (
        "caught",
        "while true do pcall(function() while true do end end) end",
    ),
    ("caught calls", "while true do pcall(error) end"),
    (
        "handler",
        "local function spin() while true do end end; xpcall(spin, spin)",
    ),
    (
        "coroutine",
        "coroutine.wrap(function() while true do end end)()",
    ),
    (
        "resumed",
        "while true do
            coroutine.resume(coroutine.create(function() while true do end end))
        end",
    ),
    (
        "after a coroutine",
        "coroutine.resume(coroutine.create(function() while true do end end))
        while true do end",
    ),
    (
        "nested coroutines",
        "local function deep(n)
            if n > 0 then coroutine.resume(coroutine.create(deep), n - 1) end
            while true do end
        end
        while true do deep(5) end",
    ),
    ("iterator", "for _ in function() return true end do end"),
    (
        "index",
        "local t = setmetatable({}, { __index = function(t, k) return t[k + 1] end })
        while true do pcall(function() return t[1] end) end",
    ),
    (
        "sort",
        "table.sort({3, 2, 1}, function() while true do end end)",
    ),
    // No Lua code runs between the comparisons.
    (
        "sorting long strings",
        "local x, list = string.rep('x', 2000000), {}
        local a, b = x .. 'a', x .. 'b'
        for i = 1, 100000 do list[i] = i % 2 == 0 and a or b end
        table.sort(list)",
    ),
    (
        "gsub",
        "string.gsub('abc', '.', function() while true do end end)",
    ),
    (
        "backtracking",
        "string.find(string.rep('a', 3000), string.rep('a*', 30) .. 'b')",
    ),
    (
        "backtracking with captures",
        "string.match(string.rep('a', 3000), string.rep('(a-)', 20) .. 'b')",
    ),
    (
        "backtracking in gsub",
        "string.gsub(string.rep('a', 3000), string.rep('a*', 30) .. 'b', '')",
    ),
    (
        "backtracking in gmatch",
        "for _ in string.gmatch(string.rep('a', 3000), string.rep('a*', 30) .. 'b') do end",
    ),
    (
        "caught backtracking",
        "while true do
            pcall(string.find, string.rep('a', 3000), string.rep('a*', 30) .. 'b')
        end",
    ),
    (
        "quadratic search",
        "local s = string.rep('a', 4000000)
        while true do string.find(s, string.rep('a', 2000000) .. 'b', 1, true) end",
    ),
    (
        "backtracking from a position given as a string",
        "string.find(string.rep('a', 3000), string.rep('a*', 30) .. 'b', '1')",
    ),
    ("move", "table.move({}, 1, 2^52, 2)"),
    // The length of this list is found by doubling the index: 5 * 2^27 or more.
    (
        "insertion into a list with holes",
        "local list = { 1, 2, 3, 4 }
        for i = 27, 0, -1 do list[5 * 2 ^ i] = i; list[4 * 2 ^ i] = i end
        assert(#list >= 2 ^ 29)
        table.insert(list, 1, 0)",
    ),
    (
        "tostring",
        "tostring(setmetatable({}, {__tostring = function() while true do end end}))",
    ),
    (
        "concatenation",
        "while true do local s = string.rep('x', 1000000) end",
    ),
    ("garbage", "while true do collectgarbage() end"),
    (
        "error value",
        "error(setmetatable({}, {__tostring = function() while true do end end}))",
    ),
];

#[test]
fn an_endless_generate_is_an_error_and_the_plugin_stays_usable() {
    for (name, body) in ENDLESS {
        let script = format!(
            "local calls = 0
            local function misbehave() {body} end
            function generate(ctx)
                calls = calls + 1
                if calls % 2 == 0 then misbehave() end
                return {{ method = 'GET', url = 'http://a/' .. calls }}
            end"
        );
        let mut generator = load(&script).unwrap_or_else(|e| panic!("{name}: {e}"));
        for i in 0..3 {
            let result = url(&mut generator);
            assert_eq!(result.unwrap(), format!("http://a/{}", 2 * i + 1), "{name}");
            let error = url(&mut generator).expect_err(name);
            let expected = "generate() took longer than the limit of 100ms";
            assert_eq!(error, expected, "{name}");
        }
    }
}

#[test]
fn loading_has_a_time_limit() {
    let expected = "loading the plugin took longer than the limit of 300ms";
    for (name, body) in ENDLESS {
        assert_eq!(load_error(body), expected, "{name}");
    }
    let generate = "function generate() end";
    for function in ["init", "on_response() end function response_config"] {
        let script = format!("{generate} function {function}() while true do end end");
        assert_eq!(load_error(&script), expected, "{function}");
    }
    // The script is replaced by what the function returns.
    let start = Instant::now();
    for script in [
        "while true do end",
        "function configure() while true do end end",
        "function configure()
            return setmetatable({}, { __index = function() while true do end end })
        end",
    ] {
        let error = config_from_lua(script, LIMITS).unwrap_err().to_string();
        assert_eq!(error, expected, "{script}");
    }
    assert!(start.elapsed() < SOON);
}

/// The host reads the returned table, and reading can run the script's code.
#[test]
fn reading_the_result_is_part_of_the_call() {
    let endless = "while true do end";
    for script in [
        format!("return setmetatable({{}}, {{ __index = function() {endless} end }})"),
        format!(
            "return setmetatable({{ method = 'GET', url = 'http://a/' }},
                {{ __index = function(_, k) if k == 'body' then {endless} end end }})"
        ),
    ] {
        let script = format!("function generate() {script} end");
        let error = url(&mut load(&script).unwrap()).unwrap_err();
        assert!(error.contains("took longer"), "{script}: {error}");
    }

    // Lists end where the table itself ends.
    let script = "function generate()
        local endless = setmetatable({}, { __index = function() return { 'a', 'b' } end })
        return { method = 'GET', url = 'http://a/', headers = endless }
    end";
    let mut generator = load(script).unwrap();
    assert!(generator.generate(&context()).unwrap().headers.is_empty());

    // The context is a table of the script's as well.
    let script = "function generate(ctx)
        setmetatable(ctx, { __newindex = function() while true do end end })
        ctx.session_id = nil
        return { method = 'GET', url = 'http://a/' }
    end";
    assert!(url(&mut load(script).unwrap()).is_err());
}

#[test]
fn a_failed_callback_is_reported_once_by_the_next_generate() {
    let generate = "function generate() return { method = 'GET', url = 'http://a/' } end ";
    let on_response = |body: &str| format!("{generate} function on_response(r) {body} end");

    let mut generator = load(&on_response("while true do end")).unwrap();
    let start = Instant::now();
    for _ in 0..1000 {
        generator.on_response(&response());
    }
    assert!(start.elapsed() < SOON, "every response took the full time");
    let error = url(&mut generator).unwrap_err();
    assert!(error.contains("on_response() took longer"), "{error}");
    assert_eq!(url(&mut generator).unwrap(), "http://a/");

    let mut generator = load(&on_response("error('unhappy')")).unwrap();
    generator.on_response(&response());
    assert!(url(&mut generator).unwrap_err().contains("unhappy"));
    assert!(url(&mut generator).is_ok());

    let script = format!("{generate} function update_targets() while true do end end");
    let mut generator = load(&script).unwrap();
    generator.update_targets(vec!["http://new/".to_string()].into());
    let error = url(&mut generator).unwrap_err();
    assert!(error.contains("update_targets() took longer"), "{error}");
    assert!(url(&mut generator).is_ok());
}

/// It may define the function at any time.
#[test]
fn new_targets_are_taken_unless_the_script_cannot_see_them() {
    let generate = "function generate(ctx) return { url = 'http://a/' } end";
    for (script, taken) in [
        (generate.to_string(), false),
        (format!("{generate} function update_targets(t) end"), true),
        (
            format!("{generate} function init() update_targets = function(t) end end"),
            true,
        ),
        (
            "function generate(ctx) update_targets = print return { url = 'http://a/' } end".into(),
            true,
        ),
    ] {
        let changes = load(&script).unwrap().target_changes();
        assert_eq!(changes.check().is_ok(), taken, "{script}");
    }
}

#[test]
fn memory_is_limited() {
    let hoards = [
        "local t = {}; while true do t[#t + 1] = {} end",
        "local s = 'x'; while true do s = s .. s end",
        "return string.rep('x', 1e9)",
        "return string.rep('x', 1e6, string.rep('y', 1e6))",
        "local t = {}; for i = 1, 1e9 do t[i] = coroutine.create(print) end",
        "local s = string.rep('%s', 200)
        local x = string.rep('x', 1e6)
        local t = {}; for i = 1, 200 do t[i] = x end
        return string.format(s, unpack(t))",
        "local t = {}; for i = 1, 1000 do t[i] = string.rep('x', 1e5) end
        return table.concat(t)",
        "local x = string.rep('x', 1e6); return string.gsub(x, 'x', string.rep('y', 1000))",
        "local t = {}; while true do pcall(function() while true do t[#t + 1] = {} end end) end",
    ];
    // The last one catches the errors, until the time is up.
    for (i, hoard) in hoards.iter().enumerate() {
        let script = format!(
            "local calls = 0
            local function hoard() {hoard} end
            function generate()
                calls = calls + 1
                if calls % 2 == 0 then hoard() end
                return {{ method = 'GET', url = 'http://a/' .. calls }}
            end"
        );
        let limits = PluginLimits {
            call_timeout: Duration::from_millis(if i + 1 == hoards.len() { 500 } else { 10_000 }),
            ..LIMITS
        };
        let mut generator = load_with(&script, limits).unwrap();
        for _ in 0..3 {
            url(&mut generator).unwrap_or_else(|e| panic!("{hoard}: {e}"));
            let error = url(&mut generator).expect_err(hoard);
            assert!(
                error.contains("not enough memory")
                    || error.contains("took longer")
                    || error.contains("string too large"),
                "{hoard}: {error}"
            );
        }
    }
    let error = load_error("x = string.rep('x', 1e9)");
    assert!(error.contains("not enough memory"), "{error}");
    assert!(
        error.contains("limit is 16 MiB, see --plugin-memory"),
        "{error}"
    );
}

/// Each time with garbage of a different kind and size.
#[test]
fn running_out_of_memory_does_not_last() {
    let script = "local calls = 0
        local hoards = {
            function() local t = {} for i = 1, 1e9 do t['k' .. i] = i * 1.5 end end,
            function() local t = {} while true do t = { t, {} } end end,
            function() local t = {} for i = 1, 1e9 do t[i] = i .. 'x' end end,
        }
        function generate()
            calls = calls + 1
            if calls % 4 ~= 0 then hoards[calls % 4]() end
            return { method = 'GET', url = 'http://a/' .. calls }
        end";
    let limits = PluginLimits {
        memory_mb: 16,
        ..PATIENT
    };
    let mut generator = load_with(script, limits).unwrap();
    for _ in 0..10 {
        for _ in 0..3 {
            let error = url(&mut generator).unwrap_err();
            assert!(error.contains("--plugin-memory"), "{error}");
        }
        url(&mut generator).unwrap();
    }
}

/// The same string in every element takes little memory in Lua.
#[test]
fn requests_have_a_size_limit() {
    for list in ["{ s, s }", "{ '', '' }"] {
        let script = format!(
            "local s, headers = string.rep('x', 100000), {{}}
            for i = 1, 100000 do headers[i] = {list} end
            function generate()
                return {{ method = 'GET', url = 'http://a/', headers = headers }}
            end"
        );
        let mut generator = load_with(&script, PATIENT).unwrap();
        let error = url(&mut generator).unwrap_err();
        assert!(error.contains("too large"), "{error}");
    }
    let script = "function configure()
        local pattern, list = { pattern = string.rep('x', 100000) }, {}
        for i = 1, 100000 do list[i] = pattern end
        return { url_patterns = list }
    end";
    let error = config_from_lua(script, PATIENT).unwrap_err().to_string();
    assert!(error.contains("too large"), "{error}");
}

/// Each of these would crash the process if it overflowed the native stack.
#[test]
fn endless_recursion_is_an_error() {
    for recursion in [
        "local function f() return 1 + f() end; f()",
        "local function f() pcall(f); error('x') end; f()",
        "local function f() coroutine.wrap(f)() end; f()",
        "local function f() assert(coroutine.resume(coroutine.create(f))) end; f()",
        "local t = setmetatable({}, {})
        getmetatable(t).__tostring = function() return string.format('%s', t) end
        tostring(t)",
        "local t = setmetatable({}, {})
        getmetatable(t).__tostring = function() return tostring(t) .. 'x' end
        print(t)",
        "local function f() return (string.gsub('x', 'x', f)) end; f()",
        "local function f() table.sort({2, 1}, f) end; f()",
        "local function f() xpcall(f, f); error('x') end; f()",
        "local t = setmetatable({}, {})
        getmetatable(t).__index = function(_, k) return t[k] .. 'x' end
        local x = t.x",
        "local t = setmetatable({}, {})
        getmetatable(t).__lt = function(a, b) return not (a < b) end
        local x = t < t",
        "local t = setmetatable({}, {})
        getmetatable(t).__concat = function(a, b) return (a .. b) .. 'x' end
        local x = t .. t",
        "local t = setmetatable({}, {}); getmetatable(t).__index = t
        local x = t.x",
        "table.foreach({1}, function(_, _) error(string.rep('(', 1e5)) end)",
        "local p = string.rep('(', 1e5); string.find('x', p)",
        "string.find(string.rep('a', 1e5), string.rep('a?', 1e5))",
    ] {
        // Shows the culprit with --nocapture after a crash.
        println!("{recursion}");
        let script = format!("function generate() {recursion} end");
        assert!(url(&mut load(&script).unwrap()).is_err(), "{recursion}");
    }
    let nested = format!("x = {}1{}", "(".repeat(100_000), ")".repeat(100_000));
    load_error(&nested);
    load_error(&format!(
        "x = {}{}",
        "{".repeat(100_000),
        "}".repeat(100_000)
    ));
}

#[test]
fn scripts_reach_nothing_outside_of_their_state() {
    for name in [
        "io",
        "package",
        "require",
        "module",
        "debug",
        "ffi",
        "jit",
        "load",
        "loadstring",
        "loadfile",
        "dofile",
        "getfenv",
        "setfenv",
        "newproxy",
        "gcinfo",
    ] {
        assert_eq!(eval(name), "nil", "{name}");
    }
    for name in [
        "execute",
        "exit",
        "getenv",
        "remove",
        "rename",
        "setlocale",
        "tmpname",
    ] {
        assert_eq!(eval(&format!("os.{name}")), "nil", "os.{name}");
    }
    assert_eq!(eval("string.dump"), "nil");
    assert_eq!(eval("getmetatable('').__index == string"), "true");
    assert_eq!(eval("('x').dump"), "nil");

    // New functions of the library have to be looked at first.
    let mut names: Vec<_> = eval(
        "(function()
            local names = {}
            for name, value in pairs(_G) do
                names[#names + 1] = name
                if type(value) == 'table' and value ~= _G then
                    for member in pairs(value) do names[#names + 1] = name .. '.' .. member end
                end
            end
            return table.concat(names, ' ')
        end)()",
    )
    .split(' ')
    .map(String::from)
    .collect();
    names.sort();
    if LUA54 {
        let expected = "_G _VERSION assert collectgarbage coroutine coroutine.create \
            coroutine.isyieldable coroutine.resume coroutine.running coroutine.status \
            coroutine.wrap coroutine.yield error generate getmetatable ipairs math math.abs \
            math.acos math.asin math.atan math.atan2 math.ceil math.cos math.cosh math.deg \
            math.exp math.floor math.fmod math.frexp math.huge math.ldexp math.log math.log10 \
            math.max math.maxinteger math.min math.mininteger math.modf math.pi math.pow \
            math.rad math.random math.randomseed math.sin math.sinh math.sqrt math.tan \
            math.tanh math.tointeger math.type math.ult next os os.clock os.date os.difftime \
            os.time pairs pcall print rawequal rawget rawlen rawset select setmetatable string \
            string.byte string.char string.find string.format string.gmatch string.gsub \
            string.len string.lower string.match string.pack string.packsize string.rep \
            string.reverse string.sub string.unpack string.upper table table.concat \
            table.insert table.move table.pack table.remove table.sort table.unpack tonumber \
            tostring type utf8 utf8.char utf8.charpattern utf8.codepoint utf8.codes utf8.len \
            utf8.offset xpcall";
        assert_eq!(names.join(" "), expected);
        return;
    }
    let expected = "_G _VERSION assert bit bit.arshift bit.band bit.bnot bit.bor bit.bswap \
        bit.bxor bit.lshift bit.rol bit.ror bit.rshift bit.tobit bit.tohex collectgarbage \
        coroutine coroutine.create coroutine.resume coroutine.running coroutine.status \
        coroutine.wrap coroutine.yield error generate getmetatable ipairs math math.abs \
        math.acos math.asin math.atan math.atan2 math.ceil math.cos math.cosh math.deg math.exp \
        math.floor math.fmod math.frexp math.huge math.ldexp math.log math.log10 math.max \
        math.min math.modf math.pi math.pow math.rad math.random math.randomseed math.sin \
        math.sinh math.sqrt math.tan math.tanh next os os.clock os.date os.difftime os.time \
        pairs pcall print rawequal rawget rawset select setmetatable string string.byte \
        string.char string.find string.format string.gmatch string.gsub string.len string.lower \
        string.match string.rep string.reverse string.sub string.upper table table.concat \
        table.foreach table.foreachi table.getn table.insert table.maxn table.move table.remove \
        table.sort tonumber tostring type unpack xpcall";
    assert_eq!(names.join(" "), expected);
}

/// `outside(...)` names everything that can be reached from its arguments, from
/// the environment, from metatables and from the errors of all functions, but is
/// not one of the functions that the environment has by name.
const OUTSIDE: &str = "
    local loaders = {
        'io', 'package', 'require', 'module', 'debug', 'ffi', 'jit', 'load', 'loadstring',
        'loadfile', 'dofile', 'getfenv', 'setfenv', 'newproxy',
    }
    local others = { 'execute', 'exit', 'getenv', 'remove', 'rename', 'setlocale', 'tmpname' }
    local library = {}
    for _, value in pairs(_G) do
        if type(value) == 'function' then library[value] = true end
        if type(value) == 'table' then
            for _, member in pairs(value) do
                if type(member) == 'function' then library[member] = true end
            end
        end
    end
    function outside(...)
        local seen, found = {}, {}
        local function visit(value, path)
            local metatable = getmetatable(value)
            if metatable ~= nil and not seen[metatable] then
                seen[metatable] = true
                visit(metatable, path .. ' metatable')
            end
            if type(value) == 'userdata' then found[#found + 1] = path end
            if type(value) == 'function' and not library[value] and _G[path:sub(4)] ~= value then
                found[#found + 1] = path
            end
            if type(value) == 'table' and not seen[value] then
                seen[value] = true
                for key, member in next, value do
                    visit(key, path .. ' key')
                    visit(member, path .. '.' .. tostring(key))
                end
            end
        end
        for i = 1, select('#', ...) do visit((select(i, ...)), 'argument ' .. i) end
        visit(_G, '_G')
        for _, value in ipairs({ '', 1, true, print, coroutine.create(print) }) do
            visit(value, type(value))
        end
        visit(nil, 'nil')
        for f in pairs(library) do
            for _, arguments in ipairs({ {}, { {} }, { '', {} } }) do
                if f ~= coroutine.yield then
                    local ok, message = pcall(f, arguments[1], arguments[2])
                    if not ok then visit(message, 'error') end
                end
            end
        end
        for _, name in ipairs(loaders) do
            if _G[name] ~= nil then found[#found + 1] = name end
        end
        for _, name in ipairs(others) do
            if os[name] ~= nil then found[#found + 1] = 'os.' .. name end
        end
        if ('').dump ~= nil then found[#found + 1] = 'string.dump' end
        return '[' .. table.concat(found, ', ') .. ']'
    end
";

/// Wherever a script is called, it finds the same confined environment.
#[test]
fn no_entry_point_and_no_value_leads_outside() {
    let script = format!(
        "{OUTSIDE}
        local seen = {{ 'load ' .. outside() }}
        local function note(name, ...) seen[#seen + 1] = name .. ' ' .. outside(...) end
        function init(targets) note('init', targets) end
        function update_targets(targets) note('update_targets', targets) end
        function response_config()
            note('response_config')
            return {{ headers = true, body = true }}
        end
        function on_response(response) note('on_response', response) end
        function generate(ctx)
            note('generate', ctx)
            coroutine.wrap(function() note('coroutine', coroutine.running()) end)()
            return {{ method = 'GET', url = 'http://t/' .. table.concat(seen, '; ') }}
        end"
    );
    let mut generator = load_with(&script, PATIENT).unwrap();
    generator.on_response(&response());
    let targets = Targets::resolve(vec!["http://127.0.0.1:1/".into()], Protocol::Http).unwrap();
    generator.update_targets(targets);
    let mut seen: Vec<_> = url(&mut generator)
        .unwrap()
        .split("; ")
        .map(String::from)
        .collect();
    seen.sort();
    let expected = [
        "coroutine",
        "generate",
        "init",
        "load",
        "on_response",
        "response_config",
        "update_targets",
    ];
    assert_eq!(seen, expected.map(|name| format!("{name} []")));

    // Hybrid plugins.
    let script =
        format!("{PRELUDE}{OUTSIDE} function configure() error('found ' .. outside()) end");
    let error = config_from_lua(&script, PATIENT).err().unwrap().to_string();
    assert!(error.contains("found []"), "{error}");
}

#[test]
fn bytecode_is_refused() {
    // The header that string.dump writes.
    let header = if LUA54 { "\u{1b}LuaT" } else { "\u{1b}LJ\u{2}" };
    let setup = PluginSetup::<HttpRequestSpec>::new(&["http://target/".into()], ()).unwrap();
    let error = LuaJitGenerator::with_setup(header, setup).err().unwrap();
    assert!(error.to_string().contains("binary"), "{error}");
}

#[test]
fn every_instance_has_its_own_random_numbers() {
    let numbers = || {
        let script = "function generate()
            return { method = 'GET', url = 'http://t/' .. math.random(2^30) }
        end";
        let mut generator = load(script).unwrap();
        [(); 3].map(|()| url(&mut generator).unwrap())
    };
    assert_ne!(numbers(), numbers());

    let seeded = "(function() math.randomseed(7); return math.random(2^30) end)()";
    assert_eq!(eval(seeded), eval(seeded));
}

#[test]
fn responses_arrive_as_the_script_asked() {
    let script = "
        local seen = ''
        function response_config() return { headers = true, body = true } end
        function on_response(r)
            seen = r.status .. r.headers.a .. r.body .. r.response_size .. tostring(r.error)
        end
        function generate() return { method = 'GET', url = 'http://t/' .. seen } end";
    let mut generator = load(script).unwrap();
    generator.on_response(&response());
    assert_eq!(url(&mut generator).unwrap(), "200bok2nil");

    // A second response without them leaves nothing behind.
    let bare = ExecutionResult {
        response_headers: None,
        response_body: None,
        ..response()
    };
    let script = script.replace("r.headers.a .. r.body", "tostring(r.headers or r.body)");
    let mut generator = load(&script).unwrap();
    generator.on_response(&response());
    generator.on_response(&bare);
    assert_eq!(url(&mut generator).unwrap(), "200nil2nil");

    assert!(load_error(
        "function generate() end function on_response() end
        function response_config() return { body = 'yes' } end"
    )
    .contains("'body' must be a boolean or \"bytes\""));
}

/// The same as in the other languages.
#[test]
fn headers_arrive_by_name_or_as_a_list() {
    let load = |config: &str| {
        let script = format!(
            "local seen
            local function text(value)
                if type(value) ~= 'table' then return tostring(value) end
                local parts = {{}}
                for k, v in pairs(value) do table.insert(parts, k .. ': ' .. text(v)) end
                table.sort(parts)
                return '{{' .. table.concat(parts, ', ') .. '}}'
            end
            function on_response(r) seen = text(r.headers) end
            function generate() return {{ url = 'http://t/' .. seen }} end
            {config}"
        );
        load_with(&script, PATIENT)
    };
    let last = "{set-cookie: b=2, via: c}";
    let all = "{1: {1: set-cookie, 2: a=1}, 2: {1: set-cookie, 2: b=2}, 3: {1: via, 2: c}}";
    for (config, expected) in [
        ("", last),
        (
            "function response_config() return { headers = true } end",
            last,
        ),
        (
            "function response_config() return { headers = 'list' } end",
            all,
        ),
    ] {
        let mut generator = load(config).unwrap();
        let headers = pairs(&[("set-cookie", "a=1"), ("set-cookie", "b=2"), ("via", "c")]);
        for (response_headers, expected) in [(Some(headers), expected), (None, "nil")] {
            generator.on_response(&ExecutionResult {
                response_headers,
                ..response()
            });
            assert_eq!(url(&mut generator).unwrap(), expected, "{config}");
        }
    }
    for (config, expected) in [
        (
            "{ headers = 'map' }",
            "'headers' must be a boolean or \"list\"",
        ),
        (
            "{ header = true, headers = true, body = true }",
            "unknown field 'header'; the fields are headers, body",
        ),
    ] {
        let config = format!("function response_config() return {config} end");
        let error = load(&config).err().unwrap().to_string();
        assert!(error.contains(expected), "{config}: {error}");
    }
}

/// The functions that the sandbox replaces work like the originals.
#[test]
fn library_functions_keep_their_meaning() {
    for (expression, expected) in [
        ("string.format('%5.1f|%s|%q|%d', 1.5, true, 'a\"b', 3)", "  1.5|true|\"a\\\"b\"|3"),
        ("string.format('%s %s', setmetatable({}, {__tostring = function() return 'T' end}), nil)", "T nil"),
        ("select('#', pcall(string.format, '%d', 'x'))", "2"),
        ("string.format('100%%')", "100%"),
        ("string.format('%s%s%s%s%s', 1, 2, 3, 4, 5)", "12345"),
        ("string.format('%s', nil)", "nil"),
        // Missing, which is something else than nil.
        ("string.format('%s')", "error"),
        ("string.format('%s%s%s%s', 1, 2, 3)", "error"),
        ("string.format('%s%s', {}, 1):find('table') == 1", "true"),
        ("('a.b'):find('.', 1, true)", "2"),
        ("select('#', ('abc'):find('(b)()'))", "4"),
        ("('abc'):find('c', -1)", "3"),
        ("('abc'):find('', 10)", if LUA54 { "nil" } else { "4" }),
        ("('x=1, y=2'):gsub('(%w)=(%w)', '%2=%1')", "1=x, 2=y"),
        ("('abc'):gsub('', '-')", "-a-b-c-"),
        ("('abc'):gsub('%w', { a = '1', b = true })", "error"),
        ("('abc'):gsub('%w', { a = '1', b = false })", "1bc"),
        ("('abc'):gsub('%w', function(c) return c:upper() end, 2)", "ABc"),
        ("select(2, ('abc'):gsub('%w', '%0%0'))", "3"),
        ("table.concat((function() local t = {3,1,2}; table.sort(t); return t end)())", "123"),
        ("select(2, xpcall(function(x) error(x, 0) end, function(e) return e .. '!' end, 'a'))", "a!"),
        ("(function() local t = {1,3}; table.insert(t, 2, 2); table.insert(t, 4); return table.concat(t) end)()", "1234"),
        ("pcall(table.insert, {}, 'x', 1)", "false"),
        ("pcall(table.insert, {}, -2^31, 1)", "false"),
        ("pcall(table.insert, {}, '-2147483648', 1)", "false"),
        ("('abc'):find('c', '-1')", "3"),
        ("('abc'):find('a', 0/0)", if LUA54 { "error" } else { "1" }),
        ("coroutine.wrap(function(a) return coroutine.yield(a + 1) + 1 end)(1)", "2"),
        ("select(2, coroutine.resume(coroutine.create(function() error('x', 0) end)))", "x"),
        ("pcall(coroutine.wrap(function() error('x') end))", "false"),
        ("pcall(coroutine.resume, 1)", "false"),
    ] {
        let expression = format!(
            "(function() local ok, r = pcall(function() return ({expression}) end)
            return ok and tostring(r) or 'error' end)()"
        );
        assert_eq!(eval(&expression), expected, "{expression}");
    }
}

#[test]
fn sorting_is_correct_for_all_sizes() {
    let script = "(function()
        for n = 0, 300 do
            local t = {}
            for i = 1, n do t[i] = math.random(n) end
            table.sort(t)
            for i = 2, n do if t[i - 1] > t[i] then return n end end
            if #t ~= n then return n end
            table.sort(t, function(a, b) return a > b end)
            for i = 2, n do if t[i - 1] < t[i] then return n end end
        end
        return 'sorted'
    end)()";
    assert_eq!(eval(script), "sorted");
}

/// The scripts in the repository do not need what is missing.
#[test]
fn the_examples_run() {
    let directory = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../netanvil-plugin/examples/scripts"
    );
    let mut count = 0;
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "lua") {
            continue;
        }
        let script = std::fs::read_to_string(&path).unwrap();
        count += 1;
        if script.contains("function configure") {
            config_from_lua(&script, PATIENT).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        } else if script.contains("query_name") {
            let targets = ["127.0.0.1:53".to_string()];
            let mut generator =
                LuaJitGenerator::<netanvil_types::DnsRequestSpec>::new(&script, &targets).unwrap();
            generator.generate(&context()).unwrap();
        } else {
            let mut generator = load(&script).unwrap_or_else(|e| panic!("{path:?}: {e}"));
            for _ in 0..50 {
                generator.on_response(&response());
                url(&mut generator).unwrap_or_else(|e| panic!("{path:?}: {e}"));
            }
        }
    }
    assert!(count >= 8, "{count}");
}

/// Every library function with every combination of odd arguments. They run in
/// C, where the time limit cannot interrupt them, so none may take long.
#[test]
fn no_library_function_takes_long() {
    let script = r#"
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
    let mut generator = load_with(script, limits).unwrap();
    let slowest = loop {
        let result = url(&mut generator).unwrap();
        if result != "more" {
            break result;
        }
    };
    let seconds: f64 = slowest.split(' ').next().unwrap().parse().unwrap();
    assert!(seconds < 0.1, "{slowest}");
}

/// The time for a date grows with the length of its format.
#[test]
fn date_formats_have_a_maximum_length() {
    let date = |n| eval(&format!("pcall(os.date, string.rep('x', {n}))"));
    assert_eq!(date(1000), "true");
    assert_eq!(date(1001), "false");
    assert_eq!(eval("os.date('!%Y-%m-%d', 0)"), "1970-01-01");
}

/// Whether LuaJIT compiled a loop shows in the time it takes. The calls in it
/// keep interpreted code far behind.
#[cfg(feature = "luajit")]
#[test]
fn scripts_are_compiled() {
    let script = "
        local function step(x) return bit.band(x + 7, 1023) end
        function generate()
            local x = 0
            for i = 1, 3e6 do x = step(x) end
            return { url = 'http://t/' .. x .. ' ' .. tostring(jit) }
        end";
    let fastest = |run: &mut dyn FnMut()| {
        let mut time = || {
            let start = Instant::now();
            run();
            start.elapsed()
        };
        (0..5).map(|_| time()).min().unwrap()
    };
    let mut generator = load_with(script, PATIENT).unwrap();
    let compiled = fastest(&mut || {
        // The library itself stays out of reach.
        assert!(url(&mut generator).unwrap().ends_with(" nil"));
    });

    // Without its library, the JIT compiler does not start.
    let lua = mlua::Lua::new_with(mlua::StdLib::BIT, mlua::LuaOptions::default()).unwrap();
    lua.load(script).exec().unwrap();
    let generate: mlua::Function = lua.globals().get("generate").unwrap();
    let interpreted = fastest(&mut || drop(generate.call::<mlua::Table>(()).unwrap()));
    assert!(
        compiled * 3 < interpreted,
        "{interpreted:?} interpreted, {compiled:?} compiled"
    );
}

/// The time runs out at every point of recording and compiling, which another
/// thread than that of the script interrupts.
#[cfg(feature = "luajit")]
#[test]
fn interruptions_meet_the_compiler() {
    let limits = PluginLimits {
        load_timeout: Duration::from_millis(60_000),
        call_timeout: Duration::from_millis(1),
        memory_mb: 64,
    };
    // New code all the time, and none of it runs for long.
    let script = "
        local steps = {}
        for i = 1, 200 do
            steps[i] = function(x) for j = 1, 60 do x = bit.bxor(x + j, i) end return x end
        end
        function generate()
            local i, x = 0, 0
            while true do i = i % 200 + 1; x = steps[i](x) end
        end";
    for _ in 0..4 {
        let mut generator = load_with(script, limits).unwrap();
        for _ in 0..50 {
            let start = Instant::now();
            assert!(url(&mut generator).unwrap_err().contains("longer than"));
            assert!(start.elapsed() < SOON);
        }
    }
}

#[test]
fn insertion_works_for_all_positions() {
    for (expression, expected) in [
        ("insert({ 1, 2 }, 1, 0)", "0 1 2"),
        ("insert({ 1, 2 }, 2, 0)", "1 0 2"),
        ("insert({ 1, 2 }, '3', 0)", "1 2 0"),
        ("insert({ 1, 2 }, 0)", "1 2 0"),
        ("insert({}, 1, 0)", "0"),
        // An error in Lua 5.4.
        #[cfg(not(feature = "lua54"))]
        ("insert({ 1, 2 }, 2.5, 0)", "1 0 2"),
        // Far enough from the end to be moved by other code.
        ("insert(numbers(3000), 2, 0, 4)", "1 0 2 3"),
        ("insert(numbers(3000), 2999, 0, 4)", "1 2 3 4"),
    ] {
        let script = format!(
            "local function numbers(n) local t = {{}}; for i = 1, n do t[i] = i end; return t end
            local function insert(t, a, b, keep)
                local n = #t
                if b then table.insert(t, a, b) else table.insert(t, a) end
                assert(#t == n + 1 and (n < 3000 or t[3001] == 3000))
                return table.concat(t, ' ', 1, keep)
            end
            function generate() return {{ url = 'http://t/' .. ({expression}) }} end"
        );
        let mut generator = load_with(&script, PATIENT).unwrap();
        assert_eq!(url(&mut generator).as_deref(), Ok(expected), "{expression}");
    }
    for position in [
        "0", "-1", "4", "2^31", "2^32 + 1", "2^53", "1/0", "0/0", "nil",
    ] {
        let expression = format!("pcall(table.insert, {{ 1, 2 }}, {position}, 0)");
        assert_eq!(eval(&expression), "false", "{position}");
    }
}

/// What only Lua 5.4 has.
#[cfg(feature = "lua54")]
mod lua54 {
    use super::*;

    /// Handlers of variables that are closed also run after an interruption.
    /// The other calls would spend their time in C.
    #[test]
    fn nothing_outlasts_the_time_limit() {
        for body in [
            "local endless <close> = setmetatable({}, { __close = spin }) spin()",
            "while true do pcall(function()
                local endless <close> = setmetatable({}, { __close = spin })
                spin()
            end) end",
            "while true do coroutine.resume(coroutine.create(function()
                local endless <close> = setmetatable({}, { __close = spin })
                spin()
            end)) end",
            "while true do pcall(coroutine.wrap(function()
                local endless <close> = setmetatable({}, { __close = spin })
                spin()
            end)) end",
            "table.concat(setmetatable({}, { __index = function() return '' end }), '', 1, 2^60)",
            "table.concat(setmetatable({}, {
                __index = function() return '' end, __len = function() return 2^60 end }))",
            "table.remove(setmetatable({}, { __len = function() return 2^60 end }), 1)",
            "table.insert(setmetatable({}, { __len = function() return 2^60 end }), 1, 1)",
            // The second answer is another one.
            "local n = 0
            local function len() n = n + 1; return n == 1 and 10 or 2^60 end
            table.remove(setmetatable({}, { __len = len }), 1)
            n = 0
            table.insert(setmetatable({}, { __len = len }), 1, 1)
            spin()",
            "table.move({}, math.mininteger + 2, -1, math.mininteger + 1)",
            "table.move({}, 1, 2^60, 1, {})",
            "while true do string.rep('', 2^60) string.rep('', 2^60, '') end",
            "while true do utf8.len(string.rep('x', 1000000)) end",
        ] {
            println!("{body}");
            let script = format!(
                "local function spin() while true do end end
                local calls = 0
                local function misbehave() {body} end
                function generate()
                    calls = calls + 1
                    if calls % 2 == 0 then misbehave() end
                    return {{ url = 'http://a/' .. calls }}
                end"
            );
            let mut generator = load(&script).unwrap();
            for i in 0..3 {
                assert_eq!(
                    url(&mut generator).unwrap(),
                    format!("http://a/{}", 2 * i + 1)
                );
                let error = url(&mut generator).unwrap_err();
                assert_eq!(error, "generate() took longer than the limit of 100ms");
            }
        }
    }

    /// Lua runs them with hooks turned off.
    #[test]
    fn finalizers_and_closing_of_coroutines_are_not_available() {
        for script in [
            "setmetatable({}, { __gc = function() while true do end end })",
            "setmetatable({}, { __gc = false })",
        ] {
            assert!(load_error(script).contains("__gc"));
        }
        // Without effect if it comes later.
        let late = "
            local mt = {}
            for i = 1, 1000 do setmetatable({}, mt) end
            mt.__gc = function() while true do end end
            collectgarbage()
            function generate() return { url = 'http://t/x' } end";
        assert_eq!(url(&mut load(late).unwrap()).unwrap(), "x");
        assert_eq!(eval("coroutine.close"), "nil");
    }

    /// Lists that are too long for the native functions.
    #[test]
    fn table_functions_keep_their_meaning() {
        let numbers = "(function(n, mt)
            local t = {}; for i = 1, n do t[i] = i end; return setmetatable(t, mt)
        end)";
        for (expression, expected) in [
            (
                "#table.concat(numbers(12345), ', ')",
                "75307",
            ),
            ("table.concat(numbers(5000), ' ', 4998)", "4998 4999 5000"),
            ("table.concat(numbers(5000), ' ', 2000, 1000)", ""),
            ("select(2, pcall(table.concat, {}, '', 1, 5000)):match('invalid value')",
                "invalid value"),
            ("select(2, pcall(table.concat, {}, '', math.mininteger, math.maxinteger)):match('invalid value')",
                "invalid value"),
            ("table.remove(numbers(3000), 1)", "1"),
            ("table.remove(numbers(3000))", "3000"),
            ("table.remove(numbers(3), '2')", "2"),
            ("table.remove({})", "nil"),
            ("pcall(table.remove, numbers(3), 5)", "false"),
            ("pcall(table.remove, numbers(3), 0)", "false"),
            ("pcall(table.remove, 1)", "false"),
            ("(function() local t = numbers(3000); table.remove(t, 2)
                return #t .. ' ' .. table.concat(t, ' ', 1, 3) .. ' ' .. t[2999] end)()",
                "2999 1 3 4 3000"),
            ("(function() local t = numbers(3, {}); table.remove(t, 1)
                table.insert(t, 1, 7); return table.concat(t, ' ') end)()", "7 2 3"),
            ("(function() local t = table.move(numbers(3000), 1, 3000, 2)
                return t[1] .. ' ' .. t[2] .. ' ' .. t[3001] end)()", "1 1 3000"),
            ("(function() local t = table.move(numbers(3000), 2, 3000, 1)
                return t[1] .. ' ' .. t[2999] .. ' ' .. t[3000] end)()", "2 3000 3000"),
            ("(function() local t = table.move(numbers(3000), 1, 3000, 5, {})
                return tostring(t[4]) .. ' ' .. t[5] .. ' ' .. t[3004] end)()", "nil 1 3000"),
            ("select(2, pcall(table.move, {}, math.mininteger, 1, 1)):match('too many')", "too many"),
            ("string.rep('', 5, '-')", "----"),
            ("string.rep('ab', 2)", "abab"),
            ("pcall(string.rep, '')", "false"),
            ("('abc'):gmatch('.', 3)()", "c"),
            ("(string.rep('a', 9999) .. 'bc'):gmatch('%a?%a?%a?%a?c', -1)()", "c"),
            ("(('abc'):gmatch('', 9)())", "nil"),
            ("(string.rep('a', 9999):gmatch('b*b*b*b*', 10001)())", "nil"),
            ("math.type(3) .. (7 // 2) .. (5 & 6)", "integer34"),
            ("utf8.char(8364)", "\u{20ac}"),
        ] {
            let script = expression.replace("numbers", numbers);
            assert_eq!(eval(&script), expected, "{expression}");
        }
    }
}

/// The headers of a request with the given `headers` field, or the error.
fn headers_of(headers: &str) -> Result<Vec<(String, String)>, String> {
    let script =
        format!("function generate() return {{ url = 'http://a/', headers = {headers} }} end");
    let result = load(&script).unwrap().generate(&context());
    result.map(|spec| spec.headers).map_err(|e| e.to_string())
}

fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

#[test]
fn headers_can_be_a_table_of_names_and_values() {
    // Sorted by name, so that every request is the same.
    assert_eq!(
        headers_of("{ ['X-B'] = 'two', ['X-A'] = 1, c = 1.5, b = 'x', a = 'y' }").unwrap(),
        pairs(&[
            ("X-A", "1"),
            ("X-B", "two"),
            ("a", "y"),
            ("b", "x"),
            ("c", "1.5")
        ])
    );
    assert_eq!(
        headers_of("{ { 'b', 2 }, { 'a', 'x' } }").unwrap(),
        pairs(&[("b", "2"), ("a", "x")])
    );
    // A list that was not filled in order is still a list.
    assert_eq!(
        headers_of(
            "(function() local t = {} t[2] = { 'b', '' } t[1] = { 'a', '' } return t end)()"
        )
        .unwrap(),
        pairs(&[("a", ""), ("b", "")])
    );
    assert_eq!(headers_of("{}").unwrap(), pairs(&[]));
}

#[test]
fn headers_of_the_wrong_shape_are_an_error() {
    for headers in [
        // Both forms.
        "{ { 'a', '1' }, b = '2' }",
        "{ b = '2', { 'a', '1' } }",
        // Not a list.
        "{ { 'a' } }",
        "{ { 'a', '1', '2' } }",
        "{ { 'a', '1', q = 2 } }",
        "{ { 'a', true } }",
        "{ { name = 'a', value = '1' } }",
        "{ 'a', '1' }",
        // Not a value.
        "{ a = { '1' } }",
        "{ a = true }",
        "{ a = '1', [true] = '2' }",
        "'a: 1'",
    ] {
        let error = headers_of(headers).expect_err(headers);
        assert!(error.contains("'headers' must be"), "{headers}: {error}");
    }
}

#[test]
fn a_field_that_nothing_reads_is_an_error() {
    for (table, name) in [
        ("{ url = 'http://a/', header = { a = '1' } }", "header"),
        ("{ url = 'http://a/', Body = 'x' }", "Body"),
        ("{ url = 'http://a/', 'x' }", "[1]"),
        (
            "setmetatable({ bdy = 'x' }, { __index = { url = 'http://a/' } })",
            "bdy",
        ),
    ] {
        let script = format!("function generate() return {table} end");
        let error = load(&script).unwrap().generate(&context()).unwrap_err();
        let error = error.to_string();
        assert!(
            error.contains(&format!("unknown field '{name}'")),
            "{table}: {error}"
        );
    }
}

#[test]
fn a_url_without_a_scheme_is_an_error() {
    for url in ["/items/1", "a:80/items", ""] {
        let script = format!("function generate() return {{ url = '{url}' }} end");
        let error = load(&script).unwrap().generate(&context()).unwrap_err();
        let error = error.to_string();
        assert!(
            error.contains("'url' has to begin with http://"),
            "{url}: {error}"
        );
    }
    let script = "function generate() return { url = 'HTTPS://a/' } end";
    load(script).unwrap().generate(&context()).unwrap();
}

#[test]
fn a_map_counts_towards_the_limits() {
    let small = PluginLimits {
        memory_mb: 16,
        ..PATIENT
    };
    let script = "local many = {} for i = 1, 70000 do many['h' .. i] = '' end
        function generate() return { url = 'http://a/', headers = many } end";
    let mut generator = load_with(script, small).unwrap();
    let error = generator.generate(&context()).unwrap_err().to_string();
    assert!(error.contains("the request is too large"), "{error}");
}

#[test]
fn the_hybrid_configuration_takes_a_table_of_headers() {
    let configure = |fields: &str| {
        let script = format!(
            "function configure() return {{ url_patterns = {{ {{ pattern = 'http://a/' }} }}, {fields} }} end"
        );
        netanvil_plugin_luajit::config_from_lua(&script, LIMITS)
    };
    let config = configure("headers = { ['X-B'] = 2, ['X-A'] = '1' }").unwrap();
    assert_eq!(config.headers, pairs(&[("X-A", "1"), ("X-B", "2")]));
    let error = configure("body_tempalte = 'x'").unwrap_err().to_string();
    assert!(error.contains("unknown field 'body_tempalte'"), "{error}");
    let script = "function configure()
        return { url_patterns = { { pattern = 'http://a/', weigth = 3 } } } end";
    let error = netanvil_plugin_luajit::config_from_lua(script, LIMITS)
        .unwrap_err()
        .to_string();
    assert!(error.contains("unknown field 'weigth'"), "{error}");
}

#[test]
fn a_list_with_a_gap_is_an_error_that_says_where() {
    for (headers, position) in [
        ("{ { 'a', '1' }, nil, { 'c', '1' } }", 2),
        (
            "{ { 'a', '1' }, { 'b', '1' }, false and { 'x', '' } or nil, { 'd', '1' } }",
            3,
        ),
        ("{ nil, { 'b', '1' } }", 1),
        ("{ [1] = { 'a', '1' }, [3] = { 'b', '2' } }", 2),
        ("{ [2] = { 'a', '1' } }", 1),
    ] {
        let error = headers_of(headers).expect_err(headers);
        let expected = format!("'headers' has a gap (nil) at position {position}");
        assert!(error.contains(&expected), "{headers}: {error}");
    }
    // Nothing is missing before a nil at the end.
    assert_eq!(
        headers_of("{ { 'a', '1' }, nil }").unwrap(),
        pairs(&[("a", "1")])
    );
}

#[test]
fn the_message_says_which_header_is_wrong() {
    for (headers, part) in [
        ("{ a = '1', ['X-B'] = true }", "the value of 'X-B'"),
        ("{ { 'a', '1' }, { 'b' } }", "entry 2"),
        ("{ { 'a', '1' }, 'b: 1' }", "entry 2"),
    ] {
        let error = headers_of(headers).expect_err(headers);
        let expected = format!("; {part} is something else");
        assert!(error.contains(&expected), "{headers}: {error}");
    }
}

#[test]
fn a_redis_request_is_read() {
    let generate = |table: &str| {
        let script = format!("function generate() return {table} end");
        let targets = ["127.0.0.1:6379".to_string()];
        let mut generator =
            LuaJitGenerator::<netanvil_types::RedisRequestSpec>::new(&script, &targets).unwrap();
        generator.generate(&context()).map_err(|e| e.to_string())
    };
    let spec =
        generate("{ command = 'SET', args = { 'k', 1 }, target = '127.0.0.1:6380' }").unwrap();
    assert_eq!(spec.command, "SET");
    assert_eq!(spec.args, ["k", "1"]);
    let error = generate("{ command = 'SET', args = { 'k', nil, 'v' } }").unwrap_err();
    assert!(
        error.contains("'args' has a gap (nil) at position 2"),
        "{error}"
    );
    let error = generate("{ command = 'GET', key = 'k' }").unwrap_err();
    assert!(error.contains("unknown field 'key'"), "{error}");
}
