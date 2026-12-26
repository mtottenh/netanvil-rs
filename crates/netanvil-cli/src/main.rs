use std::ffi::OsString;
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::builder::NonEmptyStringValueParser;
use clap::{CommandFactory, FromArgMatches, Parser};

mod access;
mod commands;
mod cpu_args;
mod dashboard;
#[cfg(test)]
mod doc_tests;
mod log_limits;
mod logging;
mod output;
mod parsing;
mod rate_args;
mod report;
mod stderr;
mod target_args;
mod test_args;

use logging::{Keep, Program};
use netanvil_agent::{MAX_PLUGIN_CALL_TIMEOUT, MAX_PLUGIN_LOAD_TIMEOUT};
use netanvil_login::Leader;
use netanvil_proto::log::Log;
use netanvil_types::parse::format_duration;
use netanvil_types::text::printable;
use netanvil_types::{MetricsSource, PluginLimits};
use output::{Failure, OutputFormat, USAGE};
use parsing::parse_duration;

/// Build version string: "0.1.14 (abc1234)" or "0.1.14 (abc1234-dirty)".
pub const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("NETANVIL_GIT_HASH"),
    ")",
);

#[derive(Parser)]
#[command(name = "netanvil-cli")]
#[command(about = "High-performance HTTP load testing")]
#[command(version)]
struct Cli {
    /// Enable debug/trace logging (equivalent to RUST_LOG=debug)
    #[arg(long, global = true)]
    debug: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(clap::Subcommand)]
enum Commands {
    /// Run a load test
    Test {
        #[command(flatten)]
        test: Box<test_args::TestArgs>,

        #[command(flatten)]
        cpus: cpu_args::CpuArgs,

        #[command(flatten)]
        output: output::OutputArgs,

        /// Enable HTTP control API on this port (e.g. 8080), on all interfaces.
        /// Allows mid-test rate changes, target updates, and live metrics via
        /// curl, to those who have a certificate.
        #[arg(long)]
        api_port: Option<u16>,

        #[arg(long, value_name = "DIR", requires = "api_port", help = access::help_on_places())]
        certs: Option<PathBuf>,

        /// Show the test on the whole terminal while it runs: what is wrong, which
        /// thread has the trouble, and its log. The usual output comes afterwards.
        #[arg(long)]
        dashboard: bool,
    },

    /// Run as a remotely controllable agent node
    Agent {
        /// Address to listen on: a port (9090) or addr:port (10.0.0.2:9090).
        /// When only a port is given, binds to all interfaces.
        #[arg(long, default_value = "9090")]
        listen: String,

        /// Human-readable node identifier for metrics labels and logging.
        /// Defaults to <hostname>:<port> if not specified.
        #[arg(long, value_parser = node_id)]
        node_id: Option<String>,

        /// Number of worker cores (0 = auto-detect)
        #[arg(long, default_value = "0")]
        cores: usize,

        /// Accept JavaScript plugins. Only for agents that get their tests
        /// from people you trust: the limits of these plugins can be evaded.
        /// Needs a build with --features v8.
        #[arg(long)]
        allow_js_plugins: bool,

        #[arg(long, value_name = "MIB", value_parser = max_plugin_memory)]
        #[arg(help = help_for_max_plugin_memory())]
        max_plugin_memory: Option<u32>,

        /// Longest --plugin-load-timeout that a test may ask for
        #[arg(long, value_name = "DURATION", value_parser = max_plugin_load_timeout)]
        #[arg(default_value = format_duration(MAX_PLUGIN_LOAD_TIMEOUT))]
        max_plugin_load_timeout: Duration,

        /// Longest --plugin-call-timeout that a test may ask for
        #[arg(long, value_name = "DURATION", value_parser = max_plugin_call_timeout)]
        #[arg(default_value = format_duration(MAX_PLUGIN_CALL_TIMEOUT))]
        max_plugin_call_timeout: Duration,

        /// Another port for Prometheus metrics scraping, on all interfaces.
        /// Only serves metrics. Clients need a certificate there as well.
        #[arg(long)]
        metrics_port: Option<u16>,

        #[arg(long, value_name = "DIR", help = access::help_on_places())]
        certs: Option<PathBuf>,

        #[command(flatten)]
        files: access::ClusterFiles,

        #[command(flatten)]
        exposure: access::Exposure,

        #[command(flatten)]
        cpus: cpu_args::CpuArgs,

        /// Migrate system threads off hot-path CPU cores before starting.
        /// Shields timer and I/O worker cores from scheduling noise by
        /// moving non-essential threads (including other processes) to the
        /// housekeeping core. Requires CAP_SYS_NICE for cross-process migration.
        #[arg(long)]
        isolate_cpus: bool,
    },

    /// Run as distributed test leader, coordinating agent nodes
    Leader {
        /// Agent addresses (host:port), comma-separated
        #[arg(long, required = true, value_delimiter = ',', value_parser = agent_address)]
        workers: Vec<String>,

        #[command(flatten)]
        test: Box<test_args::TestArgs>,

        #[command(flatten)]
        _cpus: cpu_args::NoCpuArgs,

        #[command(flatten)]
        output: output::OutputArgs,

        #[arg(long, value_name = "DIR", help = access::help_on_places())]
        certs: Option<PathBuf>,

        #[command(flatten)]
        files: access::ClusterFiles,

        /// Port for the leader's Prometheus metrics endpoint, on all interfaces.
        /// Exposes aggregated metrics at /metrics/prometheus for single-target
        /// scraping, to clients with a certificate.
        #[arg(long)]
        metrics_port: Option<u16>,

        /// Show the test on the whole terminal while it runs: what is wrong, which
        /// agent and which of its threads has the trouble, and their logs. The usual
        /// output comes afterwards.
        #[arg(long)]
        dashboard: bool,
    },

    /// Run as a persistent leader daemon with HTTP API and test queue
    LeaderServer {
        /// Listen address of the HTTP API: a port (8080) or addr:port.
        /// When only a port is given, binds to all interfaces.
        #[arg(long, default_value = "8080")]
        listen: String,

        /// Agent addresses (host:port), comma-separated
        #[arg(long, required = true, value_delimiter = ',', value_parser = agent_address)]
        workers: Vec<String>,

        #[command(flatten)]
        daemon: access::DaemonFiles,

        /// How many tests to keep after their end. Beyond that, whoever has the most
        /// loses the oldest one
        #[arg(long, default_value = "100")]
        max_results: usize,

        /// File that gets one line of JSON for each change that a client makes, and
        /// for clients that are refused [default: audit.jsonl in --results-dir]
        #[arg(long, value_name = "FILE")]
        audit_log: Option<PathBuf>,

        /// Port for the dedicated Prometheus metrics endpoint, on all interfaces.
        /// Exposes the same aggregated metrics as one-shot mode,
        /// so Prometheus config is identical regardless of leader mode.
        #[arg(long)]
        metrics_port: Option<u16>,

        #[arg(long, value_name = "DIR", help = access::help_on_places())]
        certs: Option<PathBuf>,

        #[command(flatten)]
        files: access::ClusterFiles,

        #[command(flatten)]
        api_files: access::ApiFiles,

        #[command(flatten)]
        exposure: access::Exposure,

        /// Refuse submitted tests that have an external metrics URL, which the
        /// leader would have to poll. The one given here is used regardless.
        #[arg(long)]
        no_submitted_metrics_url: bool,

        /// URL to poll for external metrics, for tests without their own
        #[arg(long, requires = "external_metrics_field")]
        external_metrics_url: Option<String>,

        /// JSON field name to extract from external metrics
        #[arg(long, requires = "external_metrics_url")]
        external_metrics_field: Option<String>,
    },

    /// Show a test of a leader-server on the whole terminal, from any machine
    Watch {
        #[arg(long, value_name = "HOST:PORT", value_parser = commands::login::parse_leader,
            help = commands::login::help_on_leader())]
        leader: Leader,

        /// ID of the test [default: the one that runs, or else the next one]
        #[arg(long, value_name = "ID", value_parser = NonEmptyStringValueParser::new())]
        test: Option<String>,

        #[arg(long, value_name = "DIR", help = commands::login::help_on_login())]
        login: Option<PathBuf>,
    },

    /// Make the certificates that every service and its clients need
    Certs(commands::certs::Args),

    /// Say who can log in at the leader daemon of this machine, and as what
    Users(commands::users::Args),

    /// Get a certificate for the API of a leader daemon
    ///
    /// The leader has to know the public part of an SSH key of yours, see 'netanvil-cli
    /// users add'. ssh-keygen proves that you have the key, and may ask for its passphrase.
    /// The same command gets the next certificate, and needs nothing else then.
    Login(commands::login::LoginArgs),

    /// Delete the certificate of a login and its key
    Logout(commands::login::LogoutArgs),
}

// A limit outside of what a test may ask for would refuse every plugin, or never
// apply.

fn max_plugin_memory(given: &str) -> Result<u32, String> {
    let mib = given.parse().map_err(|_| "it takes a number of MiB")?;
    let (least, most) = PluginLimits::MEMORY_MB.into_inner();
    match PluginLimits::MEMORY_MB.contains(&mib) {
        true => Ok(mib),
        false => Err(format!("a test may ask for {least} to {most}")),
    }
}

fn max_plugin_load_timeout(given: &str) -> Result<Duration, String> {
    max_plugin_time(given, PluginLimits::LOAD_TIMEOUT)
}

fn max_plugin_call_timeout(given: &str) -> Result<Duration, String> {
    max_plugin_time(given, PluginLimits::CALL_TIMEOUT)
}

fn max_plugin_time(given: &str, allowed: RangeInclusive<Duration>) -> Result<Duration, String> {
    let time = parse_duration(given).map_err(|e| e.to_string())?;
    let (least, most) = allowed.into_inner();
    if !(least..=most).contains(&time) {
        // The least is less than a second.
        let least = format!("{}ms", least.as_millis());
        let most = format_duration(most);
        return Err(format!("a test may ask for {least} to {most}"));
    }
    Ok(time)
}

fn help_for_max_plugin_memory() -> String {
    let (least, most) = (
        PluginLimits::default().memory_mb,
        PluginLimits::MEMORY_MB.end(),
    );
    format!(
        "Most memory in MiB that a test may allow each instance of its plugin (one per core) \
         [default: half of the memory divided by the number of cores, at least {least} and at \
         most {most}]"
    )
}

/// Not a `value_parser`, as clap would repeat the URL, which can have a password.
fn check_metrics_url(url: Option<&String>) -> anyhow::Result<()> {
    let checked = url.map_or(Ok(()), |url| MetricsSource::check_url(url));
    checked.map_err(|e| anyhow::anyhow!("--external-metrics-url: {e}"))
}

/// One of `--workers`. A mistake would otherwise show when a test begins.
fn agent_address(text: &str) -> Result<String, String> {
    const EXPECTED: &str = "has to be HOST:PORT, as in agent1:9090 or [2001:db8::1]:9090";
    if text.is_empty() {
        return Err(format!("there is a comma too many: each agent {EXPECTED}"));
    }
    match is_address(text) {
        true => Ok(text.into()),
        false => Err(format!("each agent {EXPECTED}")),
    }
}

/// Whether that is a host and a port.
fn is_address(text: &str) -> bool {
    let Some((host, port)) = text.rsplit_once(':') else {
        return false;
    };
    let is_name = |c: char| c.is_alphanumeric() || matches!(c, '.' | '-' | '_');
    let is_host = match host.strip_prefix('[') {
        Some(ip) => ip
            .strip_suffix(']')
            .is_some_and(|ip| ip.parse::<std::net::Ipv6Addr>().is_ok()),
        None => !host.is_empty() && host.chars().all(is_name),
    };
    let is_port =
        port.chars().all(|c| c.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|p| p > 0);
    is_host && is_port
}

fn node_id(text: &str) -> Result<String, String> {
    netanvil_types::NodeId(text.into()).check()?;
    Ok(text.into())
}

fn main() -> ExitCode {
    // Install the ring crypto provider for rustls before any TLS usage.
    // Without this, rustls 0.23 panics on auto-detection when no single
    // provider feature is unambiguously enabled across the dependency tree.
    #[allow(deprecated, reason = "we do without its post-quantum key exchange")]
    let provider = rustls::crypto::ring::default_provider();
    provider
        .install_default()
        .expect("failed to install rustls crypto provider");

    let arguments: Vec<_> = std::env::args_os().collect();
    let output = OutputFormat::of(&arguments);
    let parsed = Cli::command()
        .try_get_matches_from(&arguments)
        .and_then(|matches| Ok((Cli::from_arg_matches(&matches)?, matches)));
    let (cli, matches) = match parsed {
        Ok(parsed) => parsed,
        Err(e) => {
            let advice = access::about_old_option(&e).or_else(|| dashboard::about_option(&e));
            let mut e = match advice {
                Some(text) => Cli::command().error(e.kind(), text),
                None => e,
            };
            hide_secret(&mut e, &arguments);
            // Includes --help and --version, which are no errors.
            let _ = e.print();
            if !e.use_stderr() {
                return ExitCode::SUCCESS;
            }
            let text = e.render().to_string();
            // Without the hints for people.
            let hints = ["\n\nUsage:", "\n\nFor more information"];
            let end = hints.iter().filter_map(|hint| text.find(hint)).min();
            let text = &text[..end.unwrap_or(text.len())];
            output.failure(text.trim_start_matches("error: ").trim());
            return USAGE.into();
        }
    };
    let log = logging::start(cli.debug, cli.command.log_to_keep());
    // Connections are limited to what this allows, so go on with less.
    if let Err(e) = netanvil_runner::raise_descriptor_limit() {
        tracing::debug!("cannot raise the limit on open files: {e}");
    }
    let (_, given) = matches.subcommand().expect("required");
    let is_test = matches!(cli.command, Commands::Test { .. } | Commands::Leader { .. });
    let code = match run(cli.command, given, log) {
        Ok(code) => code,
        Err(mut failure) => {
            // Tests are checked for this, but the program needs some files to get there.
            if failure.error.chain().any(netanvil_runner::is_out_of_files) {
                failure.error = failure.error.context(netanvil_types::MORE_FILES);
            }
            let error = format!("Error: {:?}", failure.error);
            // Lua begins the lines of a traceback with a tab.
            let error = error.replace('\t', "    ");
            let lines: Vec<_> = error.lines().map(printable).collect();
            output::note(format_args!("{}\n", lines.join("\n")));
            if !failure.reported {
                output.failure(&format!("{:#}", failure.error));
            }
            failure.code.into()
        }
    };
    // If the terminal takes nothing at the moment, whoever comes back to it finds it as
    // it was, with everything that was said.
    stderr::get().flush();
    if is_test {
        commands::signals::end_if_interrupted();
    }
    code
}

/// Options whose value can have a password or a key in it.
const SECRET_OPTIONS: [&str; 9] = [
    "--header",
    "--workers",
    "--leader",
    "--url",
    "--external-metrics-url",
    "--payload",
    "--payload-hex",
    "--redis-command",
    "--redis-arg",
];

/// clap repeats what it does not understand, and errors end up in logs.
fn hide_secret(error: &mut clap::Error, arguments: &[OsString]) {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    const HIDDEN: &str = "...";
    let hide = |error: &mut clap::Error, kind| {
        error.insert(kind, ContextValue::String(HIDDEN.into()));
    };
    if let Some(ContextValue::String(given)) = error.get(ContextKind::InvalidSubcommand) {
        // A name that is similar to one of ours can only be a typing error.
        let is_similar = error.get(ContextKind::SuggestedSubcommand).is_some();
        if !is_similar || !given.chars().all(is_in_names) {
            hide(error, ContextKind::InvalidSubcommand);
            error.remove(ContextKind::Suggested);
        }
    }
    let Some(ContextValue::String(option)) = error.get(ContextKind::InvalidArg) else {
        return;
    };
    let is_similar = error.get(ContextKind::SuggestedArg).is_some();
    if error.kind() == ErrorKind::UnknownArgument
        && (!is_option_name(option, is_similar) || can_be_value(option, arguments))
    {
        let tip = if option.starts_with('-') {
            // As in `--payload '-----BEGIN PRIVATE KEY-----'`.
            "a value that begins with '-' has to follow a '=', as in --payload=-1"
        } else {
            // The rest of a value without quotes, as in `--header Authorization: Bearer x`.
            "a value that contains a space needs quotes around it"
        };
        hide(error, ContextKind::InvalidArg);
        let tips = ContextValue::StyledStrs(vec![tip.into()]);
        error.insert(ContextKind::Suggested, tips);
        // It would say what the argument looks like.
        error.remove(ContextKind::SuggestedArg);
        return;
    }
    // For example `--header <HEADER>`.
    let name = option.split([' ', '=']).next().unwrap_or_default();
    // Another kind of error is not about the value, but about that there is one, as in
    // `--no-spin=VALUE`. Then it was meant for something else.
    let is_wrong = matches!(
        error.kind(),
        ErrorKind::InvalidValue | ErrorKind::ValueValidation
    );
    // clap says that a value is missing if this one is empty.
    let has_value = match error.get(ContextKind::InvalidValue) {
        Some(ContextValue::String(value)) => !value.is_empty(),
        value => value.is_some(),
    };
    if has_value && (SECRET_OPTIONS.contains(&name) || !is_wrong) {
        hide(error, ContextKind::InvalidValue);
    }
}

/// Whether an argument that is not known was meant as the value of an option that can
/// have a secret, or follows `--`.
fn can_be_value(unknown: &str, arguments: &[OsString]) -> bool {
    let arguments: Vec<_> = arguments.iter().map(|a| a.to_string_lossy()).collect();
    let end_of_options = arguments.iter().position(|a| a == "--");
    arguments.iter().enumerate().skip(1).any(|(i, argument)| {
        // clap leaves out what follows a `=` or the first letter.
        argument.starts_with(unknown)
            && (end_of_options.is_some_and(|end| end < i)
                || arguments[i - 1] == "-H"
                || SECRET_OPTIONS.contains(&&*arguments[i - 1]))
    })
}

/// The letters in the names of options and commands.
fn is_in_names(c: char) -> bool {
    c.is_ascii_lowercase() || c == '-'
}

/// Whether an argument that is not known can only be a mistyped option. That of an
/// option that `is_similar` to a known one may have other letters as well.
fn is_option_name(argument: &str, is_similar: bool) -> bool {
    let Some(name) = argument.strip_prefix("--") else {
        // clap only gives the first letter.
        let mut letters = argument.chars();
        return letters.next() == Some('-')
            && letters.next().is_some_and(|c| c.is_ascii_alphabetic())
            && letters.next().is_none();
    };
    let is_usual = |c: char| c.is_ascii_alphanumeric() || "-_".contains(c);
    name.starts_with(|c: char| c.is_ascii_alphabetic())
        && (name.chars().all(is_in_names) || is_similar && name.chars().all(is_usual))
}

impl Commands {
    /// How much of the log somebody may want to see who does not see this terminal.
    fn log_to_keep(&self) -> Option<Keep> {
        let (lines, by) = match self {
            Self::Test { dashboard, .. } if *dashboard => (dashboard::LINES, Program::WithView),
            // Also of the agents.
            Self::Leader { dashboard, .. } if *dashboard => {
                (5 * dashboard::LINES, Program::WithView)
            }
            Self::Watch { .. } => (dashboard::LINES, Program::WithView),
            // For whoever watches a test, whenever that is.
            Self::LeaderServer { .. } => (5 * dashboard::LINES, Program::LeaderServer),
            // For their leader, whenever somebody asks it.
            Self::Agent { .. } => (dashboard::LINES, Program::Agent),
            Self::Test { .. } | Self::Leader { .. } => return None,
            Self::Certs(_) | Self::Users(_) | Self::Login(_) | Self::Logout(_) => return None,
        };
        Some(Keep { lines, by })
    }
}

/// `log` is there if [`Commands::log_to_keep`] asks for it.
fn run(
    command: Commands,
    given: &clap::ArgMatches,
    log: Option<Arc<Log>>,
) -> Result<ExitCode, Failure> {
    match command {
        Commands::Test {
            test,
            cpus,
            output,
            api_port,
            certs,
            dashboard: _,
        } => commands::test::run(
            test.into_config(given).map_err(Failure::usage)?,
            cpus,
            output,
            api_port,
            certs,
            log,
        ),

        Commands::Agent {
            listen,
            node_id,
            cores,
            allow_js_plugins,
            max_plugin_memory,
            max_plugin_load_timeout,
            max_plugin_call_timeout,
            metrics_port,
            certs,
            files,
            exposure,
            cpus,
            isolate_cpus,
        } => {
            if allow_js_plugins {
                netanvil_runner::allow_js_plugins().map_err(Failure::usage)?;
            }
            commands::agent::run(
                listen,
                node_id,
                cores,
                metrics_port,
                certs,
                files,
                exposure,
                cpus,
                isolate_cpus,
                max_plugin_memory,
                max_plugin_load_timeout,
                max_plugin_call_timeout,
                log,
            )?;
            Ok(ExitCode::SUCCESS)
        }

        Commands::Leader {
            workers,
            test,
            _cpus: _,
            output,
            certs,
            files,
            metrics_port,
            dashboard: _,
        } => commands::leader::run(
            workers,
            test.into_config(given).map_err(Failure::usage)?,
            output,
            certs,
            files,
            metrics_port,
            log,
        ),

        Commands::LeaderServer {
            listen,
            workers,
            daemon,
            max_results,
            audit_log,
            metrics_port,
            certs,
            files,
            api_files,
            exposure,
            no_submitted_metrics_url,
            external_metrics_url,
            external_metrics_field,
        } => {
            check_metrics_url(external_metrics_url.as_ref()).map_err(Failure::usage)?;
            let external_metrics =
                MetricsSource::from_options(external_metrics_url, external_metrics_field)
                    .map_err(Failure::usage)?;
            commands::leader_server::run(
                listen,
                workers,
                daemon,
                max_results,
                audit_log,
                metrics_port,
                certs,
                files,
                api_files,
                exposure,
                no_submitted_metrics_url,
                external_metrics,
                log,
            )?;
            Ok(ExitCode::SUCCESS)
        }

        Commands::Watch {
            leader,
            test,
            login,
        } => {
            let log = log.expect("it is kept for this command");
            commands::watch::run(&leader, test, login, log)
        }

        Commands::Certs(args) => commands::certs::run(args),
        Commands::Users(args) => commands::users::run(args),
        Commands::Login(args) => commands::login::log_in(args),
        Commands::Logout(args) => commands::login::log_out(args),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn options(command: &clap::Command) -> BTreeSet<String> {
        let options = command.get_arguments();
        options.map(|arg| arg.get_id().to_string()).collect()
    }

    #[test]
    fn agents_are_given_with_host_and_port() {
        for address in [
            "agent1:9090",
            "10.0.0.2:1",
            "[::1]:9090",
            "a_b.example:65535",
        ] {
            assert_eq!(agent_address(address), Ok(address.into()));
        }
        for address in [
            "",
            "agent1",
            ":9090",
            "agent1:",
            "agent1:0",
            "agent1:99999",
            "agent1:+1",
            " agent1:9090",
            "agent1:9090 ",
            "http://agent1:9090",
            "agent1:9090/",
            "user@agent1:9090",
            "::1:9090",
            "[agent1]:9090",
        ] {
            assert!(agent_address(address).is_err(), "{address:?}");
        }
        for command in ["leader", "leader-server"] {
            for workers in ["a:1,,b:1", "a:1,", "a:1, b:1"] {
                let args = [
                    "netanvil-cli",
                    command,
                    "--workers",
                    workers,
                    "--url",
                    "http://t/",
                ];
                let args = &args[..if command == "leader" { 6 } else { 4 }];
                let error = Cli::try_parse_from(args).err().unwrap().to_string();
                assert!(error.contains("HOST:PORT"), "{error}");
            }
        }
        let args = ["netanvil-cli", "agent", "--node-id", "a\"b"];
        let error = Cli::try_parse_from(args).err().unwrap().to_string();
        assert!(error.contains("node ID"), "{error}");
    }

    /// What describes the test itself has to be the same for both.
    #[test]
    fn test_and_leader_differ_only_in_where_the_test_runs() {
        use clap::Args;
        let shared = options(&test_args::TestArgs::augment_args(clap::Command::new("")));
        let cli = Cli::command();
        for (name, own) in [
            ("test", &["output"][..]),
            ("test", &["api_port", "certs"]),
            ("test", &["cpu_layout", "dashboard"]),
            // Only to say where it belongs.
            ("leader", &["cpu_layout"]),
            ("leader", &["output"]),
            ("leader", &["workers", "tls_ca", "tls_cert", "tls_key"]),
            ("leader", &["metrics_port", "certs", "dashboard"]),
        ] {
            let command = cli.find_subcommand(name).unwrap();
            let all = options(command);
            assert!(shared.is_subset(&all), "{name}");
            for option in own {
                assert!(all.contains(*option), "{name} has no {option}");
            }
        }
        let count = |name| options(cli.find_subcommand(name).unwrap()).len() - shared.len();
        assert_eq!(
            (count("test"), count("leader")),
            (5, 9),
            "a new option of its own?"
        );
    }

    #[test]
    fn the_commands_are_consistent() {
        Cli::command().debug_assert();
    }

    /// Whether these arguments are accepted, or what is said about them. `T` stands
    /// for a target and `W` for a list of agents.
    fn parse(line: &str) -> Result<(), clap::Error> {
        let words = line.split(' ').flat_map(|word| match word {
            "T" => vec!["--url", "http://t/"],
            "W" => vec!["--workers", "a:1"],
            word => vec![word],
        });
        let words = ["netanvil-cli"].into_iter().chain(words);
        Cli::try_parse_from(words).map(drop)
    }

    #[test]
    fn files_of_certificates_are_given_together() {
        for (command, prefix) in [
            ("agent", "tls"),
            ("leader W T", "tls"),
            ("leader-server W", "tls"),
            ("leader-server W", "api-tls"),
        ] {
            for given in 0..8 {
                let names = ["ca", "cert", "key"].map(|name| format!("--{prefix}-{name}"));
                let is_given = |i: usize| given & (1 << i) != 0;
                let options: String = (0..3)
                    .filter(|i| is_given(*i))
                    .map(|i| format!(" {} x.pem", names[i]))
                    .collect();
                match parse(&format!("{command}{options}")) {
                    Ok(()) => assert!(given == 0 || given == 7, "{command}{options}"),
                    Err(e) => {
                        // Only what is missing is named, apart from the usage.
                        let error = e.to_string();
                        let (error, _) = error.split_once("Usage:").unwrap();
                        for (i, name) in names.iter().enumerate() {
                            let named = error.contains(&format!(" {name} "));
                            assert_eq!(named, !is_given(i), "{command}{options}: {error}");
                        }
                    }
                }
            }
        }
        assert!(parse("test T --api-port 1 --certs x").is_ok());
        assert!(parse("test T --certs x").is_err(), "it has no effect");
    }

    #[test]
    fn whoever_wants_to_see_a_test_is_told_which_command_shows_it() {
        for command in ["test T", "leader W T"] {
            assert!(parse(&format!("{command} --dashboard")).is_ok());
        }
        for command in ["agent", "leader-server W", "watch --leader a:1"] {
            let error = parse(&format!("{command} --dashboard")).unwrap_err();
            let said = dashboard::about_option(&error).unwrap();
            assert!(said.contains("netanvil-cli watch --leader"), "{said}");
        }
        for other in ["agent --dash", "agent --listen", "watch"] {
            let error = parse(other).unwrap_err();
            assert_eq!(dashboard::about_option(&error), None, "{other}");
        }
    }

    #[test]
    fn the_address_of_a_leader_is_a_host_and_maybe_a_port() {
        for address in ["leader", "leader.example:9000", "[::1]:8080"] {
            for command in ["watch --leader", "login"] {
                assert!(parse(&format!("{command} {address}")).is_ok(), "{address}");
            }
        }
        for address in ["https://leader:8080", "me:c2VjcmV0@leader:8080"] {
            let mut error = parse(&format!("watch --leader {address}")).unwrap_err();
            hide_secret(&mut error, &[]);
            let said = error.to_string();
            assert!(said.contains("as in leader.example:8080"), "{said}");
            assert!(!said.contains("c2VjcmV0"), "{said}");
        }
    }

    /// Errors end up in logs, and clap repeats what it does not understand.
    #[test]
    fn an_argument_is_only_repeated_if_it_is_the_name_of_an_option() {
        let said = |args: &[&str]| {
            let args = [&["netanvil-cli", "test", "--url", "http://t/"], args].concat();
            let arguments: Vec<OsString> = args.into_iter().map(Into::into).collect();
            let mut error = Cli::try_parse_from(&arguments).err().unwrap();
            hide_secret(&mut error, &arguments);
            error.to_string()
        };
        for args in [
            &["--payload", "-----BEGIN PRIVATE KEY-----S3CRET"][..],
            &["--payload", "--S3CRET"],
            &["--payload", "--s3cret/S3CRET"],
            &["-H", "--Token: S3CRET"],
            &["-H", "--token: S3CRET"],
            &["-H", "--method: S3CRET"],
            &["-H", "-S3CRET"],
            // These look like options.
            &["--payload", "--s-3cret"],
            &["--payload", "--durationS3CRET"],
            &["--payload", "--duration-s-3cret=x"],
            &["-H", "--s-3cret"],
            &["-H", "--token"],
            &["--payload", "--token"],
            &["--", "--token"],
            &["--", "--s-3cret"],
            &["--", "--payload"],
            &["-S3CRET"],
            // This takes no value.
            &["--no-spin=S3CRET"],
        ] {
            let error = said(args);
            assert!(!error.to_lowercase().contains("3cret"), "{error}");
            assert!(!error.to_lowercase().contains("token"), "{error}");
        }
        let error = said(&["--payload", "-----BEGIN PRIVATE KEY-----"]);
        assert!(error.contains("'...'"), "{error}");
        assert!(error.contains("--payload=-1"), "{error}");
        for option in ["--payload", "--header"] {
            let error = said(&[option]);
            assert!(error.contains("a value is required"), "{error}");
        }
        // The `=` helps indeed.
        let args = ["--url", "tcp://t:1", "--payload=-----BEGIN"];
        assert!(parse(&format!("test {}", args.join(" "))).is_ok());

        let error = said(&["--duratoin", "1s"]);
        assert!(error.contains("'--duratoin'"), "{error}");
        assert!(error.contains("'--duration'"), "{error}");
        let error = said(&["--Duration", "1s"]);
        assert!(error.contains("'--Duration'"), "{error}");
        let error = said(&["--nothing-like-it"]);
        assert!(error.contains("'--nothing-like-it'"), "{error}");
    }

    /// Others would refuse every plugin, or never apply.
    #[test]
    fn the_limits_of_an_agent_are_among_those_a_test_can_ask_for() {
        for (option, good, bad) in [
            ("--max-plugin-memory", ["16", "2048"], ["15", "2049"]),
            ("--max-plugin-load-timeout", ["1ms", "60s"], ["0s", "61s"]),
            ("--max-plugin-call-timeout", ["1ms", "10s"], ["0s", "11s"]),
        ] {
            for value in good {
                assert!(parse(&format!("agent {option} {value}")).is_ok(), "{value}");
            }
            for value in bad {
                let error = parse(&format!("agent {option} {value}")).unwrap_err();
                let error = error.to_string();
                assert!(error.contains("a test may ask for"), "{error}");
            }
        }
    }

    /// Whoever upgrades finds out what to do.
    #[test]
    fn options_that_are_gone_say_what_there_is_instead() {
        let services = ["agent", "leader-server W"];
        let leaders = ["leader W T", "leader-server W"];
        for (option, commands, advice) in [
            (
                "--agent-token-file x",
                &["agent", "leader W T"][..],
                "certs",
            ),
            ("--agent-token-file=x", &leaders, "certs"),
            (
                "--api-token-file x",
                &["test T", "leader-server W"],
                "certs",
            ),
            ("--metrics-token-file x", &["leader W T"], "certs"),
            ("--metrics-token-file x", &services, "certs"),
            (
                "--allow-unauthenticated-remote-control",
                &services,
                "certs init",
            ),
            ("--trusted-san x", &["agent"], "--as leader"),
            ("--api-trusted-san=x", &["leader-server W"], "--as operator"),
            (
                "--allow-unencrypted-target-key",
                &["leader W T"],
                "are encrypted",
            ),
        ] {
            for command in commands {
                let line = format!("{command} {option}");
                let said = access::about_old_option(&parse(&line).unwrap_err());
                let said = said.unwrap_or_else(|| panic!("nothing about {line}"));
                assert!(said.contains(advice), "{line}: {said}");
            }
        }
        for other in ["agent --unknown", "agent --listen", "agent --cores x"] {
            let error = parse(other).unwrap_err();
            assert_eq!(access::about_old_option(&error), None, "{other}");
        }
    }
}
