//! The command line of `netanvil-test-server`. It is part of the library so that
//! tests can check the examples in the documentation against it.

use std::ffi::OsString;
use std::path::Path;

use clap::{CommandFactory, Parser};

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

    /// Metrics reporting mode: none, text (iperf3-style), json,
    /// or prometheus:PORT (e.g. prometheus:9090).
    #[arg(long, default_value = "none")]
    pub report: String,

    /// Metrics reporting interval in seconds.
    #[arg(long, default_value = "1.0")]
    pub report_interval: f64,
}

// ---------------------------------------------------------------------------
// Per-protocol subcommand args
// ---------------------------------------------------------------------------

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

    /// Fraction of TCP reads to piggyback with getsockopt(TCP_INFO) (0.0–1.0).
    /// 0.0 = disabled. Requires kernel >= 6.7.
    #[arg(long, default_value = "0.0")]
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
    /// TCP listen port. Omit to disable TCP.
    #[arg(long, default_value = "9000")]
    pub tcp_port: Option<u16>,

    /// UDP listen port. Omit to disable UDP.
    #[arg(long, default_value = "9001")]
    pub udp_port: Option<u16>,

    /// DNS listen port. Omit to disable DNS.
    #[arg(long)]
    pub dns_port: Option<u16>,

    /// Maximum simultaneous TCP connections (0 = unlimited).
    #[arg(long, default_value = "10000")]
    pub max_connections: usize,

    /// Fraction of TCP reads to piggyback with getsockopt(TCP_INFO) (0.0–1.0).
    #[arg(long, default_value = "0.0")]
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
    Ok(if is("tcp") {
        Command::Tcp(TcpArgs::try_parse_from(args)?)
    } else if is("udp") {
        Command::Udp(UdpArgs::try_parse_from(args)?)
    } else if is("dns") {
        Command::Dns(DnsArgs::try_parse_from(args)?)
    } else {
        Cli::try_parse_from(args)?.command
    })
}

/// The parser of the program, for checks of its documentation.
pub fn command() -> clap::Command {
    Cli::command()
}
