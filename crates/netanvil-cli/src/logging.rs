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

/// To stderr, since stdout is for the result. If `keep` is given, the latest lines are
/// also kept in the returned log.
pub fn start(debug: bool, keep: Option<usize>) -> Option<Arc<Log>> {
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
    let log = keep.map(|lines| Arc::new(Log::new(lines)));
    tracing_subscriber::registry()
        .with(env_filter)
        .with(lines)
        .with(log.clone().map(Capture))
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
struct Capture(Arc<Log>);

impl<S: Subscriber> Layer<S> for Capture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        if is_about_progress(event.metadata()) {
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
        self.0.write(level, role, text);
    }
}

/// Lines that say with every tick how a test is going. A view has all of that and more,
/// and they would push out what matters.
fn is_about_progress(about: &Metadata<'_>) -> bool {
    about.target() == PROGRESS || about.fields().field("tick_requests").is_some()
}

/// The module that writes the progress to the log if there is no terminal.
const PROGRESS: &str = concat!(env!("CARGO_CRATE_NAME"), "::output");

#[cfg(test)]
mod tests {
    use super::*;

    /// What a program with this log keeps of what it says.
    fn kept(says: impl FnOnce()) -> Vec<(Level, Option<Role>, String)> {
        let log = Arc::new(Log::new(100));
        let lines = tracing_subscriber::registry().with(Capture(log.clone()));
        tracing::subscriber::with_default(lines, says);
        let lines = log.after(0, usize::MAX).into_iter();
        lines.map(|l| (l.level, l.thread, l.text)).collect()
    }

    #[test]
    fn a_line_has_its_level_its_thread_and_its_fields() {
        let lines = kept(|| {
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
        let lines = kept(|| {
            tracing::info!(target: PROGRESS, "  [3.0s] 100 RPS target");
            tracing::info!(tick_requests = 300, "coordinator tick");
            tracing::info!("test started");
        });
        assert_eq!(lines, [(Level::Info, None, "test started".into())]);
        // The names are those of the real ones.
        let (output, tick) = (
            include_str!("output.rs"),
            include_str!("../../netanvil-core/src/coordinator.rs"),
        );
        assert_eq!(output.matches("tracing::").count(), 1);
        assert!(tick.contains("tick_requests = "));
        assert_eq!(PROGRESS, crate::output::MODULE);
    }
}
