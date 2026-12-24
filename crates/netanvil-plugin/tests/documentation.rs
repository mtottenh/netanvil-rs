//! The Rhai plugins in the documentation load and run. Blocks that are only a
//! part of a script are marked as ```` ```rhai fragment ````.

use std::time::Instant;

use netanvil_plugin::RhaiGenerator;
use netanvil_types::{HttpRequestSpec, RequestContext, RequestGenerator};

const DOCUMENT: &str = include_str!("../../../docs/plugins.md");

#[test]
fn the_rhai_scripts_in_the_documentation_run() {
    let scripts: Vec<&str> = DOCUMENT
        .split("\n```rhai\n")
        .skip(1)
        .map(|rest| rest.split("\n```").next().unwrap())
        .collect();
    // A change of format must not let all scripts pass unseen.
    assert!(scripts.len() >= 2, "{}", scripts.len());
    for script in scripts {
        let targets = ["http://127.0.0.1:80".to_string()];
        let mut generator = RhaiGenerator::<HttpRequestSpec>::new(script, &targets)
            .unwrap_or_else(|e| panic!("{e}:\n{script}"));
        for request_id in 0..50 {
            let now = Instant::now();
            generator
                .generate(&RequestContext {
                    request_id,
                    intended_time: now,
                    actual_time: now,
                    sent_time: now,
                    dispatch_time: now,
                    core_id: 0,
                    is_sampled: false,
                    session_id: None,
                })
                .unwrap_or_else(|e| panic!("request {request_id}: {}:\n{script}", e.0));
        }
    }
}
