//! How many files the engine needs before the first connection. Tests are refused
//! if there are fewer.
//!
//! In a binary of its own because it counts the open files of the process.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use netanvil_runner::{run, Hooks};
use netanvil_types::{RateConfig, TestConfig};

fn open_files() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

#[test]
fn each_worker_needs_two_files() {
    let during = |workers| {
        let last = Rc::new(Cell::new(0));
        let seen = last.clone();
        let config = TestConfig {
            targets: vec!["http://127.0.0.1:1/".into()],
            duration: Duration::from_millis(500),
            rate: RateConfig::Static { rps: 0.0 },
            num_cores: workers,
            control_interval: Duration::from_millis(100),
            ..Default::default()
        };
        run(
            config,
            Hooks::new().on_progress(move |_| seen.set(open_files())),
        )
        .unwrap();
        last.get()
    };
    let one = during(1);
    assert!(one > 0);
    assert_eq!(during(5) - one, 4 * 2);
}
