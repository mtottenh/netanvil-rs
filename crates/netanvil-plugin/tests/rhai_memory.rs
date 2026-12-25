//! The most memory that a Rhai script can use. In a process of its own, because
//! it measures the memory of the process.

mod common;

use std::time::Duration;

use std::time::Instant;

use netanvil_plugin::{PluginSetup, RhaiGenerator};
use netanvil_types::{HttpRequestSpec, PluginLimits, RequestContext, RequestGenerator};

const LIMITS: PluginLimits = PluginLimits {
    load_timeout: Duration::from_millis(60_000),
    call_timeout: Duration::from_millis(10_000),
    memory_mb: 16,
};

/// A line of `/proc/self/status`, in bytes.
fn memory(name: &str) -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find_map(|l| l.strip_prefix(name)).unwrap();
    let kilobytes = line.trim_end_matches("kB").trim_matches([':', ' ', '\t']);
    kilobytes.parse::<usize>().unwrap() * 1024
}

#[test]
fn the_limit_holds_for_the_whole_process() {
    common::cap_memory();
    let before = memory("VmRSS");
    let fill: String = (0..60)
        .map(|i| format!("let v{i} = \"{i}\"; v{i}.pad(250000, \"a\");"))
        .collect();
    let variables = format!(
        "fn fill(level) {{ {fill} if level > 0 {{ fill(level - 1); }} }}
        fn generate(ctx) {{ fill(13); #{{ url: \"done\" }} }}"
    );
    let arguments = format!(
        "fn generate(ctx) {{
            let s = \"a\"; s.pad(250000, \"a\");
            f({})
        }}",
        "s + 1, ".repeat(20_000)
    );
    for script in [variables, arguments] {
        let targets = ["http://target/".to_string()];
        let setup = PluginSetup::new(&targets, ()).unwrap().with_limits(LIMITS);
        let mut generator = RhaiGenerator::<HttpRequestSpec>::with_setup(&script, setup).unwrap();
        let now = Instant::now();
        let result = generator.generate(&RequestContext {
            request_id: 0,
            intended_time: now,
            actual_time: now,
            sent_time: now,
            dispatch_time: now,
            core_id: 0,
            is_sampled: false,
            session_id: None,
        });
        let error = result.unwrap_err().0;
        assert!(error.contains("not enough memory"), "{error}");
        let grown = memory("VmHWM") - before;
        assert!(grown < 3 * LIMITS.memory_bytes(), "{grown} bytes");
    }
}
