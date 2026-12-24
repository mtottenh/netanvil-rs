use std::io::IsTerminal;
use std::process::ExitCode;
use std::time::Duration;

use clap::{CommandFactory, FromArgMatches, Parser};

mod access;
mod commands;
mod cpu_args;
#[cfg(test)]
mod doc_tests;
mod output;
mod parsing;
mod rate_args;
mod target_args;
mod test_args;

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

        /// Enable HTTP control API on this port (e.g. 8080). Allows mid-test
        /// rate changes, target updates, and live metrics via curl. Only
        /// reachable from this machine unless a token is configured.
        #[arg(long)]
        api_port: Option<u16>,

        #[command(flatten)]
        api_token: access::ApiToken,
    },

    /// Run as a remotely controllable agent node
    Agent {
        /// Address to listen on: a port (9090) or addr:port (10.0.0.2:9090).
        /// When only a port is given, binds to all interfaces if a token or
        /// certificates are configured, and to 127.0.0.1 otherwise.
        #[arg(long, default_value = "9090")]
        listen: String,

        /// Human-readable node identifier for metrics labels and logging.
        /// Defaults to <hostname>:<port> if not specified.
        #[arg(long)]
        node_id: Option<String>,

        /// Number of worker cores (0 = auto-detect)
        #[arg(long, default_value = "0")]
        cores: usize,

        /// Accept JavaScript plugins. Only for agents that get their tests
        /// from people you trust: the limits of these plugins can be evaded.
        /// Needs a build with --features v8.
        #[arg(long)]
        allow_js_plugins: bool,

        /// Most memory in MiB that a test may allow each instance of its plugin
        /// (one per core). Default: half of the memory divided by the number
        /// of cores, at least 128 and at most 2048.
        #[arg(long, value_name = "MIB")]
        max_plugin_memory: Option<u32>,

        /// Longest --plugin-load-timeout that a test may ask for
        #[arg(long, value_name = "DURATION", default_value = "30s", value_parser = parse_duration)]
        max_plugin_load_timeout: Duration,

        /// Longest --plugin-call-timeout that a test may ask for
        #[arg(long, value_name = "DURATION", default_value = "5s", value_parser = parse_duration)]
        max_plugin_call_timeout: Duration,

        /// Plain HTTP port for Prometheus metrics scraping, on all interfaces.
        /// When running with mTLS, Prometheus can scrape this port
        /// without client certificates. Only serves metrics. Requires the
        /// metrics token if there is one.
        #[arg(long)]
        metrics_port: Option<u16>,

        #[command(flatten)]
        access: access::AgentAccess,

        #[command(flatten)]
        metrics_access: access::MetricsAccess,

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
        #[arg(long, required = true, value_delimiter = ',')]
        workers: Vec<String>,

        #[command(flatten)]
        test: Box<test_args::TestArgs>,

        #[command(flatten)]
        _cpus: cpu_args::NoCpuArgs,

        #[command(flatten)]
        output: output::OutputArgs,

        #[command(flatten)]
        agents: access::AgentCredentials,

        /// Send the private key of --target-key to the agents even if the
        /// connections to them are not encrypted (no --tls-ca, --tls-cert and
        /// --tls-key), so that anyone on the network can read it
        #[arg(long)]
        allow_unencrypted_target_key: bool,

        /// Port for the leader's Prometheus metrics endpoint.
        /// Exposes aggregated metrics at /metrics/prometheus for single-target scraping.
        #[arg(long)]
        metrics_port: Option<u16>,

        #[command(flatten)]
        metrics_access: access::MetricsAccess,
    },

    /// Run as a persistent leader daemon with HTTP API and test queue
    LeaderServer {
        /// Listen address of the HTTP API: a port (8080) or addr:port.
        /// When only a port is given, binds to all interfaces if a token or
        /// certificates are configured, and to 127.0.0.1 otherwise.
        #[arg(long, default_value = "8080")]
        listen: String,

        /// Agent addresses (host:port), comma-separated
        #[arg(long, value_delimiter = ',', required = true)]
        workers: Vec<String>,

        /// Directory for storing test results
        #[arg(long, default_value = "/opt/netanvil-rs/results")]
        results_dir: String,

        /// Maximum number of completed test results to keep
        #[arg(long, default_value = "100")]
        max_results: usize,

        /// Port for the dedicated Prometheus metrics endpoint.
        /// Exposes the same aggregated metrics as one-shot mode,
        /// so Prometheus config is identical regardless of leader mode.
        #[arg(long)]
        metrics_port: Option<u16>,

        #[command(flatten)]
        metrics_access: access::MetricsAccess,

        #[command(flatten)]
        agents: access::AgentCredentials,

        #[command(flatten)]
        access: access::ApiAccess,

        #[command(flatten)]
        exposure: access::Exposure,

        /// Refuse submitted tests that have an external metrics URL, which the
        /// leader would have to poll. The one given here is used regardless.
        #[arg(long)]
        no_submitted_metrics_url: bool,

        /// URL to poll for external metrics, for tests without their own
        #[arg(long, requires = "external_metrics_field", value_parser = metrics_url)]
        external_metrics_url: Option<String>,

        /// JSON field name to extract from external metrics
        #[arg(long, requires = "external_metrics_url")]
        external_metrics_field: Option<String>,
    },
}

fn metrics_url(url: &str) -> Result<String, String> {
    netanvil_types::check_metrics_url(url).map(|()| url.into())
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
    start_logging(cli.debug);
    // Connections are limited to what this allows, so go on with less.
    if let Err(e) = netanvil_runner::raise_descriptor_limit() {
        tracing::debug!("cannot raise the limit on open files: {e}");
    }
    let (_, given) = matches.subcommand().expect("required");
    match run(cli.command, given) {
        Ok(code) => code,
        Err(failure) => {
            output::note(format_args!("Error: {:?}\n", failure.error));
            if !failure.reported {
                output.failure(&format!("{:#}", failure.error));
            }
            failure.code.into()
        }
    }
}

/// To stderr, since stdout is for the result.
fn start_logging(debug: bool) {
    let env_filter = match tracing_subscriber::EnvFilter::try_from_default_env() {
        Ok(filter) => filter,
        Err(_) => {
            let level = if debug { "debug" } else { "info" };
            tracing_subscriber::EnvFilter::new(level)
        }
    };
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_writer(std::io::stderr)
        // It would panic if stderr cannot be written.
        .log_internal_errors(false)
        .with_ansi(std::io::stderr().is_terminal() && !no_color)
        .init();
}

fn run(command: Commands, given: &clap::ArgMatches) -> Result<ExitCode, Failure> {
    match command {
        Commands::Test {
            test,
            cpus,
            output,
            api_port,
            api_token,
        } => commands::test::run(
            test.into_spec(given).map_err(Failure::usage)?,
            cpus,
            output,
            api_port,
            api_token,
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
            access,
            metrics_access,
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
                access,
                metrics_access,
                exposure,
                cpus,
                isolate_cpus,
                max_plugin_memory,
                max_plugin_load_timeout,
                max_plugin_call_timeout,
            )?;
            Ok(ExitCode::SUCCESS)
        }

        Commands::Leader {
            workers,
            test,
            _cpus: _,
            output,
            agents,
            allow_unencrypted_target_key,
            metrics_port,
            metrics_access,
        } => commands::leader::run(
            workers,
            test.into_spec(given).map_err(Failure::usage)?,
            output,
            agents,
            allow_unencrypted_target_key,
            metrics_port,
            metrics_access,
        ),

        Commands::LeaderServer {
            listen,
            workers,
            results_dir,
            max_results,
            metrics_port,
            metrics_access,
            agents,
            access,
            exposure,
            no_submitted_metrics_url,
            external_metrics_url,
            external_metrics_field,
        } => {
            commands::leader_server::run(
                listen,
                workers,
                results_dir,
                max_results,
                metrics_port,
                metrics_access,
                agents,
                access,
                exposure,
                no_submitted_metrics_url,
                external_metrics_url,
                external_metrics_field,
            )?;
            Ok(ExitCode::SUCCESS)
        }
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

    /// What describes the test itself has to be the same for both.
    #[test]
    fn test_and_leader_differ_only_in_where_the_test_runs() {
        use clap::Args;
        let shared = options(&test_args::TestArgs::augment_args(clap::Command::new("")));
        let cli = Cli::command();
        for (name, own) in [
            ("test", &["output"][..]),
            ("test", &["api_port", "api_token_file"]),
            ("test", &["cpu_layout"]),
            // Only to say where it belongs.
            ("leader", &["cpu_layout"]),
            ("leader", &["output"]),
            ("leader", &["workers", "tls_ca", "tls_cert", "tls_key"]),
            (
                "leader",
                &["agent_token_file", "allow_unencrypted_target_key"],
            ),
            ("leader", &["metrics_port", "metrics_token_file"]),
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
            (4, 10),
            "a new option of its own?"
        );
    }

    #[test]
    fn the_commands_are_consistent() {
        Cli::command().debug_assert();
    }
}
