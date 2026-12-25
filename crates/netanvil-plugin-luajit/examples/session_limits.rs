//! PROTOTYPE: do the limits of plugins hold inside of sessions?
use std::time::Instant;

use netanvil_plugin::spec::PluginSetup;
use netanvil_plugin_luajit::session::{LuaSessions, Next};
use netanvil_types::{HttpRequestSpec, PluginLimits};

const GOOD: &str = r#"
    local r = s:request{ method = "GET", url = "http://127.0.0.1:8080/a" }
    s:think(1)
    r = s:request{ method = "GET", url = "http://127.0.0.1:8080/b" }
"#;

fn main() {
    let bad = [
        ("endless loop", "while true do end"),
        ("endless loop that got compiled", "local x = 0 for i = 1, 1e300 do x = x + i % 7 end"),
        ("endless loop that catches errors", "while true do pcall(function() while true do end end) end"),
        ("endless loop in a coroutine of its own", "local c = coroutine.wrap(function() while true do end end) c()"),
        ("endless loop after a step", "s:request{ method = 'GET', url = 'http://127.0.0.1:8080/a' } while true do end"),
        ("endless string building", "local t = {} while true do t[#t + 1] = string.rep('x', 1000) .. #t end"),
        ("memory", "local t = {} for i = 1, 1e9 do t[i] = { i } end"),
        ("endless recursion", "local function f() return 1 + f() end f()"),
        ("error", "error('broken\\n\\27[31m')"),
        ("wrong yield", "coroutine.yield('nonsense')"),
        ("wrong request", "s:request{ method = 'GET', uri = 'x' }"),
        ("no request", "s:request()"),
    ];
    for (name, code) in bad {
        let script = format!(
            "function session(s) if s.id % 10 == 3 then {code} else {GOOD} end end"
        );
        let limits = PluginLimits {
            memory_mb: 64,
            call_timeout_ms: 200,
            ..Default::default()
        };
        let setup = PluginSetup::new(&["http://127.0.0.1:8080".to_string()], Default::default())
            .unwrap()
            .with_limits(limits);
        let mut sessions = LuaSessions::<HttpRequestSpec>::new(&script, setup).unwrap();
        let (mut done, mut failed, mut message, mut longest) = (0, 0, String::new(), 0.0f64);
        // Ten sessions at once, five times: one of ten breaks.
        for round in 0..5u64 {
            let mut alive: Vec<u32> = Vec::new();
            for slot in 0..10u32 {
                let start = Instant::now();
                match sessions.start(slot, round * 10 + slot as u64) {
                    Ok(_) => alive.push(slot),
                    Err(e) => {
                        failed += 1;
                        message = e.to_string();
                    }
                }
                longest = longest.max(start.elapsed().as_secs_f64());
            }
            while !alive.is_empty() {
                alive.retain(|slot| {
                    let start = Instant::now();
                    let next = sessions.respond_one(*slot, Some(200), Some("t"), None);
                    longest = longest.max(start.elapsed().as_secs_f64());
                    match next {
                        Ok(Next::Done(_)) => {
                            done += 1;
                            false
                        }
                        Ok(_) => true,
                        Err(e) => {
                            failed += 1;
                            message = e.to_string();
                            false
                        }
                    }
                });
            }
        }
        println!(
            "{name}: {done} of 45 good sessions finished, {failed} of 5 bad ones failed, longest call {:.0} ms\n    {:?}",
            longest * 1e3,
            message
        );
    }
}
