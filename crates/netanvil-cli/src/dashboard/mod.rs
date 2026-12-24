//! `--dashboard`: connects the view of a test with whatever runs the test.
//!
//! The view itself is in `netanvil-dashboard`. It has a thread of its own, which takes
//! what is new and passes on what somebody wants. A test never waits for it.

pub mod local;
pub mod remote;

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_dashboard::{is_gone, App, Command, CtrlC, Dashboard, Look, Setup, Source, PATIENCE};
use netanvil_proto::live::{About, Phase};
use netanvil_proto::log::{missing, Level, Line, Log};

use crate::stderr;

/// How many lines wait for the view, which has more itself.
pub const LINES: usize = 1_000;

/// The view, until this is dropped.
pub struct View {
    dashboard: Dashboard,
    is_open: IsOpen,
}

/// Until somebody leaves the view, also while it cannot be seen.
type IsOpen = Arc<AtomicBool>;

impl View {
    /// Show it. If that is not possible, the log says why, and the test runs all the
    /// same. `ends` are the signals that end this program as they do without the view.
    fn show(
        about: About,
        ctrl_c: CtrlC,
        ends: &[i32],
        is_open: IsOpen,
        source: impl Source,
    ) -> Option<Self> {
        let setup = Setup {
            about,
            look: Look::detect(),
            ctrl_c,
            ends: ends.into(),
            on_panic: Box::new(|text| tracing::error!("{text}")),
        };
        match Dashboard::start(setup, source) {
            Ok(dashboard) => Some(Self { dashboard, is_open }),
            Err(why) => {
                tracing::warn!("no dashboard, only the usual output: {why}");
                None
            }
        }
    }

    pub fn is_open(&self) -> bool {
        self.is_open.load(Relaxed)
    }

    /// The thread, for whoever knows which CPUs are free.
    fn thread_id(&self) -> i32 {
        self.dashboard.thread_id()
    }
}

/// What this program says while the view is there.
struct Output {
    log: Arc<Log>,
    /// Number of the latest line that the view has.
    last: u64,
    is_open: IsOpen,
    /// The test comes to its end, or was told to.
    is_ending: bool,
}

impl Output {
    fn new(log: Arc<Log>) -> Self {
        Self {
            // The terminal has everything until now.
            last: log.last(),
            log,
            is_open: Arc::new(AtomicBool::new(true)),
            is_ending: false,
        }
    }

    /// Somebody has told the test to do that.
    fn told(&mut self, command: Command) {
        self.is_ending |= matches!(command, Command::Stop | Command::StopNow);
    }

    /// Give the view what is new. Returns whether there was something.
    fn take_in(&mut self, app: &mut App) -> bool {
        let phase = app.latest().map(|latest| latest.phase);
        self.is_ending |= matches!(phase, Some(Phase::Draining | Phase::Finished));
        stderr::get().take_in();
        let lines = self.log.after(self.last, usize::MAX);
        let (now, missing) = (Instant::now(), missing(self.last, &lines));
        let Some(last) = lines.last() else {
            return false;
        };
        self.last = last.number;
        if missing > 0 {
            app.model
                .write(note(format!("({missing} lines are missing here)")), now);
        }
        for line in lines {
            app.model.write(line, now);
        }
        true
    }

    fn cover(&self) {
        stderr::get().cover();
    }

    fn uncover(&self) {
        // If the terminal has not even let the view go, it has had its time.
        stderr::get().uncover(match is_gone() {
            true => PATIENCE,
            false => Duration::ZERO,
        });
    }

    /// Somebody has left the view.
    fn left(&mut self) {
        self.is_open.store(false, Relaxed);
        match self.is_ending {
            true => tracing::info!("the view is closed, and the test comes to its end"),
            false => {
                tracing::info!("the test goes on without the view; Ctrl-C stops it, with a result")
            }
        }
    }
}

/// What the first interrupt does to the test, and what the second one does.
fn stop(times: u32) -> Command {
    match times {
        1 => {
            tracing::warn!(
                "interrupted: stopping the test and waiting for its last requests; to stop at \
                 once, interrupt this again"
            );
            Command::Stop
        }
        _ => {
            tracing::warn!("interrupted again: stopping the test at once, with a result");
            Command::StopNow
        }
    }
}

/// A line that the view adds.
fn note(text: String) -> Line {
    Line {
        number: 0,
        age_ms: 0,
        level: Level::Warn,
        node: None,
        thread: None,
        text,
    }
}
