//! PROTOTYPE: what sessions as Lua coroutines cost.
//! usage: session_bench <sessions> <operations> <gc: auto|idle|off|gen> <states> <headers: 0|1>

use std::time::{Duration, Instant};

use netanvil_plugin::spec::PluginSetup;
#[cfg(feature = "luajit")]
use netanvil_plugin_luajit::session::{LuaSessions, Next};
#[cfg(not(feature = "luajit"))]
use netanvil_plugin_luajit::session::{LuaSessions, Next};
use netanvil_types::{HttpRequestSpec, PluginLimits};
use rand::{rngs::SmallRng, Rng, SeedableRng};

const SCRIPT: &str = r#"
local base = "http://127.0.0.1:8080"
function session(s)
    local r = s:request{ method = "POST", url = base .. "/login",
        body = "user=user" .. s.id .. "&password=secret" .. s.id }
    if r.status ~= 200 then return end
    local headers = { Authorization = "Bearer " .. r.headers["x-token"] }
    s:think(1.5)
    for page = 1, 5 do
        r = s:request{ method = "GET", url = base .. "/products?page=" .. page, headers = headers }
        if r.status ~= 200 then return end
        s:think(1.5)
    end
    s:request{ method = "POST", url = base .. "/cart", headers = headers, body = "product=17" }
end
"#;

#[derive(Clone, Copy, PartialEq)]
enum State {
    Idle,
    Waiting,
    /// For the response to a login.
    Login,
    Thinking,
}

fn rss_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmRSS")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

struct Bench {
    lua: Vec<LuaSessions<HttpRequestSpec>>,
    states: Vec<State>,
    next_id: u64,
    headers: Vec<(String, String)>,
    lazy: bool,
    /// Give the script the bodies.
    body: bool,
}

impl Bench {
    fn used(&self) -> usize {
        self.lua.iter().map(|s| s.lua().used_memory()).sum()
    }

    fn operate(&mut self, slot: usize) {
        let s = slot as u32;
        let count = self.lua.len();
        let sessions = &mut self.lua[slot % count];
        let next = match self.states[slot] {
            State::Idle => {
                self.next_id += 1;
                sessions.start(s, self.next_id)
            }
            State::Thinking => sessions.resume(s),
            State::Waiting if self.lazy => {
                let id = self.next_id;
                let token = format!("token-of-this-session-{id}-{slot}");
                sessions.respond_one(s, Some(200), Some(&token), self.body.then_some(&[b'x'; 100][..]))
            }
            State::Login => {
                let id = self.next_id;
                let token = format!("token-of-this-session-{id}-{slot}");
                let body = format!("{{\"token\":\"{token}\"}}");
                sessions.respond_one(s, Some(200), Some(&token), self.body.then_some(body.as_bytes()))
            }
            State::Waiting => {
                let id = self.next_id;
                self.headers[0].1 = format!("token-of-this-session-{id}-{slot}");
                sessions.respond(s, Some(200), Some(&self.headers), None)
            }
        };
        self.states[slot] = match next.unwrap() {
            Next::Request(spec, _) => {
                let login = self.lazy && spec.url.contains("/login");
                std::hint::black_box(spec);
                if login { State::Login } else { State::Waiting }
            }
            Next::Think(time) => {
                std::hint::black_box(time);
                State::Thinking
            }
            Next::Done(_) => State::Idle,
        };
    }
}

fn thread_cpu() -> u64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

#[cfg(feature = "luajit")]
fn set_jit(lua: &mlua::Lua, on: bool) {
    extern "C" {
        fn luaJIT_setmode(state: *mut mlua::ffi::lua_State, index: i32, mode: i32) -> i32;
    }
    unsafe {
        lua.exec_raw::<()>((), |state| {
            luaJIT_setmode(state, 0, if on { 0x100 } else { 0 });
        })
    }
    .unwrap();
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let count: usize = args[1].parse().unwrap();
    let operations: usize = args[2].parse().unwrap();
    let gc = args[3].as_str();
    let states: usize = args[4].parse().unwrap();
    let all_headers = args[5] == "1";
    let limits = PluginLimits {
        memory_mb: 2048,
        ..Default::default()
    };
    let setup = PluginSetup::new(&["http://127.0.0.1:8080".to_string()], Default::default())
        .unwrap()
        .with_limits(limits);
    let header = |k: &str, v: &str| (k.to_string(), v.to_string());
    let lazy = std::env::var_os("LAZY").is_some();
    let script = if lazy {
        SCRIPT.replace("s:think(", "s:later(")
    } else {
        SCRIPT.to_string()
    };
    // One of the scripts of the tests in `runs`.
    let script = match std::env::var("SCRIPT") {
        Ok(path) => std::fs::read_to_string(path)
            .unwrap()
            .replace("THINK_SECONDS", "3"),
        Err(_) => script,
    };
    let before = rss_kib();
    let mut bench = Bench {
        lazy,
        body: std::env::var_os("BODY").is_some(),
        lua: (0..states)
            .map(|_| LuaSessions::new(&script, setup.clone()).unwrap())
            .collect(),
        states: vec![State::Idle; count],
        next_id: 0,
        headers: vec![
            header("x-token", ""),
            header("content-type", "text/html; charset=utf-8"),
            header("content-length", "512"),
            header("date", "Thu, 24 Dec 2026 12:00:00 GMT"),
            header("server", "nginx"),
            header("cache-control", "no-store"),
        ],
    };
    #[cfg(feature = "luajit")]
    if std::env::var_os("NOJIT").is_some() {
        for s in &bench.lua {
            set_jit(s.lua(), false);
        }
    }
    #[cfg(not(feature = "luajit"))]
    if let Ok(size) = std::env::var("STEPSIZE") {
        for s in &bench.lua {
            s.lua().gc_inc(200, 100, size.parse().unwrap());
        }
    }
    if let Ok(pause) = std::env::var("PAUSE") {
        for s in &bench.lua {
            s.lua().gc_set_pause(pause.parse().unwrap());
        }
    }
    if let Ok(mul) = std::env::var("STEPMUL") {
        for s in &bench.lua {
            s.lua().gc_set_step_multiplier(mul.parse().unwrap());
        }
    }
    if !all_headers {
        bench.headers.truncate(1);
    }
    #[cfg(not(feature = "luajit"))]
    if gc == "gen" {
        for s in &bench.lua {
            s.lua().gc_gen(0, 0);
        }
    }
    let mut rng = SmallRng::seed_from_u64(1);
    let empty = bench.used();
    let rss = rss_kib();
    println!(
        "an empty state: {} KiB in Lua, {} KiB of the process",
        empty / states / 1024,
        (rss - before) as usize / states
    );

    // Bring every session to a random step.
    let started = Instant::now();
    for slot in 0..count {
        for _ in 0..rng.gen_range(1..14) {
            bench.operate(slot);
        }
    }
    let setup_time = started.elapsed();
    for s in &bench.lua {
        s.lua().gc_collect().unwrap();
        s.lua().gc_collect().unwrap();
    }
    let used = bench.used() - empty;
    println!(
        "{count} sessions: set up in {setup_time:?}; Lua memory {} bytes per session; RSS +{} MiB",
        used / count,
        (rss_kib() - rss) / 1024
    );
    let full = Instant::now();
    bench.lua[0].lua().gc_collect().unwrap();
    println!("one full collection of one state: {:?}", full.elapsed());

    if gc == "idle" || gc == "off" {
        for s in &bench.lua {
            s.lua().gc_stop();
        }
    }
    // Warm up without measuring.
    for _ in 0..operations / 5 {
        let slot = rng.gen_range(0..count);
        bench.operate(slot);
    }
    let mut times: Vec<u32> = vec![0; operations];
    times.clear();
    let mut steps: Vec<u32> = Vec::new();
    let order: Vec<u32> = (0..operations)
        .map(|_| rng.gen_range(0..count as u32))
        .collect();
    let mut most = 0;
    let mut slow: Vec<(u64, u64, usize, usize)> = Vec::new();
    let mut last_cpu = thread_cpu();
    let mut last_used = 0;
    let mut threshold = vec![0usize; states];
    let begin = Instant::now();
    for (i, slot) in order.iter().enumerate() {
        let start = Instant::now();
        bench.operate(*slot as usize);
        let took = start.elapsed().as_nanos() as u64;
        times.push(took as u32);
        if took > 1_000_000 {
            let used = bench.lua[*slot as usize % states].lua().used_memory();
            slow.push((took, thread_cpu() - last_cpu, i, used));
        }
        if i % 64 == 0 {
            last_cpu = thread_cpu();
        }
        if gc == "idle" {
            // As if there were a gap after every operation: one small step for
            // the state that has just been used, if it has garbage.
            let lua = bench.lua[*slot as usize % states].lua();
            if lua.used_memory() > threshold[*slot as usize % states] {
                let start = Instant::now();
                let done = lua.gc_step_kbytes(0).unwrap();
                lua.gc_stop();
                steps.push(start.elapsed().as_nanos() as u32);
                if done {
                    threshold[*slot as usize % states] = lua.used_memory() * 2;
                }
            }
        }
        if i % 1000 == 0 {
            most = most.max(bench.used());
        }
    }
    let total = begin.elapsed();
    let _ = &mut last_used;
    slow.sort_unstable_by(|a, b| b.cmp(a));
    for (took, cpu, i, used) in slow.iter().take(6) {
        println!(
            "  slow: {:.1} ms (CPU time since the last look at most {:.1} ms), operation {i}, state has {} KiB",
            *took as f64 / 1e6, *cpu as f64 / 1e6, used / 1024
        );
    }
    report("operation", &mut times, total);
    if !steps.is_empty() {
        report("gc step", &mut steps, total);
    }
    println!(
        "highest Lua memory {} bytes per session; RSS +{} MiB",
        (most - empty) / count,
        (rss_kib() - rss) / 1024
    );
}

fn report(what: &str, times: &mut [u32], total: Duration) {
    let n = times.len();
    let sum: u64 = times.iter().map(|t| *t as u64).sum();
    times.sort_unstable();
    let at = |p: f64| Duration::from_nanos(times[((n as f64 * p) as usize).min(n - 1)] as u64);
    let above = |ns: u32| times.iter().filter(|t| **t > ns).count();
    println!(
        "{what}: mean {} ns, p50 {:?}, p99 {:?}, p99.9 {:?}, p99.99 {:?}, max {:?}; >100us: {}, >1ms: {}, >5ms: {} of {n} in {total:?}",
        sum / n as u64, at(0.5), at(0.99), at(0.999), at(0.9999), at(1.0),
        above(100_000), above(1_000_000), above(5_000_000),
    );
}
