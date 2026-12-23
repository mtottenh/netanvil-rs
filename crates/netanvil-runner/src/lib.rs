//! The one place that turns a [`TestConfig`] into a running load test.
//!
//! The CLI and the agent both go through this crate, so a configuration means
//! the same thing wherever it runs.
//!
//! Starting a test has two steps. [`prepare`] does everything that can fail
//! because of the configuration: validation, name resolution, loading the
//! plugin, reading certificates and creating the event log directory.
//! [`PreparedTest::run`] then generates load. A configuration problem is
//! therefore reported before the test counts as started.
//!
//! ```no_run
//! use netanvil_runner::{run, Hooks};
//! use netanvil_types::TestConfig;
//!
//! let config = TestConfig {
//!     targets: vec!["http://localhost:8080".into()],
//!     ..Default::default()
//! };
//! let result = run(config, Hooks::default())?;
//! println!("{} requests", result.total_requests);
//! # Ok::<(), netanvil_types::NetAnvilError>(())
//! ```

mod plugin;
mod prepare;

use netanvil_core::{EventRecorderFactory, ProgressUpdate, TestResult, WorkerCommand};
use netanvil_types::{Result, TestConfig};

#[cfg(feature = "v8")]
pub use plugin::allow_js_plugins;
pub use plugin::compile_lua_plugins;
pub use prepare::{prepare, PreparedTest};

/// Optional connections between a running test and its caller.
///
/// All of these run on, or are read from, the thread that called
/// [`PreparedTest::run`].
#[derive(Default)]
pub struct Hooks {
    on_progress: Option<netanvil_core::ProgressCallback>,
    commands: Option<flume::Receiver<WorkerCommand>>,
    pushed_signals: Option<netanvil_core::SignalSourceFn>,
    ready: Option<flume::Sender<()>>,
    event_recorder: Option<EventRecorderFactory>,
}

impl Hooks {
    pub fn new() -> Self {
        Self::default()
    }

    /// Called on every coordinator tick with live progress.
    pub fn on_progress(mut self, callback: impl FnMut(&ProgressUpdate) + 'static) -> Self {
        self.on_progress = Some(Box::new(callback));
        self
    }

    /// Commands that change the running test (rate, targets, stop, ...).
    pub fn commands(mut self, rx: flume::Receiver<WorkerCommand>) -> Self {
        self.commands = Some(rx);
        self
    }

    /// Polled on every tick for signals pushed by an external system.
    pub fn pushed_signals(mut self, source: impl FnMut() -> Vec<(String, f64)> + 'static) -> Self {
        self.pushed_signals = Some(Box::new(source));
        self
    }

    /// Sent to once the coordinator accepts commands. Dropped without a
    /// message when the test cannot start.
    pub fn ready(mut self, tx: flume::Sender<()>) -> Self {
        self.ready = Some(tx);
        self
    }

    /// Record every request with a custom recorder, one per core. Replaces
    /// the Arrow recorder that `TestConfig::event_log` would create.
    pub fn event_recorder(mut self, factory: EventRecorderFactory) -> Self {
        self.event_recorder = Some(factory);
        self
    }
}

/// Prepare and run a test, blocking until it completes.
pub fn run(config: TestConfig, hooks: Hooks) -> Result<TestResult> {
    prepare(config)?.run(hooks)
}
