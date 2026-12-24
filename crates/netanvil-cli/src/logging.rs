//! The log: on stderr, and for a view, which covers the terminal meanwhile.

use std::io::{self, IsTerminal};
use std::sync::Arc;

use netanvil_proto::live::Role;
use netanvil_proto::log::{Level, Log};
use tracing::{Event, Metadata, Subscriber};
use tracing_subscriber::fmt::format::{DefaultFields, FormatFields, Writer};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

use crate::stderr::{self, Stderr};

/// What is kept of the log for somebody who does not see this terminal.
#[derive(Clone, Copy)]
pub struct Keep {
    pub lines: usize,
    /// This is an agent, which its leader tells its rate all the time.
    pub is_agent: bool,
}

/// To stderr, since stdout is for the result. If `keep` is given, the latest lines are
/// also kept in the returned log.
pub fn start(debug: bool, keep: Option<Keep>) -> Option<Arc<Log>> {
    let env_filter = match EnvFilter::try_from_default_env() {
        Ok(filter) => filter,
        Err(_) => EnvFilter::new(if debug { "debug" } else { "info" }),
    };
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    stderr::get().start_helper();
    let lines = tracing_subscriber::fmt::layer()
        .with_writer(ToStderr(stderr::get()))
        // It would panic if stderr cannot be written.
        .log_internal_errors(false)
        .with_ansi(io::stderr().is_terminal() && !no_color);
    let capture = keep.map(|keep| Capture {
        log: Arc::new(Log::new(keep.lines)),
        is_agent: keep.is_agent,
    });
    let log = capture.as_ref().map(|capture| capture.log.clone());
    tracing_subscriber::registry()
        .with(env_filter)
        .with(lines)
        .with(capture)
        .init();
    log
}

struct ToStderr(&'static Stderr);

struct Line {
    stderr: &'static Stderr,
    is_important: bool,
}

impl<'a> MakeWriter<'a> for ToStderr {
    type Writer = Line;

    fn make_writer(&'a self) -> Line {
        Line {
            stderr: self.0,
            is_important: false,
        }
    }

    fn make_writer_for(&'a self, about: &Metadata<'_>) -> Line {
        Line {
            stderr: self.0,
            is_important: *about.level() <= tracing::Level::WARN,
        }
    }
}

impl io::Write for Line {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        self.stderr.say(self.is_important, line);
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes every line to a [`Log`], too, with the thread of a test that it comes from.
struct Capture {
    log: Arc<Log>,
    is_agent: bool,
}

impl<S: Subscriber> Layer<S> for Capture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        if is_about_progress(event.metadata(), self.is_agent) {
            return;
        }
        let mut text = String::new();
        let fields = DefaultFields::new();
        if fields.format_fields(Writer::new(&mut text), event).is_err() {
            return;
        }
        let level = match *event.metadata().level() {
            tracing::Level::ERROR => Level::Error,
            tracing::Level::WARN => Level::Warn,
            tracing::Level::INFO => Level::Info,
            tracing::Level::DEBUG => Level::Debug,
            tracing::Level::TRACE => Level::Trace,
        };
        let thread = std::thread::current();
        let role = thread.name().and_then(Role::of_thread);
        self.log.write(level, role, text);
    }
}

/// Lines that say again and again how a test is going. A view has all of that and more,
/// and they would push out what matters.
fn is_about_progress(about: &Metadata<'_>, is_agent: bool) -> bool {
    let has = |name: &&str| about.fields().field(name).is_some();
    let is_told = is_agent && about.target().starts_with("netanvil_core::");
    about.target() == PROGRESS
        || WITH_EVERY_TICK.iter().any(has)
        || is_told && OF_THE_LEADER.iter().any(has)
}

/// Names that only such lines have: those of the coordinator, about external signals,
/// and of a leader about its controller.
const WITH_EVERY_TICK: [&str; 3] = ["tick_requests", "signals", "latency_p99_ms"];
/// The rate, in what an agent says about it. The leader sets that all the time.
const OF_THE_LEADER: [&str; 2] = ["rps", "new_rps"];

/// The module that writes the progress to the log if there is no terminal.
const PROGRESS: &str = concat!(env!("CARGO_CRATE_NAME"), "::output");

#[cfg(test)]
mod tests {
    use super::*;

    /// What a program with this log keeps of what it says.
    fn kept(is_agent: bool, says: impl FnOnce()) -> Vec<(Level, Option<Role>, String)> {
        let log = Arc::new(Log::new(100));
        let capture = Capture {
            log: log.clone(),
            is_agent,
        };
        let lines = tracing_subscriber::registry().with(capture);
        tracing::subscriber::with_default(lines, says);
        let lines = log.after(0, usize::MAX).into_iter();
        lines.map(|l| (l.level, l.thread, l.text)).collect()
    }

    #[test]
    fn a_line_has_its_level_its_thread_and_its_fields() {
        let lines = kept(false, || {
            let this = tracing::dispatcher::get_default(Clone::clone);
            let worker = std::thread::Builder::new().name("netanvil-io-3".into());
            let worker = worker.spawn(move || {
                tracing::dispatcher::with_default(&this, || {
                    tracing::warn!(dropped = 7, what = "a b", "cannot keep up")
                })
            });
            worker.unwrap().join().unwrap();
            tracing::debug!(error = %"no route", "trying again");
        });
        let expected = "cannot keep up dropped=7 what=\"a b\"";
        assert_eq!(
            lines,
            [
                (Level::Warn, Some(Role::Worker(3)), expected.into()),
                (Level::Debug, None, "trying again error=no route".into())
            ]
        );
    }

    #[test]
    fn progress_is_not_among_them() {
        let says = || {
            tracing::info!(target: PROGRESS, "  [3.0s] 100 RPS target");
            tracing::info!(tick_requests = 300, "coordinator tick");
            tracing::info!(signals = "[]", "external signals for rate controller");
            tracing::info!(latency_p99_ms = 1.0, "leader rate adjustment");
            tracing::info!(target: "netanvil_core::control_loop", rps = 5.0, "held");
            tracing::info!("test started");
        };
        let started = (Level::Info, None, "test started".to_string());
        // Whoever holds the rate of a test wants to see that, but that of an agent is
        // held by its leader.
        let held = (Level::Info, None, "held rps=5.0".to_string());
        assert_eq!(kept(false, says), [held, started.clone()]);
        assert_eq!(kept(true, says), [started]);
    }

    /// The names are those of the real ones.
    #[test]
    fn lines_about_progress_are_what_they_were() {
        assert_eq!(PROGRESS, crate::output::MODULE);
        let output = include_str!("output.rs");
        assert_eq!(output.matches("tracing::").count(), 1);
        let core = include_str!("../../netanvil-core/src/coordinator.rs");
        let control = include_str!("../../netanvil-core/src/control_loop.rs");
        let leader = include_str!("../../netanvil-distributed/src/coordinator.rs");
        for (code, line) in [
            (core, "tick_requests = "),
            (core, "new_rps = rps, \"rate changed\""),
            (control, "signals = ?"),
            (control, "rps, \"rate hold engaged\""),
            (leader, "signals = ?"),
            (leader, "latency_p99_ms = "),
        ] {
            assert!(code.contains(line), "{line}");
        }
    }
}
