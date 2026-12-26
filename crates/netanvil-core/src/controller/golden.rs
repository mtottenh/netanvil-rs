//! SCRATCH, not for main: records every decision of an adaptive controller, so
//! that two builds can be compared tick by tick over all closed-loop tests.
//!
//! Active only when `GOLDEN_DIR` is set. Each controller that a test builds gets
//! a file `<test binary>__<test thread>__<n>.log` with one line per call:
//!
//! ```text
//! u <tick> <rate> <binding> <backoffs> <hash of the visible state>
//! p <rps> | r <rps> | a <action> <params> -> <answer>
//! w <warnings at the end>
//! ```
//!
//! The simulations are deterministic, so equal outputs up to a tick mean equal
//! inputs for the next. The first line that differs is the first decision that
//! differs.

use std::cell::Cell;
use std::collections::hash_map::DefaultHasher;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{BufWriter, Write};
use std::time::Duration;

use netanvil_types::{
    ControllerInfo, ControllerMetric, MetricsSummary, RateController, RateDecision,
};

thread_local! {
    static SEQUENCE: Cell<u32> = const { Cell::new(0) };
}

pub struct Golden {
    inner: Box<dyn RateController>,
    out: BufWriter<File>,
    tick: u32,
}

/// Wrap `inner` if recording is switched on.
pub fn wrap(inner: Box<dyn RateController>) -> Box<dyn RateController> {
    let Some(dir) = std::env::var_os("GOLDEN_DIR") else {
        return inner;
    };
    let exe = std::env::current_exe().ok();
    let exe = exe
        .as_ref()
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");
    // Without the hash that cargo appends.
    let binary = exe.rsplit_once('-').map_or(exe, |(name, _)| name);
    let thread = std::thread::current();
    let test = thread.name().unwrap_or("unnamed").replace("::", ".");
    let n = SEQUENCE.with(|s| s.replace(s.get() + 1));
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("golden dir");
    let path = dir.join(format!("{binary}__{test}__{n:04}.log"));
    let out = BufWriter::new(File::create(path).expect("golden file"));
    Box::new(Golden {
        inner,
        out,
        tick: 0,
    })
}

impl Golden {
    fn state_hash(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        for metric in self.inner.controller_state() {
            metric.name.hash(&mut hasher);
            metric.value.to_bits().hash(&mut hasher);
        }
        self.inner.controller_info().params.to_string().hash(&mut hasher);
        hasher.finish()
    }

    fn backoffs(&self) -> f64 {
        let state = self.inner.controller_state();
        let found = state
            .iter()
            .find(|m| m.name == "netanvil_arbiter_backoffs_total");
        found.map_or(0.0, |m| m.value)
    }
}

impl Drop for Golden {
    fn drop(&mut self) {
        let _ = writeln!(self.out, "w {:?}", self.inner.warnings());
        let _ = self.out.flush();
    }
}

impl RateController for Golden {
    fn update(&mut self, summary: &MetricsSummary) -> RateDecision {
        let decision = self.inner.update(summary);
        self.tick += 1;
        let _ = writeln!(
            self.out,
            "u {} {:?} {} {} {:016x}",
            self.tick,
            decision.target_rps,
            self.inner.last_binding().unwrap_or("-"),
            self.backoffs(),
            self.state_hash(),
        );
        decision
    }

    fn current_rate(&self) -> f64 {
        self.inner.current_rate()
    }

    fn until_next_change(&self) -> Option<Duration> {
        self.inner.until_next_change()
    }

    fn take_change(&mut self) -> Option<f64> {
        self.inner.take_change()
    }

    fn pause(&mut self, rps: f64) {
        let _ = writeln!(self.out, "p {rps:?}");
        self.inner.pause(rps)
    }

    fn resume_from(&mut self, rps: f64) {
        let _ = writeln!(self.out, "r {rps:?}");
        self.inner.resume_from(rps)
    }

    fn controller_state(&self) -> Vec<ControllerMetric> {
        self.inner.controller_state()
    }

    fn controller_info(&self) -> ControllerInfo {
        self.inner.controller_info()
    }

    fn finish(&mut self) -> Result<(), String> {
        self.inner.finish()
    }

    fn warnings(&self) -> Vec<String> {
        self.inner.warnings()
    }

    fn last_binding(&self) -> Option<&str> {
        self.inner.last_binding()
    }

    fn apply_update(
        &mut self,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let answer = self.inner.apply_update(action, params);
        let _ = writeln!(
            self.out,
            "a {action} {params} -> {answer:?} rate {:?} {:016x}",
            self.inner.current_rate(),
            self.state_hash()
        );
        answer
    }
}
