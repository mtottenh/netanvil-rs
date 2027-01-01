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

use crate::log_limits::{shortened, Limited};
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
    /// A leader daemon. Everybody who may look at its tests sees what is about them.
    LeaderServer,
    /// An agent. The same people see the same of it, through its leader.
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
    let capture = keep.map(|keep| Capture {
        log: Arc::new(Log::new(keep.lines)),
        by: keep.by,
    });
    let log = capture.as_ref().map(|capture| capture.log.clone());
    let ansi = io::stderr().is_terminal() && !no_color;
    writes_to(ToStderr(stderr::get()), ansi, env_filter, capture).init();
    log
}

/// Everything that takes part in it, with the limits for all of them.
fn writes_to(
    lines: impl for<'a> MakeWriter<'a> + Send + Sync + 'static,
    ansi: bool,
    filter: EnvFilter,
    capture: Option<Capture>,
) -> impl Subscriber + Send + Sync {
    let lines = tracing_subscriber::fmt::layer()
        .with_writer(Short(lines))
        // It would panic if stderr cannot be written.
        .log_internal_errors(false)
        .with_ansi(ansi);
    tracing_subscriber::registry()
        .with(filter)
        .with(lines)
        .with(capture)
        .with(Limited::default())
}

/// Writes no line that is too long.
struct Short<W>(W);

impl<'a, W: MakeWriter<'a>> MakeWriter<'a> for Short<W> {
    type Writer = Short<W::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        Short(self.0.make_writer())
    }

    fn make_writer_for(&'a self, about: &Metadata<'_>) -> Self::Writer {
        Short(self.0.make_writer_for(about))
    }
}

impl<W: io::Write> io::Write for Short<W> {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        let short = shortened(line);
        self.0.write_all(short.as_deref().unwrap_or(line))?;
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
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
/// they would push out what matters. And for somebody elsewhere all those that could be about
/// others who use this program, which is nobody's business but that of whoever runs it.
fn is_left_out(about: &Metadata<'_>, by: Program) -> bool {
    let has = |name: &&str| about.fields().field(name).is_some();
    let is_told = by == Program::Agent && about.target().starts_with("netanvil_core::");
    let is_for_others = by != Program::WithView;
    about.target() == PROGRESS
        || WITH_EVERY_TICK.iter().any(has)
        || is_told && OF_THE_LEADER.iter().any(has)
        || is_for_others && !is_about_a_test(about.target())
}

/// Whether everybody who may look at a test may see the lines that come from here.
fn is_about_a_test(target: &str) -> bool {
    ABOUT_A_TEST.iter().any(|place| {
        let rest = target.strip_prefix(place);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
    })
}

/// The crates that generate the load of a test, and what a leader and an agent say about it
/// and about their machines. A line from anywhere else stays with whoever runs the program,
/// so that nobody has to remember that when they write one about users, clients, certificates
/// or other tests. Who else uses the agents of a leader is said in some of these, as
/// everybody who may look at a test sees that in `GET /agents`.
const ABOUT_A_TEST: [&str; 22] = [
    "netanvil_core",
    "netanvil_runner",
    "netanvil_http",
    "netanvil_net",
    "netanvil_tcp",
    "netanvil_udp",
    "netanvil_dns",
    "netanvil_redis",
    "netanvil_events",
    "netanvil_metrics",
    // Also what a plugin prints.
    "netanvil_plugin",
    "netanvil_plugin_luajit",
    "netanvil_plugin_v8",
    "netanvil_plugin_python",
    "netanvil_agent::lifecycle",
    "netanvil_agent::details",
    "netanvil_distributed::coordinator",
    "netanvil_distributed::agents",
    "netanvil_distributed::node_window",
    "netanvil_distributed::signal",
    concat!(env!("CARGO_CRATE_NAME"), "::commands::agent"),
    concat!(env!("CARGO_CRATE_NAME"), "::commands::leader_server"),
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
    use std::collections::BTreeMap;
    use std::path::Path;

    use super::*;
    use crate::log_limits::LONGEST_LINE;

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

    /// Whoever makes a program say the same again and again fills neither the disk nor what
    /// others can see of it.
    #[test]
    fn both_logs_have_the_same_limit() {
        let (sender, written) = std::sync::mpsc::channel();
        struct Sent(std::sync::mpsc::Sender<usize>);
        impl io::Write for Sent {
            fn write(&mut self, line: &[u8]) -> io::Result<usize> {
                self.0.send(line.len()).unwrap();
                Ok(line.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let log = Arc::new(Log::new(5_000));
        let capture = Capture {
            log: log.clone(),
            by: Program::WithView,
        };
        let lines = move || Sent(sender.clone());
        let all = writes_to(lines, false, EnvFilter::new("info"), Some(capture));
        tracing::subscriber::with_default(all, || {
            for _ in 0..3_000 {
                tracing::warn!("the same again");
                tracing::debug!("nobody wants to know this");
            }
            tracing::warn!("{}", "x".repeat(1 << 20));
        });
        let written: Vec<_> = written.into_iter().collect();
        assert_eq!(written.len(), 1_001);
        let longest = LONGEST_LINE..LONGEST_LINE + 40;
        assert!(longest.contains(&written[1_000]), "{}", written[1_000]);
        assert_eq!(log.after(0, usize::MAX).len(), 1_001);
    }

    /// Where a leader says how its test is going.
    const LEADER: &str = "netanvil_distributed::coordinator";

    #[test]
    fn progress_is_not_among_them() {
        let says = || {
            tracing::info!(target: PROGRESS, "  [3.0s] 100 RPS target");
            tracing::info!(target: LEADER, tick_requests = 300, "coordinator tick");
            tracing::info!(target: LEADER, signals = "[]", "external signals");
            tracing::info!(target: LEADER, latency_p99_ms = 1.0, "rate adjustment");
            tracing::info!(target: "netanvil_core::control_loop", rps = 5.0, "held");
            tracing::info!(target: LEADER, "test started");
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
            tracing::info!(target: netanvil_serve::AUDIT_TARGET, "audit: {{}}");
            tracing::warn!(target: "netanvil_serve::server", "cannot accept a connection");
            tracing::info!(target: "netanvil_agent::cluster", leader = "x", "preparing a test");
            tracing::info!(target: "netanvil_distributed::test_queue", test_id = "x", "ended");
            tracing::info!(target: "netanvil_certs::live", "the list of users has changed");
            tracing::info!(target: "netanvil_login::entrance", "ann has logged in");
            tracing::info!(target: "rustls::server", "a library knows a client, too");
            tracing::info!(target: "netanvil_corelated", "that is another crate");
            tracing::info!(target: "netanvil_plugin", "printed");
            tracing::info!(target: LEADER, "test started");
        };
        assert_eq!(kept(Program::WithView, says).len(), 10);
        for by in [Program::LeaderServer, Program::Agent] {
            let expected = ["printed", "test started"].map(|text| (Level::Info, None, text.into()));
            assert_eq!(kept(by, says), expected);
        }
        let audit = include_str!("../../netanvil-serve/src/audit.rs");
        assert_eq!(
            audit
                .matches("!(target: AUDIT_TARGET, \"audit: {line}\")")
                .count(),
            2
        );
    }

    /// The lines of all crates, by the modules that they come from.
    fn lines_of_modules() -> BTreeMap<String, Vec<String>> {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let inside = |dir: &Path| {
            let files = std::fs::read_dir(dir).unwrap();
            files.map(|file| file.unwrap().path()).collect::<Vec<_>>()
        };
        let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for dir in inside(crates) {
            let sources = dir.join("src");
            let name = dir.file_name().unwrap().to_str().unwrap();
            let mut left = vec![sources.clone()];
            while let Some(path) = left.pop() {
                if path.is_dir() {
                    left.extend(inside(&path));
                    continue;
                }
                let code = std::fs::read_to_string(&path).unwrap();
                let code = code
                    .split(
                        "
#[cfg(test)]
mod ",
                    )
                    .next()
                    .unwrap();
                // A macro ends at the first semicolon.
                let lines = code.split("tracing::").skip(1);
                let lines = lines.filter_map(|line| line.split(';').next());
                let levels = ["error!", "warn!", "info!", "debug!", "trace!", "event!"];
                let lines = lines.filter(|line| levels.iter().any(|l| line.starts_with(l)));
                let lines: Vec<_> = lines.map(String::from).collect();
                if lines.is_empty() {
                    continue;
                }
                let module = path.strip_prefix(&sources).unwrap().with_extension("");
                let parts = module.iter().map(|part| part.to_str().unwrap());
                let parts = parts.filter(|part| !["lib", "main", "mod"].contains(part));
                let parts: Vec<_> = [name].into_iter().chain(parts).collect();
                found.insert(parts.join("::").replace('-', "_"), lines);
            }
        }
        found
    }

    /// Whoever writes the first line of a module has to think about who may see it.
    #[test]
    fn everybody_only_sees_lines_about_tests() {
        let lines = lines_of_modules();
        // Commands with a view, and servers that no program has.
        let others = [env!("CARGO_CRATE_NAME"), "netanvil_test_servers"];
        let hidden = lines.keys().filter(|module| !is_about_a_test(module));
        let hidden = hidden.filter(|module| !others.iter().any(|other| module.starts_with(other)));
        let hidden: Vec<_> = hidden.collect();
        let expected = [
            // Who uses an agent, and for what.
            "netanvil_agent::cluster",
            "netanvil_agent::server",
            "netanvil_api::control",
            // Users and certificates.
            "netanvil_certs::live",
            "netanvil_certs::tls",
            // All tests of a leader.
            "netanvil_distributed::leader_api",
            "netanvil_distributed::result_store",
            "netanvil_distributed::test_queue",
            "netanvil_login::entrance",
            // Clients, and the audit log.
            "netanvil_serve::audit",
            "netanvil_serve::guard",
            "netanvil_serve::local",
            "netanvil_serve::server",
        ];
        assert_eq!(hidden, expected, "add others here, or to ABOUT_A_TEST");

        for place in ABOUT_A_TEST {
            let name = place.split("::").next().unwrap().replace('_', "-");
            let is_there = format!("{}/../{name}", env!("CARGO_MANIFEST_DIR"));
            assert!(Path::new(&is_there).is_dir(), "{place}");
            assert!(
                !place.contains("::") || lines.contains_key(place),
                "{place}"
            );
        }
        for (module, lines) in lines.iter().filter(|(module, _)| is_about_a_test(module)) {
            for line in lines {
                let people = [
                    "leader = ",
                    "serial",
                    "client = ",
                    "test_id = ",
                    ".who()",
                    "user",
                ];
                let found = people.iter().find(|name| line.contains(*name));
                assert_eq!(found, None, "{module}: {line}");
            }
        }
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
            (control, "tracing::info!(%signals, "),
            (control, "rps, \"rate hold engaged\""),
            (leader, "log_signals(&"),
            (leader, "latency_p99_ms = "),
        ] {
            assert!(code.contains(line), "{line}");
        }
    }
}
