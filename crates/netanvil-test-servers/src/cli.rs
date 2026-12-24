//! The command line of `netanvil-test-server`. It is part of the library so that
//! tests can check the examples in the documentation against it.

use std::ffi::OsString;
use std::path::Path;

use clap::builder::{PossibleValue, TypedValueParser};
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{CommandFactory, Parser};

use crate::reporter::ReportMode;

// ---------------------------------------------------------------------------
// Values of --report
// ---------------------------------------------------------------------------

/// The values of `--report`. One of them carries a port, which a
/// `clap::ValueEnum` cannot express, so the list is written out here.
const REPORT_VALUES: [&str; 4] = ["none", "text", "json", "prometheus:PORT"];

#[derive(Clone)]
struct ReportModeParser;

impl TypedValueParser for ReportModeParser {
    type Value = ReportMode;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<ReportMode, clap::Error> {
        let value = value.to_string_lossy();
        let mode = match &*value {
            "none" => Some(ReportMode::None),
            "text" => Some(ReportMode::Text),
            "json" => Some(ReportMode::Json),
            other => other
                .strip_prefix("prometheus:")
                .and_then(|port| port.parse().ok())
                .map(|port| ReportMode::Prometheus { port }),
        };
        mode.ok_or_else(|| {
            let mut error = clap::Error::new(ErrorKind::InvalidValue).with_cmd(cmd);
            if let Some(arg) = arg {
                error.insert(
                    ContextKind::InvalidArg,
                    ContextValue::String(arg.to_string()),
                );
            }
            error.insert(
                ContextKind::InvalidValue,
                ContextValue::String(value.into_owned()),
            );
            error.insert(
                ContextKind::ValidValue,
                ContextValue::Strings(REPORT_VALUES.map(String::from).to_vec()),
            );
            error
        })
    }

    fn possible_values(&self) -> Option<Box<dyn Iterator<Item = PossibleValue> + '_>> {
        Some(Box::new(REPORT_VALUES.into_iter().map(PossibleValue::new)))
    }
}

// ---------------------------------------------------------------------------
// Shared flags (flattened into every subcommand)
// ---------------------------------------------------------------------------

#[derive(clap::Args, Debug, Clone)]
pub struct CommonArgs {
    /// Number of worker threads (default: 1).
    #[arg(long, default_value = "1")]
    pub workers: usize,

    /// Pin workers to CPU cores (disable with --pin-cores false).
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub pin_cores: bool,

    /// Path to a file whose contents are tiled across write buffers.
    /// Default: buffers filled with deterministic PRNG data.
    #[arg(long)]
    pub fill_data: Option<String>,

    /// Metrics reporting: text is iperf3-style, prometheus:PORT serves
    /// metrics over HTTP on PORT (e.g. prometheus:9090).
    #[arg(long, value_name = "MODE", default_value = "none", value_parser = ReportModeParser)]
    pub report: ReportMode,

    /// Metrics reporting interval in seconds.
    #[arg(long, default_value = "1.0")]
    pub report_interval: f64,
}

// ---------------------------------------------------------------------------
// Per-protocol subcommand args
// ---------------------------------------------------------------------------

fn parse_sample_rate(s: &str) -> Result<f64, String> {
    let rate = s.parse().map_err(|e| format!("{e}"))?;
    crate::check_sample_rate(rate)?;
    Ok(rate)
}

/// TCP test server — supports RR, CRR, echo, sink, source, bidir modes.
#[derive(Parser, Debug)]
#[command(name = "netanvil-tcp-echo")]
pub struct TcpArgs {
    /// TCP listen port (0 = random OS-assigned port).
    #[arg(long, default_value = "9000")]
    pub port: u16,

    /// Maximum simultaneous TCP connections (0 = unlimited).
    #[arg(long, default_value = "10000")]
    pub max_connections: usize,

    /// Fraction of TCP reads after which to sample getsockopt(TCP_INFO)
    /// (0.0–1.0). 0.0 = disabled.
    #[arg(long, default_value = "0.0", value_parser = parse_sample_rate, allow_negative_numbers = true)]
    pub tcp_health_sample_rate: f64,

    #[command(flatten)]
    pub common: CommonArgs,
}

/// UDP echo server with optional pacing, latency injection, and drop simulation.
#[derive(Parser, Debug)]
#[command(name = "netanvil-udp-echo")]
pub struct UdpArgs {
    /// UDP listen port (0 = random OS-assigned port).
    #[arg(long, default_value = "9001")]
    pub port: u16,

    /// Connected UDP idle timeout in seconds.
    /// 0 = disabled (use unconnected recvfrom/sendto). When > 0, creates
    /// per-client connected sockets for kernel-level demuxing.
    #[arg(long, default_value = "30")]
    pub udp_idle_timeout: u32,

    /// UDP send rate limit in bytes/sec per client. 0 = unlimited.
    /// Only effective with connected UDP (--udp-idle-timeout > 0).
    #[arg(long, default_value = "0")]
    pub udp_pacing_bps: u64,

    /// Delay in microseconds before each UDP echo response. 0 = none.
    #[arg(long, default_value = "0")]
    pub udp_latency_us: u64,

    /// UDP response drop rate per 10000. 0 = no drops.
    #[arg(long, default_value = "0")]
    pub udp_drop_rate: u32,

    #[command(flatten)]
    pub common: CommonArgs,
}

/// DNS authoritative echo server — responds to any query with 127.0.0.1.
#[derive(Parser, Debug)]
#[command(name = "netanvil-dns-echo")]
pub struct DnsArgs {
    /// DNS listen port (0 = random OS-assigned port).
    #[arg(long, default_value = "9053")]
    pub port: u16,

    #[command(flatten)]
    pub common: CommonArgs,
}

/// Multi-protocol server (TCP + UDP + DNS simultaneously).
#[derive(Parser, Debug)]
pub struct MultiArgs {
    /// TCP listen port.
    #[arg(long, default_value = "9000")]
    pub tcp_port: u16,

    /// Do not serve TCP.
    #[arg(long, conflicts_with = "tcp_port")]
    pub no_tcp: bool,

    /// UDP listen port.
    #[arg(long, default_value = "9001")]
    pub udp_port: u16,

    /// Do not serve UDP.
    #[arg(long, conflicts_with = "udp_port")]
    pub no_udp: bool,

    /// DNS listen port. DNS is served only if this is given.
    #[arg(long)]
    pub dns_port: Option<u16>,

    /// Maximum simultaneous TCP connections (0 = unlimited).
    #[arg(long, default_value = "10000")]
    pub max_connections: usize,

    /// Fraction of TCP reads after which to sample getsockopt(TCP_INFO) (0.0–1.0).
    #[arg(long, default_value = "0.0", value_parser = parse_sample_rate, allow_negative_numbers = true)]
    pub tcp_health_sample_rate: f64,

    /// Connected UDP idle timeout in seconds. 0 = disabled.
    #[arg(long, default_value = "30")]
    pub udp_idle_timeout: u32,

    /// UDP send rate limit in bytes/sec per client. 0 = unlimited.
    #[arg(long, default_value = "0")]
    pub udp_pacing_bps: u64,

    /// Delay in microseconds before each UDP echo response. 0 = none.
    #[arg(long, default_value = "0")]
    pub udp_latency_us: u64,

    /// UDP response drop rate per 10000. 0 = no drops.
    #[arg(long, default_value = "0")]
    pub udp_drop_rate: u32,

    #[command(flatten)]
    pub common: CommonArgs,
}

// ---------------------------------------------------------------------------
// Top-level CLI with subcommands
// ---------------------------------------------------------------------------

#[derive(Parser)]
#[command(
    name = "netanvil-test-server",
    about = "Multi-protocol test server (TCP + UDP + DNS, compio-based)\n\n\
             Use subcommands for single-protocol mode, or create symlinks\n\
             named netanvil-tcp-echo / netanvil-udp-echo / netanvil-dns-echo."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// TCP test server (RR, CRR, echo, sink, source, bidir modes)
    Tcp(TcpArgs),
    /// UDP echo server with optional pacing, latency, and drop injection
    Udp(UdpArgs),
    /// DNS authoritative echo server
    Dns(DnsArgs),
    /// Multi-protocol server (TCP + UDP + DNS simultaneously)
    Multi(MultiArgs),
}

/// Read a command line, the first element of which is the name of the program.
/// Under the name of a single protocol, such as `netanvil-tcp-echo`, the program
/// takes the options of that protocol without a subcommand.
pub fn parse<I, T>(args: I) -> Result<Command, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let name = args
        .first()
        .and_then(|p| Path::new(p).file_name())
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let is = |protocol: &str| {
        name.contains(&format!("{protocol}-echo")) || name.contains(&format!("{protocol}_echo"))
    };
    let command = if is("tcp") {
        Command::Tcp(TcpArgs::try_parse_from(args)?)
    } else if is("udp") {
        Command::Udp(UdpArgs::try_parse_from(args)?)
    } else if is("dns") {
        Command::Dns(DnsArgs::try_parse_from(args)?)
    } else {
        Cli::try_parse_from(args)?.command
    };
    if let Command::Multi(multi) = &command {
        if multi.no_tcp && multi.no_udp && multi.dns_port.is_none() {
            return Err(Cli::command().error(
                ErrorKind::MissingRequiredArgument,
                "nothing is turned on: leave out --no-tcp or --no-udp, or give --dns-port",
            ));
        }
    }
    Ok(command)
}

/// The parser of the program, for checks of its documentation.
pub fn command() -> clap::Command {
    Cli::command()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(args: &[&str]) -> Result<Command, clap::Error> {
        parse(std::iter::once("netanvil-test-server").chain(args.iter().copied()))
    }

    fn multi(args: &[&str]) -> MultiArgs {
        match line(&[&["multi"], args].concat()) {
            Ok(Command::Multi(multi)) => multi,
            Ok(_) => panic!("{args:?}: not the multi command"),
            Err(e) => panic!("{args:?}: {e}"),
        }
    }

    fn error(args: &[&str]) -> clap::Error {
        match line(args) {
            Ok(_) => panic!("{args:?} was accepted"),
            Err(e) => e,
        }
    }

    #[test]
    fn a_sample_rate_is_a_fraction() {
        for command in ["tcp", "multi"] {
            for value in ["0", "0.5", "1"] {
                assert!(line(&[command, "--tcp-health-sample-rate", value]).is_ok());
            }
            for value in ["1.5", "-0.1", "NaN", "inf"] {
                let e = error(&[command, "--tcp-health-sample-rate", value]);
                assert_eq!(e.kind(), ErrorKind::ValueValidation, "{value}");
                let message = e.to_string();
                assert!(message.contains("must be between 0.0 and 1.0"), "{message}");
            }
        }
    }

    #[test]
    fn report_takes_the_listed_values() {
        for (value, mode) in [
            ("none", ReportMode::None),
            ("text", ReportMode::Text),
            ("json", ReportMode::Json),
            ("prometheus:9090", ReportMode::Prometheus { port: 9090 }),
        ] {
            assert_eq!(multi(&["--report", value]).common.report, mode, "{value}");
        }
        assert_eq!(multi(&[]).common.report, ReportMode::None);
    }

    #[test]
    fn report_rejects_other_values_and_lists_the_possible_ones() {
        for value in ["txt", "prometheus", "prometheus:", "prometheus:70000"] {
            let e = error(&["tcp", "--report", value]);
            assert_eq!(e.kind(), ErrorKind::InvalidValue, "{value}");
            let message = e.to_string();
            assert!(message.contains(value), "{message}");
            assert!(
                message.contains("none, text, json, prometheus:PORT"),
                "{message}"
            );
        }
    }

    #[test]
    fn multi_serves_tcp_and_udp_on_their_ports_unless_turned_off() {
        let args = multi(&[]);
        assert_eq!((args.tcp_port, args.no_tcp), (9000, false));
        assert_eq!((args.udp_port, args.no_udp), (9001, false));
        assert_eq!(args.dns_port, None);

        assert!(multi(&["--no-tcp"]).no_tcp);
        assert!(multi(&["--no-udp"]).no_udp);
        multi(&["--no-tcp", "--no-udp", "--dns-port", "5353"]);
    }

    #[test]
    fn multi_rejects_nothing_turned_on_and_a_port_for_what_is_off() {
        let e = error(&["multi", "--no-tcp", "--no-udp"]);
        assert!(e.to_string().contains("nothing is turned on"), "{e}");
        for args in [["--no-tcp", "--tcp-port"], ["--no-udp", "--udp-port"]] {
            let e = error(&["multi", args[0], args[1], "7000"]);
            assert_eq!(e.kind(), ErrorKind::ArgumentConflict, "{args:?}");
        }
    }
}
