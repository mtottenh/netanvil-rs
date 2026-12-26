//! A test that sends nothing, for the control API to talk to in place of an
//! engine.
//!
//! It is given what the CLI gives a test, and keeps the times of a coordinator
//! on tokio's clock: a command is taken when it arrives, numbers are shown at
//! the end of each control interval and once more at a stop, and the API is told
//! when no more requests are sent. What it has sent follows from its rate and
//! the time alone. So on a paused clock, a test knows beforehand what the API
//! shows at any time, and it takes none.
//!
//! It reads no pushed signals and has no controller to ask.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use netanvil_api::{SharedState, TestSide};
use netanvil_core::{ProgressUpdate, WorkerCommand};
use netanvil_types::target::TargetChanges;
use netanvil_types::{Counts, HoldCommand, MetricsSummary, RateConfig, TestConfig};
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, timeout_at, Instant};

type Headers = Vec<(String, String)>;

/// A command as the test got it, in a form that can be compared.
#[derive(Debug, Clone, PartialEq)]
pub enum Received {
    /// Keep to this rate.
    Hold(f64),
    /// Go back to the rate of the test.
    Release,
    /// Send to these from now on.
    Targets(Vec<String>),
    /// Give every request these from now on.
    Headers(Headers),
    /// A question to the controller, or a change of it. Whoever sent it gets no
    /// answer.
    ForController,
    /// Send no more requests.
    Stop,
    /// Nor wait for the answers to those that were sent.
    StopNow,
}

impl Received {
    fn new(command: &WorkerCommand) -> Self {
        match command {
            WorkerCommand::Hold(HoldCommand::Hold(rps)) => Self::Hold(*rps),
            WorkerCommand::Hold(HoldCommand::Release) => Self::Release,
            WorkerCommand::UpdateTargets(targets) => Self::Targets(targets.names().to_vec()),
            WorkerCommand::UpdateMetadata(headers) => Self::Headers(headers.clone()),
            WorkerCommand::ControllerUpdate { .. }
            | WorkerCommand::ControllerInfo { .. }
            | WorkerCommand::ControllerInBrief { .. } => Self::ForController,
            WorkerCommand::Stop => Self::Stop,
            WorkerCommand::StopNow => Self::StopNow,
            WorkerCommand::EndLoad => unreachable!("only a leader ends the load of a test"),
        }
    }
}

/// How a test has ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Ended {
    /// How long after its start.
    pub after: Duration,
    /// How many requests it has sent.
    pub requests: u64,
    /// Every command that it got, with the time since its start.
    pub received: Vec<(Duration, Received)>,
}

/// A test that is running.
pub struct FakeTest {
    headers: Arc<Mutex<Headers>>,
    played: JoinHandle<Ended>,
}

impl FakeTest {
    /// Start a test at a constant rate, as the CLI does once it has prepared one
    /// that takes new targets. Has to be called in a tokio runtime.
    pub fn start(config: TestConfig, shown: SharedState, side: TestSide) -> Self {
        shown.set_test(&config);
        shown.set_target_changes(TargetChanges::Taken);
        let http = config.protocol.http().expect("a test over HTTP");
        let headers = Arc::new(Mutex::new(http.headers.clone()));
        let played = tokio::spawn(play(config, shown, side, headers.clone()));
        Self { headers, played }
    }

    /// The headers that its requests have now.
    pub fn headers(&self) -> Headers {
        self.headers.lock().unwrap().clone()
    }

    /// Wait for its end: the end of its duration, or a stop.
    pub async fn end(self) -> Ended {
        self.played.await.expect("the test does not panic")
    }
}

async fn play(
    config: TestConfig,
    shown: SharedState,
    side: TestSide,
    headers: Arc<Mutex<Headers>>,
) -> Ended {
    let TestSide {
        commands,
        on_drain,
        pushed_signals: _,
    } = side;
    let RateConfig::Static { rps } = config.rate else {
        panic!("the rate of this test is constant")
    };
    let start = Instant::now();
    let end = start + config.duration;
    let mut next_tick = start + config.control_interval;
    let mut commands = Some(commands);
    let mut received = Vec::new();
    let mut held = None;
    // The requests so far, and until when they are counted.
    let (mut sent, mut counted_until) = (0.0, start);
    // The same for the numbers that were shown last, and the rate between the
    // two times before.
    let (mut shown_sent, mut shown_at, mut current_rps) = (0.0, start, 0.0);
    let mut is_over = false;
    while !is_over {
        let wake_at = next_tick.min(end);
        let command = match &commands {
            // A command that is there comes before the time.
            Some(commands) => timeout_at(wake_at, commands.recv_async()).await.ok(),
            None => {
                sleep_until(wake_at).await;
                None
            }
        };
        let now = Instant::now();
        sent += held.unwrap_or(rps) * (now - counted_until).as_secs_f64();
        counted_until = now;
        match command {
            Some(Ok(command)) => {
                received.push((now - start, Received::new(&command)));
                match command {
                    WorkerCommand::Hold(HoldCommand::Hold(rps)) => held = Some(rps),
                    WorkerCommand::Hold(HoldCommand::Release) => held = None,
                    WorkerCommand::UpdateMetadata(new) => *headers.lock().unwrap() = new,
                    WorkerCommand::Stop | WorkerCommand::StopNow => is_over = true,
                    _ => {}
                }
                if !is_over {
                    continue;
                }
            }
            // Nobody is left who could send one.
            Some(Err(_)) => {
                commands = None;
                continue;
            }
            None => {
                is_over = now >= end;
                next_tick += config.control_interval;
            }
        }
        if now > shown_at {
            current_rps = (sent - shown_sent) / (now - shown_at).as_secs_f64();
        }
        (shown_sent, shown_at) = (sent, now);
        let elapsed = now - start;
        shown.update_from_progress(&ProgressUpdate {
            elapsed,
            measured: elapsed,
            remaining: config.duration.saturating_sub(elapsed),
            current_rps,
            target_rps: held.unwrap_or(rps),
            counts: Counts {
                requests: sent.round() as u64,
                ..Default::default()
            },
            // The rate that a status shows is that of the window.
            window: MetricsSummary {
                request_rate: current_rps,
                ..Default::default()
            },
            latencies: Default::default(),
            first_errors: Default::default(),
            backpressure_drops: 0,
            saturation: Default::default(),
            packets: Default::default(),
            controller_state: Vec::new(),
        });
    }
    on_drain();
    Ended {
        after: counted_until - start,
        requests: sent.round() as u64,
        received,
    }
}
