//! The one place that turns a [`TestConfig`] into a running load test.
//!
//! The CLI and the agent both go through this crate, so a configuration means
//! the same thing wherever it runs.
//!
//! Starting a test has two steps. [`prepare`] does everything that can fail
//! because of the configuration: validation, name resolution, loading the
//! plugin, reading certificates, creating the event log directory, and checking
//! whether this machine has enough ports, files and CPU time.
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

mod machine;
mod plugin;
mod preflight;
mod prepare;
mod servers;
mod watch;

#[cfg(not(any(feature = "luajit", feature = "lua54")))]
compile_error!("one of the features `luajit` and `lua54` is needed");

use netanvil_core::placement::CoreLayout;
use netanvil_core::{
    AggregateMetrics, EventRecorderFactory, ProgressUpdate, SendPermit, TestResult, WorkerCommand,
    WorkersObserver,
};
pub use netanvil_net::{raise_descriptor_limit, MAX_SOCKETS};
use netanvil_types::{Placement, Result, TestConfig};

pub use machine::{is_out_of_files, Machine};
pub use plugin::allow_js_plugins;
pub use prepare::{prepare, prepare_on, PreparedTest};

/// Optional connections between a running test and its caller.
///
/// All of these run on, or are read from, the thread that called
/// [`PreparedTest::run`].
#[derive(Default)]
pub struct Hooks {
    on_progress: Option<netanvil_core::ProgressCallback>,
    commands: Option<flume::Receiver<WorkerCommand>>,
    keep_in_flight_limit: bool,
    pushed_signals: Option<netanvil_core::SignalSourceFn>,
    ready: Option<flume::Sender<()>>,
    start_gate: Option<flume::Receiver<Placement>>,
    send_permit: Option<SendPermit>,
    on_window: Option<netanvil_core::WindowCallback>,
    on_drain: Vec<Box<dyn FnOnce()>>,
    on_layout: Option<netanvil_core::LayoutCallback>,
    workers_observer: Option<Box<dyn WorkersObserver>>,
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

    /// The commands only end the test, or are for somebody who looks at it. That is no
    /// reason to raise the automatic limit of requests in flight, which would change
    /// slow tests. A rate that is held above the highest of the configuration can then
    /// reach the limit.
    pub fn keep_in_flight_limit(mut self) -> Self {
        self.keep_in_flight_limit = true;
        self
    }

    /// Polled on every tick for signals pushed by an external system.
    pub fn pushed_signals(mut self, source: impl FnMut() -> Vec<(String, f64)> + 'static) -> Self {
        self.pushed_signals = Some(Box::new(source));
        self
    }

    /// Sent to once every I/O worker has built its generator. Dropped without a
    /// message when the test cannot start.
    pub fn ready(mut self, tx: flume::Sender<()>) -> Self {
        self.ready = Some(tx);
        self
    }

    /// Generate no load before a message arrives here, however long that takes.
    /// Closing the channel cancels the test.
    pub fn start_gate(mut self, rx: flume::Receiver<Placement>) -> Self {
        self.start_gate = Some(rx);
        self
    }

    /// Send no more requests than this allows, and none after it has expired.
    /// That alone does not end the test.
    pub fn send_permit(mut self, permit: SendPermit) -> Self {
        self.send_permit = Some(permit);
        self
    }

    /// Called on every coordinator tick, before `on_progress`, with everything
    /// measured since the last tick, and since the end of the warmup.
    pub fn on_window(
        mut self,
        callback: impl FnMut(&AggregateMetrics, &AggregateMetrics) + 'static,
    ) -> Self {
        self.on_window = Some(Box::new(callback));
        self
    }

    /// Called when no more requests are sent and the wait for outstanding ones
    /// begins. There can be several.
    pub fn on_drain(mut self, callback: impl FnOnce() + 'static) -> Self {
        self.on_drain.push(Box::new(callback));
        self
    }

    /// Called before the threads of the test are started, with the CPUs that they
    /// are going to get.
    pub fn on_layout(mut self, callback: impl FnOnce(&CoreLayout) + 'static) -> Self {
        self.on_layout = Some(Box::new(callback));
        self
    }

    /// Told on every coordinator tick what each worker did, between `on_window` and
    /// `on_progress`.
    pub fn watch_workers(mut self, observer: impl WorkersObserver + 'static) -> Self {
        self.workers_observer = Some(Box::new(observer));
        self
    }

    /// Record every request with a custom recorder, one per core. Replaces
    /// the Arrow recorder that `TestConfig::event_log` would create.
    pub fn event_recorder(mut self, factory: EventRecorderFactory) -> Self {
        self.event_recorder = Some(factory);
        self
    }

    /// What was connected, for something that stands in for a running test and
    /// has to serve the same connections, as the stand-in of a test does.
    pub fn into_parts(self) -> HookParts {
        // All of them by name, so that a new hook cannot be forgotten here.
        let Hooks {
            on_progress,
            commands,
            keep_in_flight_limit,
            pushed_signals,
            ready,
            start_gate,
            send_permit,
            on_window,
            on_drain,
            on_layout,
            workers_observer,
            event_recorder,
        } = self;
        HookParts {
            on_progress,
            commands,
            keep_in_flight_limit,
            pushed_signals,
            ready,
            start_gate,
            send_permit,
            on_window,
            on_drain,
            on_layout,
            workers_observer,
            event_recorder,
        }
    }
}

/// The connections of [`Hooks`], each as the method of the same name took it.
/// `None` for one that was not made.
pub struct HookParts {
    /// See [`Hooks::on_progress`].
    pub on_progress: Option<netanvil_core::ProgressCallback>,
    /// See [`Hooks::commands`].
    pub commands: Option<flume::Receiver<WorkerCommand>>,
    /// See [`Hooks::keep_in_flight_limit`].
    pub keep_in_flight_limit: bool,
    /// See [`Hooks::pushed_signals`].
    pub pushed_signals: Option<netanvil_core::SignalSourceFn>,
    /// See [`Hooks::ready`].
    pub ready: Option<flume::Sender<()>>,
    /// See [`Hooks::start_gate`].
    pub start_gate: Option<flume::Receiver<Placement>>,
    /// See [`Hooks::send_permit`].
    pub send_permit: Option<SendPermit>,
    /// See [`Hooks::on_window`].
    pub on_window: Option<netanvil_core::WindowCallback>,
    /// See [`Hooks::on_drain`]: every one, in the order in which they were connected.
    pub on_drain: Vec<Box<dyn FnOnce()>>,
    /// See [`Hooks::on_layout`].
    pub on_layout: Option<netanvil_core::LayoutCallback>,
    /// See [`Hooks::watch_workers`].
    pub workers_observer: Option<Box<dyn WorkersObserver>>,
    /// See [`Hooks::event_recorder`].
    pub event_recorder: Option<EventRecorderFactory>,
}

/// Prepare and run a test, blocking until it completes.
pub fn run(config: TestConfig, hooks: Hooks) -> Result<TestResult> {
    prepare(config)?.run(hooks)
}
