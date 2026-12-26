//! The log: on stderr, and for a view, which covers the terminal meanwhile.

use std::io::{self, IsTerminal};
use std::sync::Arc;

use netanvil_proto::log::{Level, Log};
use netanvil_proto::watch::Role;
use tracing::field::{Field, Visit};
use tracing::{Event, Metadata, Subscriber};
use tracing_subscriber::fmt::format::{DefaultFields, FormatFields, Writer};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

use crate::stderr::{self, Stderr};

/// What is kept of the log, because somebody cannot see it on this terminal.
#[derive(Clone, Copy)]
pub struct Keep {
    pub lines: usize,
    pub by: Program,
}

/// What writes the log that is kept.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Program {
    /// One with a view. Whoever sits here sees the log.
    WithView,
    /// A leader daemon. Everybody who may look at its tests sees it.
    LeaderServer,
    /// An agent. The same people see it, through its leader.
    Agent,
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
        by: keep.by,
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
    by: Program,
}

impl<S: Subscriber> Layer<S> for Capture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        if is_left_out(event.metadata(), self.by) {
            return;
        }
        let mut text = String::new();
        let fields = DefaultFields::new();
        if fields.format_fields(Writer::new(&mut text), event).is_err() {
            return;
        }
        let mut about = AboutNode::default();
        event.record(&mut about);
        if let Some(node) = about.0 {
            // The fields come after the message, which may say anything.
            let field = format!(" node={node}");
            if let Some(at) = text.rfind(&field) {
                text.replace_range(at..at + field.len(), "");
            }
            text = format!("{node}: {text}");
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

/// The agent that a leader talks about. In the log on stderr, it is behind the text, where
/// a view may have no room for it.
#[derive(Default)]
struct AboutNode(Option<String>);

impl Visit for AboutNode {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "node" {
            self.0 = Some(format!("{value:?}"));
        }
    }
}

/// Lines that say again and again how a test is going: a view has all of that and more, and
/// they would push out what matters. And those about others who use this program, or about
/// their tests, which are nobody's business but that of whoever runs it.
fn is_left_out(about: &Metadata<'_>, by: Program) -> bool {
    let has = |name: &&str| about.fields().field(name).is_some();
    let is_told = by == Program::Agent && about.target().starts_with("netanvil_core::");
    let is_for_others = by != Program::WithView;
    about.target() == PROGRESS
        || WITH_EVERY_TICK.iter().any(has)
        || is_told && OF_THE_LEADER.iter().any(has)
        || is_for_others && ABOUT_OTHERS.iter().any(|m| about.target().starts_with(m))
}

/// Where such lines come from. The audit log is among them, and what an agent says about
/// all its leaders, and a leader about all its tests. But not who uses its agents: everybody
/// who may look at a test sees that in `GET /agents`.
const ABOUT_OTHERS: [&str; 6] = [
    "netanvil_serve::",
    "netanvil_agent::cluster",
    "netanvil_agent::server",
    "netanvil_distributed::leader_api",
    "netanvil_distributed::result_store",
    "netanvil_distributed::test_queue",
];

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
    fn kept(by: Program, says: impl FnOnce()) -> Vec<(Level, Option<Role>, String)> {
        let log = Arc::new(Log::new(100));
        let capture = Capture {
            log: log.clone(),
            by,
        };
        let lines = tracing_subscriber::registry().with(capture);
        tracing::subscriber::with_default(lines, says);
        let lines = log.after(0, usize::MAX).into_iter();
        lines.map(|l| (l.level, l.thread, l.text)).collect()
    }

    #[test]
    fn a_line_has_its_level_its_thread_and_its_fields() {
        let lines = kept(Program::WithView, || {
            let this = tracing::dispatcher::get_default(Clone::clone);
            let worker = std::thread::Builder::new().name("netanvil-io-3".into());
            let worker = worker.spawn(move || {
                tracing::dispatcher::with_default(&this, || {
                    tracing::warn!(dropped = 7, what = "a b", "cannot keep up")
                })
            });
            worker.unwrap().join().unwrap();
            tracing::debug!(error = %"no route", "trying again");
            // It is about that one, which the end of a long line cannot say.
            tracing::error!(node = %"lg-1", "does not have the test any more");
            tracing::warn!(node = %"lg-1", kind = "broken", "failed: node=lg-1 is");
        });
        let expected = "cannot keep up dropped=7 what=\"a b\"";
        let gone = "lg-1: does not have the test any more";
        let failed = "lg-1: failed: node=lg-1 is kind=\"broken\"";
        assert_eq!(
            lines,
            [
                (Level::Warn, Some(Role::Worker(3)), expected.into()),
                (Level::Debug, None, "trying again error=no route".into()),
                (Level::Error, None, gone.into()),
                (Level::Warn, None, failed.into())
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
        for by in [Program::WithView, Program::LeaderServer] {
            assert_eq!(kept(by, says), [held.clone(), started.clone()]);
        }
        assert_eq!(kept(Program::Agent, says), [started]);
    }

    /// Only whoever runs a service may read its audit log.
    #[test]
    fn nobody_elsewhere_sees_who_uses_a_service() {
        let says = || {
            tracing::info!(target: "netanvil_serve::audit", "audit: {{}}");
            tracing::warn!(target: "netanvil_serve::server", "cannot accept a connection");
            tracing::info!(target: "netanvil_agent::cluster", leader = "x", "preparing a test");
            tracing::info!(target: "netanvil_distributed::test_queue", test_id = "x", "ended");
            tracing::info!("test started");
        };
        assert_eq!(kept(Program::WithView, says).len(), 5);
        for by in [Program::LeaderServer, Program::Agent] {
            let lines = kept(by, says);
            assert_eq!(lines, [(Level::Info, None, "test started".into())]);
        }
        let audit = include_str!("../../netanvil-serve/src/audit.rs");
        assert_eq!(audit.matches("!(\"audit: {line}\")").count(), 2);
    }

    /// Also if somebody adds one.
    #[test]
    fn all_lines_about_others_are_known() {
        let mut found = Vec::new();
        for name in ["agent", "api", "distributed", "login"] {
            let sources = format!("{}/../netanvil-{name}/src", env!("CARGO_MANIFEST_DIR"));
            let mut left = vec![std::path::PathBuf::from(sources)];
            while let Some(file) = left.pop() {
                if file.is_dir() {
                    left.extend(std::fs::read_dir(file).unwrap().map(|f| f.unwrap().path()));
                    continue;
                }
                let code = std::fs::read_to_string(&file).unwrap();
                let module = file.file_stem().unwrap().to_string_lossy().into_owned();
                // A macro ends at the first semicolon.
                let lines = code.split("tracing::").skip(1);
                let mut lines = lines.filter_map(|line| line.split(';').next());
                let names = [
                    "leader = ",
                    "serial = ",
                    "client = ",
                    "test_id = ",
                    ".who()",
                ];
                if lines.any(|line| names.iter().any(|name| line.contains(name))) {
                    found.push(format!("netanvil_{name}::{module}"));
                }
            }
        }
        found.sort();
        let expected = [
            "netanvil_agent::cluster",
            "netanvil_agent::server",
            "netanvil_distributed::leader_api",
            "netanvil_distributed::test_queue",
        ];
        assert_eq!(found, expected);
        assert!(expected.iter().all(|module| ABOUT_OTHERS.contains(module)));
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
