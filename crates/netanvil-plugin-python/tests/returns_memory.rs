//! Alone in its process, because it looks at the memory of that.

use std::time::Instant;

use netanvil_plugin_python::PythonGenerator;
use netanvil_types::{HttpRequestSpec, RequestContext, RequestGenerator};

/// The memory of this process in KiB.
fn memory() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"));
    let number = line.and_then(|l| l.split_whitespace().next());
    number.unwrap().parse().unwrap()
}

/// An agent runs one test after the other, each with new instances.
#[test]
fn instances_give_their_memory_back() {
    let script = include_str!("../../netanvil-plugin/examples/scripts/generator.py");
    let run_one = || {
        let targets = ["http://a/".to_string()];
        let mut generator = PythonGenerator::<HttpRequestSpec>::new(script, &targets).unwrap();
        let now = Instant::now();
        let context = RequestContext {
            request_id: 0,
            intended_time: now,
            actual_time: now,
            sent_time: now,
            dispatch_time: now,
            core_id: 0,
            is_sampled: false,
            session_id: None,
        };
        generator.generate(&context).unwrap();
    };
    for _ in 0..5 {
        run_one();
    }
    let before = memory();
    const COUNT: u64 = 40;
    for _ in 0..COUNT {
        run_one();
    }
    let each = memory().saturating_sub(before) / COUNT;
    // See `engine` for what older versions do.
    let most = if cfg!(Py_3_14) { 100 } else { 4 * 1024 };
    assert!(each < most, "{each} KiB each");
    println!("{each} KiB each");
}
