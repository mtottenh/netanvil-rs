//! Load test engine: worker, coordinator, schedulers, rate controllers.

// What time it is and every wait come from netanvil-clock, so that tests can put
// the threads of this crate on a simulated clock. clippy.toml lists the calls.
#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

mod breaks;
pub mod command;
pub mod control_loop;
pub mod controller;
pub mod coordinator;
pub mod engine;
pub mod handle;
pub mod in_flight;
pub mod io_worker;
pub mod isolation;
mod leftover;
pub mod limits;
#[cfg(target_os = "linux")]
mod open_files;
pub mod placement;
mod poller;
pub mod priority;
pub mod progress;
mod request_tasks;
mod responses;
pub mod result;
mod saturation;
pub mod scheduler;
pub mod signal;
mod spin;
mod threads;
pub mod timer_thread;
mod verdict;
mod workers;

/// A closure that produces `(signal_name, value)` pairs when polled.
pub type SignalSourceFn = Box<dyn FnMut() -> Vec<(String, f64)>>;

/// A closure invoked each coordinator tick with live progress.
pub type ProgressCallback = Box<dyn FnMut(&coordinator::ProgressUpdate)>;

/// Callback invoked each coordinator tick with what was measured since the last
/// one, and since the end of the warmup.
pub type WindowCallback = Box<dyn FnMut(&AggregateMetrics, &AggregateMetrics)>;

/// A factory closure that creates a [`netanvil_types::RequestGenerator`] per core
pub type GenericGeneratorFactory<S> =
    Box<dyn Fn(usize) -> Box<dyn netanvil_types::RequestGenerator<Spec = S>> + Send + Sync>;

/// A factory closure that creates an [`netanvil_types::EventRecorder`] per core.
pub type EventRecorderFactory =
    Box<dyn Fn(usize) -> Box<dyn netanvil_types::EventRecorder> + Send + Sync>;

/// A factory closure that creates a [`netanvil_types::RequestTransformer`] per core
pub type GenericTransformerFactory<S> =
    Box<dyn Fn(usize) -> Box<dyn netanvil_types::RequestTransformer<Spec = S>> + Send + Sync>;

pub use breaks::Breaks;
pub use command::{ScheduledRequest, TimerCommand, WorkerCommand, WorkerControl};
pub use control_loop::ControlLoop;
pub use controller::builder::{build_rate_controller, ControlTiming};
pub use controller::clock::{self, Clock, SystemClock, TestClock};
pub use controller::trace::{JsonlTraceRecorder, TraceFile, TraceRecorder};
pub use controller::{Arbiter, StaticRateController, StepRateController};
pub use coordinator::{Coordinator, ProgressUpdate};
pub use engine::{
    GenericTestBuilder, KeepEventRecords, LayoutCallback, OpenEventRecorders, TestOptions,
};
pub use handle::{IoWorkerHandle, ThreadEvent, ThreadExit};
pub use io_worker::{io_worker_loop, IoWorkerConfig};
pub use leftover::{leftover_threads, THREAD_EXIT_TIMEOUT};
pub use limits::Limits;
pub use netanvil_metrics::{AggregateMetrics, HealthCounters, LatencyHistograms, WorkerWindow};
pub use result::TestResult;
pub use saturation::is_late;
pub use scheduler::{ConstantRateScheduler, PoissonScheduler};
pub use timer_thread::{SendPermit, TimerThreadHandle, WorkerLink};
pub use workers::{Stretch, WorkersObserver, WorkersUpdate};
