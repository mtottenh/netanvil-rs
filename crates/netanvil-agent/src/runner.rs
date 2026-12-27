//! What runs a test of this node.
//!
//! The agent decides whether there is a test, whose it is and how it has ended.
//! Preparing it and generating its load is the work of a [`TestRunner`], which
//! gets a [`Job`] for each test and tells the agent through it what happens.
//! [`OnItsThread`] does that with `netanvil-runner`, as the CLI does. Tests of
//! the agent's protocol put something in its place that needs no target and no
//! time.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::thread::JoinHandle;
use std::time::Duration;

use netanvil_api::SharedState;
use netanvil_core::{SendPermit, TestResult, WorkerCommand};
use netanvil_proto::cluster::TestPhase;
use netanvil_runner::{Hooks, Machine, PreparedTest};
use netanvil_serve::Measurement;
use netanvil_types::target::TargetChanges;
use netanvil_types::{Artifacts, NetAnvilError, Placement, PlannedLoad, TestConfig};

use crate::details::Insight;
use crate::lifecycle::Agent;
use crate::progress::Progress;

/// How long metrics stay visible after a test, for the last scrapes.
pub const METRICS_LINGER: Duration = Duration::from_secs(5);

/// Prepares and runs the tests of an agent, one at a time.
pub trait TestRunner: Send + Sync + 'static {
    /// Start to prepare the test of `job` and return at once. Whatever becomes of
    /// the test is told through `job.node`, in this order: [`NodeSide::hooks`],
    /// [`NodeSide::begin`] when it is prepared, [`NodeSide::finish`] when it has
    /// ended or failed, and [`Shown::forget`] [`METRICS_LINGER`] later.
    ///
    /// An error means that nothing was started, and the test has failed.
    fn start(&self, job: Job) -> std::io::Result<Started>;
}

/// What [`TestRunner::start`] has started.
pub struct Started {
    /// The thread that prepares and runs the test, if it has one of its own. A
    /// test that is ended while it is being prepared is not waited for, so the
    /// agent has to know whether its thread is still there.
    pub thread: Option<JoinHandle<()>>,
}

/// A test that an agent has accepted.
pub struct Job {
    /// As it was sent, but with the number of cores of this node, and with the
    /// files that it may write.
    pub config: TestConfig,
    /// What the rate will be, as far as whoever sent the test knows.
    pub load: PlannedLoad,
    /// Where the test reports to.
    pub node: NodeSide,
}

/// The agent's end of a test: what connects the two, and where the test tells
/// what has become of it.
pub struct NodeSide {
    agent: Agent,
    number: u64,
    shared_state: SharedState,
    progress: Progress,
    connections: Option<Connections>,
    artifacts: Artifacts,
    error: flume::Sender<NetAnvilError>,
}

/// What the agent holds the other ends of.
pub(crate) struct Connections {
    pub commands: flume::Receiver<WorkerCommand>,
    pub ready: flume::Sender<()>,
    pub permit: Option<SendPermit>,
    pub gate: Option<flume::Receiver<Placement>>,
    /// Is told about the threads and the workers of the test, for those who ask
    /// the agent about them.
    pub insight: Insight,
}

impl NodeSide {
    pub(crate) fn new(
        agent: Agent,
        number: u64,
        shared_state: SharedState,
        progress: Progress,
        connections: Connections,
        artifacts: Artifacts,
        error: flume::Sender<NetAnvilError>,
    ) -> Self {
        Self {
            agent,
            number,
            shared_state,
            progress,
            connections: Some(connections),
            artifacts,
            error,
        }
    }

    /// The machine of the agent, on which the test has to be prepared.
    pub fn machine(&self) -> &Machine {
        self.agent.machine()
    }

    /// The connections between the agent and the running test: commands, the
    /// start, how long and how much it may send, and what the agent shows of its
    /// progress, its threads and its workers. They are not `Send`, so this is for
    /// the thread that runs the test.
    ///
    /// They exist once: a second call returns hooks that connect nothing.
    pub fn hooks(&mut self) -> Hooks {
        let Some(connections) = self.connections.take() else {
            return Hooks::new();
        };
        let (recorder, signals) = (Rc::new(self.progress.recorder()), self.shared_state.clone());
        let insight = connections.insight;
        let onlooker = insight.onlooker(recorder.clone());
        let (reports, updates) = (onlooker.clone(), self.shared_state.clone());
        let (draining, number) = (self.agent.clone(), self.number);
        let mut hooks = Hooks::new()
            .on_layout(move |layout| insight.set_layout(layout))
            .on_window(move |window, measured| recorder.on_window(window, measured))
            .watch_workers(onlooker)
            .on_progress(move |update| {
                updates.update_from_progress(update);
                reports.on_progress(update);
            })
            .on_drain(move || {
                if let Some(test) = draining.lock().unfinished(number) {
                    test.phase = TestPhase::Draining;
                }
            })
            .commands(connections.commands)
            .pushed_signals(move || signals.pushed_signals())
            .ready(connections.ready);
        if let Some(permit) = connections.permit {
            hooks = hooks.send_permit(permit);
        }
        if let Some(gate) = connections.gate {
            hooks = hooks.start_gate(gate);
        }
        hooks
    }

    /// The test is prepared: which changes of its targets it can take, and which
    /// limits of this machine matter for it. False if the agent has ended the
    /// test in the meantime. Then it must not run, and there is nothing to
    /// [`finish`](Self::finish).
    pub fn begin(&self, target_changes: TargetChanges, warnings: &[String]) -> bool {
        match self.agent.lock().unfinished(self.number) {
            Some(test) => {
                self.shared_state.set_target_changes(target_changes);
                test.begins(warnings);
                true
            }
            None => false,
        }
    }

    /// The test has ended with this result, or could not be prepared or run.
    /// `None` if the agent has ended the test while it was being prepared: then
    /// nobody waits for anything else.
    pub fn finish(self, result: netanvil_types::Result<TestResult>) -> Option<Shown> {
        let Self {
            agent,
            number,
            shared_state,
            artifacts,
            error,
            ..
        } = self;
        if let Ok(result) = &result {
            shared_state.complete(result);
        }
        // Before anybody knows that they can try again.
        drop(artifacts);
        let recorded = agent.record_outcome(number, result, &error);
        recorded.then_some(Shown {
            shared_state,
            _error: error,
        })
    }
}

/// The metrics of a test that has ended, which the agent still shows.
pub struct Shown {
    shared_state: SharedState,
    /// Whoever waited for the start of the test has heard of its end by now.
    _error: flume::Sender<NetAnvilError>,
}

impl Shown {
    /// The metrics have been visible for long enough. They are gone at once if
    /// the next test starts earlier.
    pub fn forget(self) {
        self.shared_state.reset_metrics();
    }
}

/// Runs each test with `netanvil-runner` on a thread of its own, which is what
/// an agent does unless a test of the agent itself says otherwise.
pub struct OnItsThread;

impl TestRunner for OnItsThread {
    fn start(&self, job: Job) -> std::io::Result<Started> {
        let run = move || {
            let Job {
                config,
                load,
                mut node,
            } = job;
            // Loading a plugin can take long. The engine sees to the test itself.
            netanvil_core::priority::be_ordinary();
            let hooks = node.hooks();
            let begin_run =
                |ready: &PreparedTest| node.begin(ready.target_changes(), ready.warnings());
            let result = run_unless_abandoned(node.machine(), config, load, hooks, begin_run);
            let Some(result) = result else { return };
            let Some(shown) = node.finish(result) else {
                return;
            };
            std::thread::sleep(METRICS_LINGER);
            shown.forget();
        };
        let thread = std::thread::Builder::new()
            .name("netanvil-agent-test".into())
            .spawn(run)?;
        Ok(Started {
            thread: Some(thread),
        })
    }
}

/// Prepare and run a test. `begin_run` is asked in between; `None` means that it said no.
///
/// A panic becomes an error: an agent has to survive whatever a configuration
/// provokes and be ready for the next test.
fn run_unless_abandoned(
    machine: &Machine,
    config: TestConfig,
    load: PlannedLoad,
    hooks: Hooks,
    begin_run: impl FnOnce(&PreparedTest) -> bool,
) -> Option<netanvil_types::Result<TestResult>> {
    let run = || match netanvil_runner::prepare_on(machine, config, load) {
        Err(e) => Some(Err(e)),
        Ok(test) => begin_run(&test).then(|| {
            let _measurement = Measurement::begin();
            test.run(hooks)
        }),
    };
    // Unwind safety: the closure and its hooks share the node and the live
    // metrics with the server. Both are behind mutexes that are only held to
    // copy values in and out. Everything else is dropped by unwinding.
    catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|panic| Some(Err(panicked(panic))))
}

/// What a test that panicked has failed with. `panic` is what `catch_unwind` or
/// the handle of a thread or task returns for it.
pub fn panicked(panic: Box<dyn std::any::Any + Send>) -> NetAnvilError {
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("unknown reason");
    NetAnvilError::Other(format!("the test panicked: {message}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_becomes_an_error() {
        let config = TestConfig {
            targets: vec!["http://127.0.0.1:9".into()],
            ..Default::default()
        };
        let run = |begin_run: fn(&PreparedTest) -> bool| {
            let hooks = Hooks::new();
            let load = config.planned_load();
            run_unless_abandoned(&Machine::this(), config.clone(), load, hooks, begin_run)
        };
        let error = run(|_| panic!("boom {}", 1)).unwrap().unwrap_err();
        assert!(error.to_string().contains("boom 1"), "{error}");

        assert!(run(|_| false).is_none());
    }

    /// Memory that a leader makes it use is given back later: that would delay requests.
    #[test]
    fn a_test_is_a_measurement() {
        // Other tests of this process can have one of their own at any time.
        let wait_for_none = || {
            let begun = std::time::Instant::now();
            while Measurement::is_there() {
                assert!(begun.elapsed().as_secs() < 30, "one does not end");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        let config = TestConfig {
            targets: vec!["http://127.0.0.1:9".into()],
            duration: std::time::Duration::from_millis(100),
            cores: 1,
            ..Default::default()
        };
        let load = config.planned_load();
        let (sender, seen) = std::sync::mpsc::channel();
        let hooks = Hooks::new().on_drain(move || {
            sender.send(Measurement::is_there()).unwrap();
        });
        let begin_run = |_: &PreparedTest| {
            wait_for_none();
            true
        };
        run_unless_abandoned(&Machine::this(), config, load, hooks, begin_run);
        assert_eq!(seen.recv(), Ok(true));
        wait_for_none();
    }
}
