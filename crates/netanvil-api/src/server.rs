//! The control API of a single test.

use std::net::SocketAddr;

use netanvil_core::WorkerCommand;
use netanvil_proto::TestStatus;
use netanvil_serve::{Access, Permission, Port, Refused, Route, Routes, Service};

use crate::control::{self, Commands, Controls, Needed, Purpose, RunningTest};
use crate::state::SharedState;

/// Handle to a running control server. Drop to shut down.
pub struct ControlServerHandle {
    _thread: std::thread::JoinHandle<()>,
}

/// The only test of this process, from before its start to its end.
#[derive(Clone)]
struct ControlState(RunningTest);

impl Controls for ControlState {
    const NEEDED: Needed = Needed {
        look: Permission::ReadTests,
        signal: Permission::PushSignal,
        // The clients of the API do not have to be those who have started the test.
        change: Permission::ControlAnyTest,
    };

    fn test(&self, _purpose: Purpose) -> Result<RunningTest, Refused> {
        if self.0.shown.is_ending() || self.0.commands.is_disconnected() {
            return Err(control::is_ending());
        }
        Ok(self.0.clone())
    }

    fn shown(&self) -> SharedState {
        self.0.shown.clone()
    }

    fn status(&self) -> TestStatus {
        let mut status = self.0.shown.get_status();
        if status.state.is_empty() {
            // The server exists only while the test runs, or is about to. There
            // are no numbers until the first control interval is over.
            status.state = "running".into();
        }
        status
    }

    fn stop(&self) -> Result<bool, Refused> {
        let before = self.0.shown.ask_to_stop();
        // The first one has no effect if the test has just come to its end.
        self.0.send(match before {
            0 => WorkerCommand::Stop,
            _ => WorkerCommand::StopNow,
        })?;
        Ok(before < 2)
    }
}

/// What the test has to be given for the control API to work. Whoever runs the
/// test takes this apart and hands over every part.
#[must_use = "without all of this, requests are accepted that have no effect"]
pub struct TestSide {
    /// What clients want from the coordinator.
    pub commands: flume::Receiver<WorkerCommand>,
    /// To be called when the test sends no more requests.
    pub on_drain: Box<dyn FnOnce() + Send>,
    /// The signals that clients have pushed and that are still current.
    pub pushed_signals: Box<dyn FnMut() -> Vec<(String, f64)> + Send>,
}

/// HTTP control server for a running load test.
///
/// Runs on a background `std::thread` using a single-threaded tokio runtime
/// with axum. Communicates with the coordinator through [`TestSide`], and through
/// `SharedState` for reading live metrics.
pub struct ControlServer {
    service: Service,
    state: ControlState,
}

impl ControlServer {
    /// How many files a server has open without any client: the socket that it
    /// listens on, those of its runtime, and at times those of its certificates.
    pub const FILES: u64 = 5 + Service::CERTIFICATE_FILES;

    /// Listen on a port, or an address and a port, for clients that `access`
    /// lets in. See [`Service::bind`].
    ///
    /// Requests are answered once the server is spawned.
    pub fn new(
        bind_addr: &str,
        access: Access,
        shared_state: SharedState,
    ) -> std::io::Result<(Self, TestSide)> {
        let service = Service::bind(Port::Test, bind_addr, access)?;
        let (commands, received) = flume::unbounded();
        let (ending, signals) = (shared_state.clone(), shared_state.clone());
        let test = TestSide {
            commands: received,
            on_drain: Box::new(move || ending.set_ending()),
            pushed_signals: Box::new(move || signals.pushed_signals()),
        };
        let state = ControlState(RunningTest {
            shown: shared_state,
            commands: Commands::new(commands),
        });
        Ok((Self { service, state }, test))
    }

    /// The way in for clients in this process, whose connections are made in
    /// memory: for tests on a clock that they have paused. They are answered once
    /// the server is served on their runtime, see [`serve`](Self::serve).
    #[cfg(feature = "testing")]
    pub fn local(&mut self) -> netanvil_serve::Local {
        self.service.local()
    }

    /// See [`Service::set_audit`].
    #[cfg(feature = "testing")]
    pub fn set_audit(&mut self, audit: netanvil_serve::Audit) {
        self.service.set_audit(audit);
    }

    /// The address that the server listens on.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.service.local_addr()
    }

    /// Where the test gets its commands from, for others that control it as well.
    pub fn commands(&self) -> Commands {
        self.state.0.commands.clone()
    }

    /// Spawn the server on a background thread.
    pub fn spawn(self) -> ControlServerHandle {
        let thread = std::thread::Builder::new()
            .name("netanvil-api".into())
            .spawn(move || self.run())
            .expect("spawn API server thread");
        ControlServerHandle { _thread: thread }
    }

    /// Serve on the runtime of the caller. Only returns if it cannot start.
    /// [`spawn`](Self::spawn) does this on a thread and a runtime of its own,
    /// whose clock no test can pause.
    #[cfg(feature = "testing")]
    pub async fn serve(self) -> std::io::Result<()> {
        self.answer().await
    }

    fn run(self) {
        let _responsive = netanvil_core::priority::stay_responsive();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            // They work on large bodies, which can wait.
            .on_thread_start(netanvil_core::priority::be_ordinary)
            .build()
            .expect("tokio current_thread runtime for control API");

        rt.block_on(async move { self.answer().await.expect("control API serve") });
    }

    /// Answer requests on the runtime that this is called in.
    async fn answer(self) -> std::io::Result<()> {
        self.service.serve(routes().with_state(self.state)).await
    }
}

/// What the control API answers to.
pub fn route_list() -> Vec<Route> {
    routes().list()
}

fn routes() -> Routes<ControlState> {
    control::routes().docs(Permission::ReadTests, "NetAnvil: a running test")
}
