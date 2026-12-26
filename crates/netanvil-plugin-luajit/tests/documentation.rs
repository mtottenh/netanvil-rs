//! The Lua plugins in the documentation load and run. Blocks that are only a
//! part of a script are marked as ```` ```lua fragment ````.

use std::time::Instant;

use netanvil_plugin::spec::PluginSpec;
use netanvil_plugin_luajit::{config_from_lua, LuaJitGenerator};
use netanvil_types::{
    DnsRequestSpec, ExecutionResult, HttpRequestSpec, PluginLimits, RequestContext,
    RequestGenerator, TimingBreakdown,
};

const DOCUMENT: &str = include_str!("../../../docs/plugins.md");

/// The Lua blocks that are whole scripts, each with its line number. A block
/// may be indented, as in a list.
fn scripts() -> Vec<(usize, String)> {
    let mut scripts = Vec::new();
    let mut open: Option<(usize, usize, String)> = None;
    for (number, line) in DOCUMENT.lines().enumerate() {
        let text = line.trim_start();
        match &mut open {
            Some(_) if text.starts_with("```") => {
                let (start, _, script) = open.take().unwrap();
                scripts.push((start, script));
            }
            Some((_, indent, script)) => {
                script.push_str(line.get(*indent..).unwrap_or_default());
                script.push('\n');
            }
            None => {
                let words: Vec<_> = match text.strip_prefix("```") {
                    Some(info) => info.split_whitespace().collect(),
                    None => continue,
                };
                if words.first() == Some(&"lua") && words.get(1) != Some(&"fragment") {
                    open = Some((number + 1, line.len() - text.len(), String::new()));
                }
            }
        }
    }
    scripts
}

fn response(request_id: u64, headers: &[(&str, &str)]) -> ExecutionResult {
    let now = Instant::now();
    let owned = |(name, value): &(&str, &str)| (name.to_string(), value.to_string());
    ExecutionResult {
        request_id,
        intended_time: now,
        actual_time: now,
        sent_time: now,
        dispatch_time: now,
        timing: TimingBreakdown::default(),
        status: Some(200),
        bytes_sent: 1,
        bytes_received: 2,
        response_size: 2,
        error: None,
        response_headers: Some(headers.iter().map(owned).collect()),
        response_body: Some(b"ok"[..].into()),
    }
}

fn context(request_id: u64) -> RequestContext {
    let now = Instant::now();
    RequestContext {
        request_id,
        intended_time: now,
        actual_time: now,
        sent_time: now,
        dispatch_time: now,
        core_id: 0,
        is_sampled: false,
        session_id: None,
    }
}

/// Call the script for a while, with a response before each request.
fn run<S: PluginSpec>(script: &str, target: &str) -> Result<(), String>
where
    S::Config: Default,
{
    let mut generator =
        LuaJitGenerator::<S>::new(script, &[target.to_string()]).map_err(|e| e.to_string())?;
    for request_id in 0..50 {
        generator.on_response(&response(request_id, &[("x-session-token", "token")]));
        generator
            .generate(&context(request_id))
            .map_err(|e| format!("request {request_id}: {e}"))?;
    }
    Ok(())
}

#[test]
fn the_scripts_in_the_documentation_run() {
    let scripts = scripts();
    // A change of format must not let all scripts pass unseen.
    assert!(scripts.len() >= 5, "{}", scripts.len());
    for (line, script) in scripts {
        let result = if script.contains("function configure") {
            config_from_lua(&script, PluginLimits::default())
                .map(drop)
                .map_err(|e| e.to_string())
        } else if script.contains("query_name") {
            run::<DnsRequestSpec>(&script, "127.0.0.1:53")
        } else {
            run::<HttpRequestSpec>(&script, "http://127.0.0.1:80")
        };
        result.unwrap_or_else(|e| panic!("docs/plugins.md:{line}: {e}"));
    }
}

#[test]
fn the_script_that_keeps_cookies_sends_all_of_them() {
    let scripts = scripts();
    let mut scripts = scripts.iter().map(|(_, script)| script);
    let script = scripts.find(|s| s.contains("set-cookie")).unwrap();
    let targets = ["http://127.0.0.1:80".to_string()];
    let mut generator = LuaJitGenerator::<HttpRequestSpec>::new(script, &targets).unwrap();
    let headers = [
        ("set-cookie", "a=1; expires=Thu, 01 Jan 2026 00:00:00 GMT"),
        ("set-cookie", "b=2, 3"),
    ];
    generator.on_response(&response(0, &headers));
    let request = generator.generate(&context(1)).unwrap();
    // Lua has no order for them.
    let mut cookies: Vec<_> = request.headers[0].1.split("; ").collect();
    cookies.sort();
    assert_eq!(cookies, ["a=1", "b=2, 3"]);
}
