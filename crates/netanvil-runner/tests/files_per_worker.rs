//! How many files the engine needs before the first connection. Tests are refused
//! if there are fewer.
//!
//! In a binary of its own because it counts the open files of the process.

use std::time::Duration;

use netanvil_runner::{run, Hooks};
use netanvil_types::{Placement, RateConfig, TestConfig};

fn open_files() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

#[test]
fn each_worker_needs_at_most_four_files() {
    // While all workers are ready and none has been told to start or to stop.
    let ready_with = |workers, spin| {
        let (ready_tx, ready) = flume::bounded(1);
        let (gate, gate_rx) = flume::bounded(1);
        let counting = std::thread::spawn(move || {
            ready.recv().unwrap();
            let open = open_files();
            gate.send(Placement::alone(workers)).unwrap();
            open
        });
        let config = TestConfig {
            targets: vec!["http://127.0.0.1:1/".into()],
            duration: Duration::from_millis(100),
            rate: RateConfig::Static { rps: 0.0 },
            num_cores: workers,
            spin,
            ..Default::default()
        };
        run(config, Hooks::new().ready(ready_tx).start_gate(gate_rx)).unwrap();
        counting.join().unwrap()
    };
    let one = ready_with(1, false);
    assert_eq!(ready_with(5, false) - one, 4 * 3);
    // One more for those that may spin, which depends on the machine.
    let extra = ready_with(5, true) - one - 4 * 3;
    assert!(extra <= 5, "{extra}");
}
