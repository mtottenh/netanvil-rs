//! Records what the rate controllers of the tests decide, to see what a change of
//! a rule does. `decisions.py` in this directory switches it on and compares two
//! recordings.
//!
//! Tests get their controllers from [`build_rate_controller`] of this module. If
//! `NETANVIL_RECORD_DECISIONS` names a directory, each of them writes a file there,
//! `<package>.<test binary>__<test>__<n>.log`, with one line for each call:
//!
//! ```text
//! c <configuration> <timing>
//! u <rate> <binding constraint> <number of cuts> <hash of the visible state>
//! p <held rate>
//! r <rate at the end of the hold>
//! t <rate of a schedule from now on>
//! a <action> <parameters> -> <answer>, <rate> <hash of the visible state>
//! w <warnings at the end>
//! ```
//!
//! The simulated targets have no clock and no randomness of their own. So the first
//! line that differs is the first decision that differs, and all that follows may be
//! a consequence of it.

use std::cell::Cell;
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_core::{Clock, ControlTiming};
use netanvil_types::{
    ControllerInfo, ControllerMetric, MetricsSummary, RateConfig, RateController, RateDecision,
};
use serde_json::Value;

/// Like the function of the same name in `netanvil_core`, which tests of rate control
/// should not call themselves: their controllers would be missing in a recording.
pub fn build_rate_controller(
    config: &RateConfig,
    timing: &ControlTiming,
    start: Instant,
    clock: Arc<dyn Clock>,
    trace_file: Option<&str>,
) -> netanvil_types::Result<Box<dyn RateController>> {
    let controller =
        netanvil_core::build_rate_controller(config, timing, start, clock, trace_file)?;
    let dir = std::env::var_os("NETANVIL_RECORD_DECISIONS");
    Ok(match dir {
        Some(dir) => record_to(Path::new(&dir), controller, config, timing),
        None => controller,
    })
}

/// `controller`, which was built from `config` and `timing`, with a file in `dir`.
pub fn record_to(
    dir: &Path,
    controller: Box<dyn RateController>,
    config: &RateConfig,
    timing: &ControlTiming,
) -> Box<dyn RateController> {
    let mut out = BufWriter::new(new_file(dir));
    let config = serde_json::to_string(config).unwrap();
    writeln!(out, "c {config} {timing:?}").unwrap();
    Box::new(Recorder { controller, out })
}

/// The file of the next controller of the test on this thread.
fn new_file(dir: &Path) -> File {
    thread_local!(static BUILT: Cell<u32> = const { Cell::new(0) });
    let n = BUILT.replace(BUILT.get() + 1);
    let binary = std::env::current_exe().unwrap();
    let binary = binary.file_stem().unwrap().to_str().unwrap();
    // Cargo appends a hash.
    let binary = binary.rsplit_once('-').map_or(binary, |(name, _)| name);
    let thread = std::thread::current();
    let test = thread.name().filter(|name| *name != "main");
    let test = test.expect("each test has a thread of its own, unless there is --test-threads=1");
    let (package, test) = (env!("CARGO_PKG_NAME"), test.replace("::", "."));
    let path = dir.join(format!("{package}.{binary}__{test}__{n:04}.log"));
    // Not on top of another recording.
    File::create_new(&path).unwrap_or_else(|e| panic!("cannot record to {}: {e}", path.display()))
}

struct Recorder {
    controller: Box<dyn RateController>,
    out: BufWriter<File>,
}

impl Recorder {
    fn state(&self) -> String {
        let mut hasher = DefaultHasher::new();
        for metric in self.controller.controller_state() {
            metric.name.hash(&mut hasher);
            metric.value.to_bits().hash(&mut hasher);
        }
        let params = self.controller.controller_info().params;
        params.to_string().hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    }

    fn cuts(&self) -> f64 {
        let state = self.controller.controller_state();
        let mut metrics = state.iter();
        let found = metrics.find(|m| m.name == "netanvil_arbiter_backoffs_total");
        found.map_or(0.0, |m| m.value)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let written = writeln!(self.out, "w {:?}", self.controller.warnings())
            .and_then(|()| self.out.flush());
        // A failed test drops it as well.
        if !std::thread::panicking() {
            written.unwrap();
        }
    }
}

/// Each method has to be here, also those with a default, or a test would behave
/// differently while it is recorded.
impl RateController for Recorder {
    fn update(&mut self, summary: &MetricsSummary) -> RateDecision {
        let decision = self.controller.update(summary);
        let binding = self.controller.last_binding().unwrap_or("-");
        let (rate, cuts, state) = (decision.target_rps, self.cuts(), self.state());
        writeln!(self.out, "u {rate:?} {binding} {cuts} {state}").unwrap();
        decision
    }

    fn current_rate(&self) -> f64 {
        self.controller.current_rate()
    }

    fn until_next_change(&self) -> Option<Duration> {
        self.controller.until_next_change()
    }

    fn take_change(&mut self) -> Option<f64> {
        let rate = self.controller.take_change();
        if let Some(rate) = rate {
            writeln!(self.out, "t {rate:?}").unwrap();
        }
        rate
    }

    fn pause(&mut self, rps: f64) {
        writeln!(self.out, "p {rps:?}").unwrap();
        self.controller.pause(rps);
    }

    fn resume_from(&mut self, rps: f64) {
        self.controller.resume_from(rps);
        writeln!(self.out, "r {:?}", self.controller.current_rate()).unwrap();
    }

    fn controller_state(&self) -> Vec<ControllerMetric> {
        self.controller.controller_state()
    }

    fn controller_info(&self) -> ControllerInfo {
        self.controller.controller_info()
    }

    fn controller_info_in_brief(&self) -> ControllerInfo {
        self.controller.controller_info_in_brief()
    }

    fn finish(&mut self) -> Result<(), String> {
        self.controller.finish()
    }

    fn warnings(&self) -> Vec<String> {
        self.controller.warnings()
    }

    fn last_binding(&self) -> Option<&str> {
        self.controller.last_binding()
    }

    fn apply_update(&mut self, action: &str, params: &Value) -> Result<Value, String> {
        let answer = self.controller.apply_update(action, params);
        let (rate, state) = (self.controller.current_rate(), self.state());
        writeln!(
            self.out,
            "a {action} {params} -> {answer:?}, {rate:?} {state}"
        )
        .unwrap();
        answer
    }
}
