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
mod logging;
mod output;
mod parsing;
mod rate_args;
mod stderr;
mod target_args;
mod test_args;

use logging::{Keep, Program};
use netanvil_agent::{MAX_PLUGIN_CALL_TIMEOUT, MAX_PLUGIN_LOAD_TIMEOUT};
use netanvil_proto::log::Log;
use netanvil_types::parse::format_duration;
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
        /// thread has the trouble, and its log. Ctrl-C then stops the test with a
        /// result, and the usual output comes afterwards.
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

        #[arg(long, value_name = "MIB", help = help_for_max_plugin_memory())]
        max_plugin_memory: Option<u32>,

        /// Longest --plugin-load-timeout that a test may ask for
        #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
        #[arg(default_value = format_duration(MAX_PLUGIN_LOAD_TIMEOUT))]
        max_plugin_load_timeout: Duration,

        /// Longest --plugin-call-timeout that a test may ask for
        #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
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
        /// agent and which of its threads has the trouble, and their logs. Ctrl-C
        /// stops the test, and the usual output comes afterwards.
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

        /// Directory for storing test results
        #[arg(long, default_value = "/opt/netanvil-rs/results")]
        results_dir: String,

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
        /// Address of the HTTP API of the leader-server (host:port)
        #[arg(long, value_name = "HOST:PORT", value_parser = leader_address)]
        leader: String,

        /// ID of the test [default: the one that runs, or else the next one]
        #[arg(long, value_name = "ID", value_parser = NonEmptyStringValueParser::new())]
        test: Option<String>,

        #[arg(long, value_name = "DIR", help = access::help_on_places())]
        certs: Option<PathBuf>,
    },

    /// Make the certificates that every service and its clients need
    Certs(commands::certs::Args),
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

/// `--leader`, which is not a URL.
fn leader_address(text: &str) -> Result<String, String> {
    match is_address(text) {
        true => Ok(text.into()),
        false => Err("it has to be HOST:PORT, as in leader:8080 or [2001:db8::1]:8080".into()),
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
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("failed to install rustls crypto provider");

    let arguments: Vec<_> = std::env::args_os().collect();
    let output = OutputFormat::of(&arguments);
    let parsed = Cli::command()
        .try_get_matches_from(arguments)
        .and_then(|matches| Ok((Cli::from_arg_matches(&matches)?, matches)));
    let (cli, matches) = match parsed {
        Ok(parsed) => parsed,
        Err(e) => {
            let advice = access::about_old_option(&e).or_else(|| dashboard::about_option(&e));
            let mut e = match advice {
                Some(text) => Cli::command().error(e.kind(), text),
                None => e,
            };
            hide_secret(&mut e);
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
    let code = match run(cli.command, given, log) {
        Ok(code) => code,
        Err(failure) => {
            output::note(format_args!("Error: {:?}\n", failure.error));
            if !failure.reported {
                output.failure(&format!("{:#}", failure.error));
            }
            failure.code.into()
        }
    };
    // If the terminal takes nothing at the moment, whoever comes back to it finds it as
    // it was, with everything that was said.
    netanvil_dashboard::wait_until_gone();
    stderr::get().flush();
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

/// clap repeats a value that is wrong, and errors end up in logs.
fn hide_secret(error: &mut clap::Error) {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    let Some(ContextValue::String(option)) = error.get(ContextKind::InvalidArg) else {
        return;
    };
    // The rest of a value without quotes, as in `--header Authorization: Bearer x`.
    if error.kind() == ErrorKind::UnknownArgument && !option.starts_with('-') {
        error.insert(ContextKind::InvalidArg, ContextValue::String("...".into()));
        let tip = "a value that contains a space needs quotes around it";
        let tips = ContextValue::StyledStrs(vec![tip.into()]);
        error.insert(ContextKind::Suggested, tips);
        return;
    }
    // For example `--header <HEADER>`.
    let name = option.split([' ', '=']).next().unwrap_or_default();
    if SECRET_OPTIONS.contains(&name) && error.get(ContextKind::InvalidValue).is_some() {
        let hidden = ContextValue::String("...".into());
        error.insert(ContextKind::InvalidValue, hidden);
    }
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
            Self::Test { .. } | Self::Leader { .. } | Self::Certs(_) => return None,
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
            test.into_spec(given).map_err(Failure::usage)?,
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
            test.into_spec(given).map_err(Failure::usage)?,
            output,
            certs,
            files,
            metrics_port,
            log,
        ),

        Commands::LeaderServer {
            listen,
            workers,
            results_dir,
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
                results_dir,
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
            certs,
        } => {
            let log = log.expect("it is kept for this command");
            commands::watch::run(&leader, test, certs, log)
        }

        Commands::Certs(args) => commands::certs::run(args),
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
    fn the_address_of_a_leader_is_a_host_and_a_port() {
        for address in ["https://leader:8080", "leader", "me:c2VjcmV0@leader:8080"] {
            let mut error = parse(&format!("watch --leader {address}")).unwrap_err();
            hide_secret(&mut error);
            let said = error.to_string();
            assert!(said.contains("as in leader:8080"), "{said}");
            assert!(!said.contains("c2VjcmV0"), "{said}");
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
