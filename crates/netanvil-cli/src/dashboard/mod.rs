//! `--dashboard` and `watch`: connect the view of a test with whatever runs the test.
//!
//! The view itself is in `netanvil-dashboard`. It has a thread of its own, which takes
//! what is new and passes on what somebody wants. A test never waits for it.

pub mod local;
pub mod remote;

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::error::{ContextKind, ErrorKind};
use netanvil_dashboard::model::Model;
use netanvil_dashboard::{is_gone, App, Command, CtrlC, Dashboard, Look, Setup, Source, PATIENCE};
use netanvil_proto::log::{missing, Level, Line, Log};
use netanvil_proto::watch::{About, Phase};

use crate::commands::signals::is_ignored;
use crate::stderr;

/// How many lines wait for the view, which has more itself.
pub const LINES: usize = 1_000;

/// Signals that end whoever runs a test at once, with and without the view. The others are
/// for [`Interrupts`](crate::commands::signals::Interrupts).
const ENDS: [i32; 2] = [libc::SIGHUP, libc::SIGQUIT];

/// What to say if a command does not have this option, but somebody wants it.
pub fn about_option(error: &clap::Error) -> Option<String> {
    let name = error.get(ContextKind::InvalidArg);
    let is_it = name.is_some_and(|name| name.to_string() == "--dashboard");
    (is_it && error.kind() == ErrorKind::UnknownArgument).then(|| {
        "--dashboard belongs to whoever starts a test, with 'netanvil-cli test' or 'netanvil-cli \
         leader'. To see a test of a leader-server, and what its agents do: netanvil-cli watch \
         --leader HOST:PORT"
            .into()
    })
}

/// The view, until this is dropped.
pub struct View {
    dashboard: Dashboard,
    is_open: IsOpen,
}

/// Until somebody leaves the view, also while it cannot be seen.
type IsOpen = Arc<AtomicBool>;

impl View {
    /// Show it. The error says why that is not possible. `ends` are the signals that end
    /// this program as they do without the view.
    fn show(
        about: About,
        ctrl_c: CtrlC,
        ends: &[i32],
        is_open: IsOpen,
        source: impl Source,
    ) -> Result<Self, String> {
        let setup = Setup {
            about,
            look: Look::detect(),
            ctrl_c,
            ends: ends.into(),
            on_panic: Box::new(|text| tracing::error!("{text}")),
        };
        Dashboard::start(setup, source).map(|dashboard| Self { dashboard, is_open })
    }

    pub fn is_open(&self) -> bool {
        self.is_open.load(Relaxed)
    }

    /// The thread, for whoever knows which CPUs are free.
    fn thread_id(&self) -> i32 {
        self.dashboard.thread_id()
    }
}

/// The test runs all the same if there is no view.
fn without_view(why: &str) {
    tracing::warn!("no dashboard, only the usual output: {why}");
}

/// What this program says while the view is there.
struct Output {
    log: Arc<Log>,
    /// The leader is another program.
    only_watches: bool,
    /// Number of the latest line that the view has.
    last: u64,
    is_open: IsOpen,
    /// The test comes to its end, or was told to.
    is_ending: bool,
}

impl Output {
    fn new(log: Arc<Log>) -> Self {
        Self {
            // With what was said before. It is on the screen that the view covers, and can be
            // the reason for what the view shows, such as too few open files.
            last: 0,
            log,
            only_watches: false,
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
        let write = match self.only_watches {
            true => Model::write_of_watch,
            false => Model::write,
        };
        if missing > 0 {
            let text = format!("({missing} lines are missing here)");
            write(&mut app.model, note(text), now);
        }
        for line in lines {
            write(&mut app.model, line, now);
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
        if self.is_ending {
            return tracing::info!("the view is closed, and the test comes to its end");
        }
        // For example, a script has started it with `&`.
        let stop = match is_ignored(libc::SIGINT) {
            true => format!(
                "it ignores Ctrl-C, but 'kill {}' stops it",
                std::process::id()
            ),
            false => "Ctrl-C stops it".into(),
        };
        tracing::info!("the test goes on without the view; {stop}, with a result");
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
