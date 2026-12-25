//! PROTOTYPE: what the scripts of the sessions cost inside of Lua alone: all resumes come from a loop in Lua, with prepared
//! responses, and nobody reads the requests. usage: pure_lua <script> <sessions> <resumes>
use netanvil_plugin::spec::PluginSetup;
use netanvil_plugin_luajit::session::LuaSessions;
use netanvil_types::{HttpRequestSpec, PluginLimits};

const LOOP: &str = r#"
function pure(count, resumes)
    local Session = {}
    Session.__index = Session
    local yield, create, resume = coroutine.yield, coroutine.create, coroutine.resume
    function Session:request(spec) return yield(1, spec) end
    local pause = 0
    function Session:later(seconds) pause = pause + seconds end
    local function body(s) while true do session(s); s = yield(0) end end
    local threads, states, last = {}, {}, {}
    local page, seed, done = string.rep("x", 100), 1, 0
    for i = 1, count do threads[i] = create(body) end
    for n = 1, resumes do
        seed = (seed * 1103515245 + 12345) % 2147483648
        local i = seed % count + 1
        local ok, kind, spec
        if not states[i] then
            ok, kind, spec = resume(threads[i], setmetatable({ id = n }, Session))
        else
            local token = "token-of-this-session-" .. i
            local r = { status = 200, headers = { ["x-token"] = token }, body = last[i] and '{"token":"' .. token .. '"}' or page }
            ok, kind, spec = resume(threads[i], r)
        end
        if not ok then error(kind) end
        states[i] = kind == 1
        last[i] = kind == 1 and spec.body and spec.body:sub(1, 4) ~= "prod" and spec.body:sub(1, 1) ~= "{"
        if kind == 0 then done = done + 1 end
    end
    return done
end
"#;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let script = std::fs::read_to_string(&args[1]).unwrap().replace("THINK_SECONDS", "3");
    let limits = PluginLimits { memory_mb: 2048, ..Default::default() };
    let setup = PluginSetup::new(&["http://127.0.0.1:8080".to_string()], Default::default()).unwrap().with_limits(limits);
    let sessions = LuaSessions::<HttpRequestSpec>::new(&format!("{script}\n{LOOP}"), setup).unwrap();
    let lua = sessions.lua();
    let pure: mlua::Function = lua.globals().get("pure").unwrap();
    let (count, resumes): (u32, u32) = (args[2].parse().unwrap(), args[3].parse().unwrap());
    for _ in 0..3 {
        let begin = std::time::Instant::now();
        let done: u32 = pure.call((count, resumes)).unwrap();
        println!("{} ns per resume, {done} sessions done", begin.elapsed().as_nanos() as u64 / resumes as u64);
    }
}
