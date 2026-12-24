//! The control API of a single test.

use std::net::SocketAddr;

use netanvil_core::WorkerCommand;
use netanvil_proto::TestStatus;
use netanvil_serve::{Access, Refused, Route, Routes, Service};
use utoipa::OpenApi;
use utoipa_scalar::Scalar;

use crate::control::{self, ControlApiDoc, Controls, Purpose, RunningTest};
use crate::state::SharedState;

/// Handle to a running control server. Drop to shut down.
pub struct ControlServerHandle {
    _thread: std::thread::JoinHandle<()>,
}

/// The only test of this process, from before its start to its end.
#[derive(Clone)]
struct ControlState(RunningTest);

impl Controls for ControlState {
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

    fn stop(&self) -> Result<(), Refused> {
        // The first one has no effect if the test has just come to its end.
        self.0.send(match self.0.shown.ask_to_stop() {
            true => WorkerCommand::Stop,
            false => WorkerCommand::StopNow,
        })
    }
}

/// HTTP control server for a running load test.
///
/// Runs on a background `std::thread` using a single-threaded tokio runtime
/// with axum. Communicates with the coordinator via:
/// - `flume::Sender<WorkerCommand>` for injecting commands
/// - `SharedState` (Arc<Mutex>) for reading live metrics. Whoever runs the test
///   has to say when it sends no more requests, see [`SharedState::set_ending`].
pub struct ControlServer {
    service: Service,
    shared_state: SharedState,
    command_tx: flume::Sender<WorkerCommand>,
}

impl ControlServer {
    /// Listen on a port, or an address and a port, for clients that `access`
    /// lets in. See [`Access::listen`].
    ///
    /// Requests are answered once the server is spawned.
    pub fn new(
        bind_addr: &str,
        access: Access,
        shared_state: SharedState,
        command_tx: flume::Sender<WorkerCommand>,
    ) -> std::io::Result<Self> {
        Ok(Self {
            service: Service::bind(bind_addr, access)?,
            shared_state,
            command_tx,
        })
    }

    /// The address that the server listens on.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.service.local_addr()
    }

    /// Spawn the server on a background thread.
    pub fn spawn(self) -> ControlServerHandle {
        let thread = std::thread::Builder::new()
            .name("netanvil-api".into())
            .spawn(move || self.run())
            .expect("spawn API server thread");
        ControlServerHandle { _thread: thread }
    }

    fn run(self) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio current_thread runtime for control API");

        rt.block_on(async move {
            let state = ControlState(RunningTest {
                shown: self.shared_state,
                commands: self.command_tx,
            });

            let served = self.service.serve(routes().with_state(state)).await;
            served.expect("control API serve");
        });
    }
}

/// What the control API answers to.
pub fn route_list() -> Vec<Route> {
    routes().list().to_vec()
}

fn routes() -> Routes<ControlState> {
    let docs = Scalar::new(ControlApiDoc::openapi()).to_html();
    control::routes().page("/docs", docs)
}
