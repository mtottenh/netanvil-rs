//! The options that describe a test, for `test` as well as for `leader`.
//!
//! They are turned into the same [`TestConfig`] that a leader daemon accepts. See
//! `docs/architecture.md`, "Test options". A test in this module goes through
//! all options and all fields to find those that have no counterpart.

use std::ffi::OsString;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use clap::parser::ValueSource;
use clap::ArgMatches;

use netanvil_runner::MAX_SOCKETS;
use netanvil_types::kinds::{enumerate, is_encrypted, ProtocolFacts};
use netanvil_types::parse::{format_duration, parse_duration};
use netanvil_types::{
    ConnectionConfig, Criterion, DnsProtocolConfig, DnsQueryType, EventLogOutput,
    HttpProtocolConfig, MetricsSource, PluginConfig, PluginLimits, PluginType, Protocol,
    ProtocolConfig, RedisProtocolConfig, RequestBody, ResponseSignalConfig, SchedulerConfig,
    Secret, TcpFraming, TcpProtocolConfig, TcpTestMode, TestConfig, UdpMatching, UdpProtocolConfig,
    ValueDistribution, CONTROL_INTERVALS,
};

use crate::parsing::{
    detect_plugin_type, distribution, parse_header, parse_response_signal, parse_scheduler,
};
use crate::rate_args::{RateArgs, RateMode};
use crate::target_args::{ConnectionArgs, HttpClientArgs, LimitArgs};

const REDIS_PASSWORD: &str = "NETANVIL_REDIS_PASSWORD";

/// Queried if nothing else is given.
const DNS_DOMAIN: &str = "example.com";

fn help_for_url() -> String {
    let schemes = Protocol::all_schemes();
    format!("Target URLs: {schemes}. Requests go to each in turn. Repeatable")
}

fn help_for_plugin() -> String {
    let extensions = PluginType::ALL.iter().filter_map(|t| t.facts().extension);
    let extensions: Vec<_> = extensions.map(|e| format!(".{e}")).collect();
    format!("Path to a plugin ({})", extensions.join(", "))
}

fn help_for_plugin_type() -> String {
    let types = PluginType::ALL.iter().map(|t| t.facts());
    let types: Vec<_> = types
        .map(|t| format!("\"{}\" ({})", t.name, t.summary))
        .collect();
    let types = types.join(", ");
    format!("Plugin type: {types}, or \"auto\" for that of the file extension")
}

/// Where the defaults of options come from that have one in the configuration.
fn defaults() -> TestConfig {
    TestConfig::default()
}

/// A default that depends on the protocol: `30s for HTTP, 5s for UDP and DNS`.
/// Without those for which `value` returns `None`.
pub fn default_by_protocol(value: impl Fn(&ProtocolFacts) -> Option<String>) -> String {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for facts in Protocol::ALL.iter().map(|p| p.facts()) {
        let Some(value) = value(facts) else { continue };
        let title = facts.title.to_string();
        match groups.iter_mut().find(|(known, _)| *known == value) {
            Some((_, titles)) => titles.push(title),
            None => groups.push((value, vec![title])),
        }
    }
    let groups = groups.iter();
    let groups: Vec<_> = groups
        .map(|(value, titles)| format!("{value} for {}", enumerate(titles, "and")))
        .collect();
    groups.join(", ")
}

/// The longest of the limits.
fn up_to(limits: RangeInclusive<Duration>) -> String {
    format_duration(*limits.end())
}

fn help_for_plugin_load_timeout() -> String {
    let most = up_to(PluginLimits::LOAD_TIMEOUT);
    format!("Time that loading the plugin and its init function may take, at most {most}")
}

fn help_for_plugin_call_timeout() -> String {
    let most = up_to(PluginLimits::CALL_TIMEOUT);
    format!(
        "Time that a single call of a plugin function may take, at most {most}. A request whose \
         generation takes longer is not sent"
    )
}

fn help_for_plugin_memory() -> String {
    let (least, most) = PluginLimits::MEMORY_MB.into_inner();
    format!("Memory in MiB for each instance of the plugin (one per core), {least} to {most}")
}

fn help_for_udp_max_sockets() -> String {
    format!(
        "Maximum number of sockets per core for replies with raw matching [default: the core's \
         share of half the open files limit or of nine tenths of the local ports, at most {MAX_SOCKETS}]"
    )
}

fn help_for_redis_command() -> String {
    let default = RedisProtocolConfig::default().command;
    format!("Command to send [default: {default}]")
}

fn help_for_dns_domains() -> String {
    format!("Comma-separated domain names to query [default: {DNS_DOMAIN}]")
}

fn help_for_drain_timeout() -> String {
    let most = format_duration(TestConfig::MAX_DEFAULT_DRAIN_TIMEOUT);
    format!(
        "How long to wait for in-flight requests at the end of the test [default: slightly more \
         than --timeout, at most {most}]"
    )
}

fn help_for_control_interval() -> String {
    let (least, most) = CONTROL_INTERVALS.into_inner();
    let (least, most) = (format_duration(least), format_duration(most));
    format!("How often the rate is adjusted, from {least} to {most}")
}

#[derive(clap::Args)]
pub struct TestArgs {
    #[arg(long, required_unless_present = "plugin", num_args = 1..)]
    #[arg(help = help_for_url())]
    url: Vec<String>,

    /// Test duration (e.g. "10s", "1m", "500ms")
    #[arg(long, value_parser = parse_duration)]
    #[arg(default_value = format_duration(defaults().duration))]
    duration: Duration,

    /// Number of worker cores of each node (0 = auto-detect)
    #[arg(long, default_value_t = defaults().cores)]
    cores: usize,

    /// Never poll while waiting for the next request. That saves CPU time, but
    /// requests start later, by the time it takes to wake up
    #[arg(long)]
    no_spin: bool,

    /// Intervals between requests: "constant", "poisson", or "poisson:SEED" for
    /// the same intervals in every test
    #[arg(long, default_value = "constant", value_parser = parse_scheduler)]
    scheduler: SchedulerConfig,

    #[command(flatten)]
    plugin: PluginArgs,

    #[command(flatten)]
    rate: RateArgs,

    #[command(flatten)]
    http: HttpArgs,

    #[command(flatten)]
    payload: PayloadArgs,

    #[command(flatten)]
    replies: ReplyArgs,

    #[command(flatten)]
    tcp: TcpArgs,

    #[command(flatten)]
    udp: UdpArgs,

    #[command(flatten)]
    dns: DnsArgs,

    #[command(flatten)]
    redis: RedisArgs,

    #[command(flatten)]
    limits: LimitArgs,

    #[command(flatten)]
    connections: ConnectionArgs,

    #[command(flatten)]
    client: HttpClientArgs,

    #[command(flatten)]
    course: CourseArgs,

    #[command(flatten)]
    records: RecordArgs,
}

#[derive(clap::Args)]
#[command(next_help_heading = "Plugin that generates the requests")]
struct PluginArgs {
    #[arg(long, value_name = "PATH", help = help_for_plugin())]
    plugin: Option<String>,

    #[arg(long, value_name = "TYPE", default_value = "auto")]
    #[arg(help = help_for_plugin_type())]
    plugin_type: String,

    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    #[arg(help = help_for_plugin_load_timeout())]
    #[arg(default_value = format_duration(PluginLimits::default().load_timeout))]
    plugin_load_timeout: Duration,

    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    #[arg(help = help_for_plugin_call_timeout())]
    #[arg(default_value = format_duration(PluginLimits::default().call_timeout))]
    plugin_call_timeout: Duration,

    #[arg(long, value_name = "MIB", help = help_for_plugin_memory())]
    #[arg(default_value_t = PluginLimits::default().memory_mb)]
    plugin_memory: u32,
}

#[derive(clap::Args)]
#[command(next_help_heading = "HTTP requests")]
struct HttpArgs {
    /// HTTP method, usually in upper case
    #[arg(long, default_value = HttpProtocolConfig::default().method)]
    method: String,

    /// Add a header to every request (format: "Name: Value"). Repeatable.
    #[arg(long, short = 'H', num_args = 1, value_parser = parse_header)]
    header: Vec<(String, String)>,

    /// HTTP status codes >= this value count as errors (0 = transport errors only)
    #[arg(long, default_value_t = HttpProtocolConfig::default().error_threshold)]
    error_threshold: u16,

    /// Read a number from a response header, for the rate controller to use as
    /// external:Header-Name. "Header-Name:max" and ":last" select one of
    /// several responses, the default is ":mean". Repeatable
    #[arg(long, num_args = 1, value_parser = parse_response_signal)]
    response_signal: Vec<ResponseSignalConfig>,

    /// Count the values of this response header. Repeatable
    #[arg(long, num_args = 1, value_name = "NAME")]
    track_header: Vec<String>,

    /// Compare response bodies with their Content-MD5 header
    #[arg(long)]
    check_md5: bool,

    /// Fraction of HTTP socket reads after which to sample the connection
    /// (0.0-1.0): the CPU that received the data (SO_INCOMING_CPU) and the
    /// state of the TCP connection (TCP_INFO)
    #[arg(long, default_value = "0.0")]
    health_sample_rate: f64,
}

#[derive(clap::Args)]
#[command(next_help_heading = "Payload of HTTP, TCP and UDP requests")]
struct PayloadArgs {
    /// Payload as text. For TCP and UDP, \r, \n and \t stand for the control
    /// characters
    #[arg(long, group = "any_payload")]
    payload: Option<String>,

    /// Payload as hexadecimal digits
    #[arg(long, group = "any_payload")]
    payload_hex: Option<String>,

    /// File with the payload
    #[arg(long, group = "any_payload")]
    payload_file: Option<PathBuf>,
}

#[derive(clap::Args)]
#[command(next_help_heading = "Payload of HTTP, TCP and UDP requests")]
struct ReplyArgs {
    /// Don't wait for a response of a TCP or UDP server
    #[arg(long)]
    no_response: bool,
}

#[derive(clap::Args)]
#[command(next_help_heading = "TCP requests")]
struct TcpArgs {
    /// TCP framing: "raw", "length-prefix:1|2|4", "delimiter", "fixed:N"
    #[arg(long, default_value = "raw")]
    framing: String,

    /// Delimiter for TCP delimiter framing
    #[arg(long, default_value = r"\r\n")]
    delimiter: String,

    /// Largest response of a TCP server, for length-prefix and delimiter framing
    #[arg(long, value_name = "N", default_value_t = TcpProtocolConfig::default().max_response_bytes)]
    max_response_bytes: usize,

    /// How data flows over TCP: "echo", "rr", "crr", "stream", "maerts" or
    /// "bidir"
    #[arg(long, default_value = "echo")]
    mode: TcpTestMode,

    /// Bytes per request, for all modes but echo and maerts. A number, or a
    /// distribution: "fixed:1200", "uniform:200,1500", "normal:800,200",
    /// "weighted:200@30,1200@50,1500@20" [default: the size of the payload, or
    /// 65535 for stream and bidir without a payload]
    #[arg(long, value_parser = distribution::<u16>)]
    request_size: Option<ValueDistribution<u16>>,

    /// Bytes per response, for all modes but echo and stream, like
    /// --request-size [default: the request size, or 65535 for maerts]
    #[arg(long, value_parser = distribution::<u32>)]
    response_size: Option<ValueDistribution<u32>>,

    /// Microseconds that a netanvil TCP test server waits before each response
    #[arg(long)]
    latency_us: Option<u32>,

    /// Of 10,000 responses, how many a netanvil TCP test server cuts short
    #[arg(long)]
    error_rate: Option<u32>,

    /// Was never used, so the error says what to use.
    #[arg(long, hide = true, value_parser = removed_chunk_size)]
    #[allow(dead_code)]
    chunk_size: Option<std::convert::Infallible>,
}

fn removed_chunk_size(_: &str) -> Result<std::convert::Infallible, String> {
    Err(
        "this option was removed, as it had no effect: use --request-size for the modes stream \
         and bidir, and --response-size for maerts"
            .into(),
    )
}

#[derive(clap::Args)]
#[command(next_help_heading = "Replies over UDP")]
struct UdpArgs {
    /// How replies are matched to requests: "raw" (one socket per request in
    /// flight) or "sequenced" (datagrams start with an 8-byte sequence number
    /// that the server has to return, as an echo server does)
    #[arg(long, default_value = "raw")]
    udp_matching: UdpMatching,

    #[arg(long, value_name = "N", help = help_for_udp_max_sockets())]
    udp_max_sockets: Option<usize>,

    /// When too many requests wait for replies, those that have waited this
    /// long may be given up (e.g. "500ms")
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    #[arg(default_value = format_duration(UdpProtocolConfig::default().loss_timeout))]
    udp_loss_timeout: Duration,
}

#[derive(clap::Args)]
#[command(next_help_heading = "DNS queries")]
struct DnsArgs {
    #[arg(long, value_delimiter = ',', help = help_for_dns_domains())]
    dns_domains: Vec<String>,

    /// DNS query type: A, AAAA, MX, CNAME, TXT, NS, SOA, PTR, SRV, ANY
    #[arg(long, default_value = "A")]
    dns_query_type: DnsQueryType,

    /// Do not ask the server to query others
    #[arg(long)]
    dns_no_recursion: bool,
}

#[derive(clap::Args)]
#[command(next_help_heading = "Redis commands")]
struct RedisArgs {
    #[arg(long, help = help_for_redis_command())]
    redis_command: Option<String>,

    /// Argument of the command. Repeat it for each argument
    #[arg(
        long,
        num_args = 1,
        requires = "redis_command",
        allow_hyphen_values = true
    )]
    redis_arg: Vec<String>,

    /// Number of the database to select
    #[arg(long)]
    redis_db: Option<u16>,

    /// File with the password. Without it, the environment variable
    /// NETANVIL_REDIS_PASSWORD is used if it is set.
    #[arg(long, value_name = "PATH")]
    redis_password_file: Option<PathBuf>,
}

#[derive(clap::Args)]
#[command(next_help_heading = "End and result of the test")]
struct CourseArgs {
    /// Fail with exit code 3 unless the final result meets this criterion, for
    /// example "latency-p99 < 200" (milliseconds), "error-rate <= 1" (percent)
    /// or "rps >= 900". Repeatable
    #[arg(long, num_args = 1, value_name = "CRITERION")]
    require: Vec<Criterion>,

    /// Time at the beginning that does not count towards the result
    #[arg(long, value_parser = parse_duration)]
    warmup: Option<Duration>,

    /// Stop after this many requests
    #[arg(long, value_name = "N")]
    max_requests: Option<u64>,

    /// Stop after this many errors
    #[arg(long, value_name = "N")]
    max_errors: Option<u64>,

    /// Stop after this many failed attempts to connect
    #[arg(long, value_name = "N")]
    max_refused: Option<u64>,

    /// Stop after receiving this many bytes
    #[arg(long, value_name = "N")]
    max_bytes: Option<u64>,

    #[arg(long, value_parser = parse_duration, help = help_for_drain_timeout())]
    drain_timeout: Option<Duration>,

    #[arg(long, value_parser = parse_duration, help = help_for_control_interval())]
    #[arg(default_value = format_duration(defaults().control_interval))]
    control_interval: Duration,
}

#[derive(clap::Args)]
#[command(next_help_heading = "Signals and logs")]
struct RecordArgs {
    /// URL that returns a JSON object with a signal for the rate controller. It
    /// is polled by this command, not by agents
    #[arg(long, value_name = "URL", requires = "external_metrics_field")]
    external_metrics_url: Option<String>,

    /// Field of that object, for the rate controller to use as external:FIELD
    #[arg(long, value_name = "FIELD", requires = "external_metrics_url")]
    external_metrics_field: Option<String>,

    /// Directory for a log of all requests (Arrow IPC, one file per core), which
    /// must not have one yet. For a distributed test, the name of a new
    /// directory in the --artifact-dir of each agent
    #[arg(long)]
    event_log_dir: Option<String>,

    /// Fraction of requests to include in the event log (0.0-1.0)
    #[arg(long, default_value = "1.0")]
    event_sample_rate: f64,

    /// Record the decisions of the adaptive rate controller to a JSONL file
    #[arg(long)]
    control_trace: Option<String>,
}

/// When an option has an effect.
#[derive(Clone, Copy)]
enum For {
    Mode(RateMode),
    /// Not with a plugin, which generates what the option describes.
    Native,
    /// Together with another one that has this value.
    With(&'static str, &'static str),
    /// Together with another one.
    Together(&'static str),
    /// Not together with this switch.
    Without(&'static str),
    /// Not for the other modes, if the target is a TCP server.
    TcpModes(&'static [TcpTestMode]),
    /// A target with TLS, or a plugin that may choose one.
    Https,
}

/// Options that only some protocols have.
#[derive(Clone, Copy, PartialEq)]
enum Group {
    Http,
    Payload,
    Replies,
    Tcp,
    Udp,
    Dns,
    Redis,
    Connections,
}

impl Group {
    /// Those that a protocol has. An option of any other one is refused.
    fn all_of(protocol: Protocol) -> &'static [Self] {
        match protocol {
            Protocol::Http => &[Self::Http, Self::Payload, Self::Connections],
            Protocol::Tcp => &[Self::Tcp, Self::Payload, Self::Replies, Self::Connections],
            Protocol::Udp => &[Self::Udp, Self::Payload, Self::Replies],
            Protocol::Dns => &[Self::Dns],
            Protocol::Redis => &[Self::Redis, Self::Connections],
        }
    }

    fn protocols(self) -> Vec<Protocol> {
        let all = Protocol::ALL.iter().copied();
        all.filter(|p| Self::all_of(*p).contains(&self)).collect()
    }

    fn has(self, id: &str) -> bool {
        fn has<T: clap::Args>(id: &str) -> bool {
            let command = T::augment_args(clap::Command::new(""));
            let mut options = command.get_arguments();
            options.any(|option| option.get_id() == id)
        }
        match self {
            Self::Http => has::<HttpArgs>(id) || has::<HttpClientArgs>(id),
            Self::Payload => has::<PayloadArgs>(id),
            Self::Replies => has::<ReplyArgs>(id),
            Self::Tcp => has::<TcpArgs>(id),
            Self::Udp => has::<UdpArgs>(id),
            Self::Dns => has::<DnsArgs>(id),
            Self::Redis => has::<RedisArgs>(id),
            Self::Connections => has::<ConnectionArgs>(id),
        }
    }

    /// The one with this option, unless all protocols have it.
    fn with(id: &str) -> Option<Self> {
        let all = Protocol::ALL.iter().flat_map(|p| Self::all_of(*p));
        all.copied().find(|group| group.has(id))
    }
}

/// What restricts the options besides the protocol. Those that are missing here always
/// have an effect on their protocols, or are checked by clap or [`TestConfig::validate`].
///
/// [`TestConfig::validate`]: netanvil_types::TestConfig::validate
const RULES: &[(For, &[&str])] = &[
    (
        For::Https,
        &[
            "target_ca",
            "target_cert",
            "target_key",
            "target_sni",
            "target_insecure",
            "target_ciphers",
            "target_no_resumption",
        ],
    ),
    // Whether the connection was refused shows in the reply.
    (
        For::TcpModes(&[
            TcpTestMode::Echo,
            TcpTestMode::RR,
            TcpTestMode::CRR,
            TcpTestMode::Source,
        ]),
        &["tcp_fast_open"],
    ),
    (For::Without("no_response"), &["tcp_fast_open"]),
    (
        For::TcpModes(&[TcpTestMode::Echo]),
        &["framing", "delimiter", "max_response_bytes", "no_response"],
    ),
    (
        For::TcpModes(&[
            TcpTestMode::Echo,
            TcpTestMode::RR,
            TcpTestMode::CRR,
            TcpTestMode::Sink,
            TcpTestMode::Bidir,
        ]),
        &["payload", "payload_hex", "payload_file"],
    ),
    (
        For::TcpModes(&[
            TcpTestMode::RR,
            TcpTestMode::CRR,
            TcpTestMode::Sink,
            TcpTestMode::Bidir,
        ]),
        &["request_size"],
    ),
    (
        For::TcpModes(&[
            TcpTestMode::RR,
            TcpTestMode::CRR,
            TcpTestMode::Source,
            TcpTestMode::Bidir,
        ]),
        &["response_size"],
    ),
    (
        For::TcpModes(&[TcpTestMode::RR, TcpTestMode::CRR, TcpTestMode::Source]),
        &["latency_us"],
    ),
    (
        For::TcpModes(&[TcpTestMode::RR, TcpTestMode::CRR]),
        &["error_rate"],
    ),
    // The mode crr is all about new connections.
    (
        For::TcpModes(&[
            TcpTestMode::Echo,
            TcpTestMode::RR,
            TcpTestMode::Sink,
            TcpTestMode::Source,
            TcpTestMode::Bidir,
        ]),
        &["connection_policy", "persistent_ratio", "conn_lifetime"],
    ),
    (For::Together("event_log_dir"), &["event_sample_rate"]),
    (
        For::Together("plugin"),
        &[
            "plugin_type",
            "plugin_load_timeout",
            "plugin_call_timeout",
            "plugin_memory",
        ],
    ),
    (
        For::Native,
        &["method", "dns_domains", "redis_command", "redis_arg"],
    ),
    (
        For::With("connection_policy", "mixed"),
        &["persistent_ratio", "conn_lifetime"],
    ),
    (For::With("framing", "delimiter"), &["delimiter"]),
    // Without a reply to wait for, there is no socket to wait with.
    (
        For::Without("no_response"),
        &["udp_max_sockets", "udp_loss_timeout"],
    ),
    (For::With("udp_matching", "raw"), &["udp_max_sockets"]),
    (For::Mode(RateMode::Step), &["steps"]),
    (
        For::Mode(RateMode::Adaptive),
        &[
            "min_rps",
            "max_rps",
            "latency_limit",
            "error_rate_limit",
            "limit",
            "latency_setpoint",
            "setpoint",
            "gains",
            "autotune_duration",
            "additive_increase",
            "ramp_warmup",
            "ramp_multiplier",
            "ramp_max_errors",
            "baseline_floor",
            "rate_config",
            "control_trace",
        ],
    ),
];

/// Those that `--rate-config` takes the place of.
fn part_of_rate_config(id: &str) -> bool {
    let only_adaptive = RULES
        .iter()
        .filter(|(rule, _)| matches!(rule, For::Mode(RateMode::Adaptive)))
        .any(|(_, ids)| ids.contains(&id));
    id == "rps" || only_adaptive && !["rate_config", "control_trace"].contains(&id)
}

/// Whether an option was given that changes something. A script may well write
/// out a default.
fn differs_from_default(command: &clap::Command, given: &ArgMatches, id: &str) -> bool {
    if given.value_source(id) != Some(ValueSource::CommandLine) {
        return false;
    }
    let option = command.get_arguments().find(|arg| arg.get_id() == id);
    let mut defaults = option
        .map_or(&[][..], |arg| arg.get_default_values())
        .iter();
    let same = |value: &std::ffi::OsStr| {
        let (value, default) = (value.to_string_lossy(), defaults.next());
        let Some(default) = default.map(|d| d.to_string_lossy()) else {
            return false;
        };
        let number = |s: &str| s.parse::<f64>().ok();
        let duration = |s: &str| parse_duration(s).ok();
        value.eq_ignore_ascii_case(&default)
            || number(&value).is_some_and(|n| number(&default) == Some(n))
            || duration(&value).is_some_and(|d| duration(&default) == Some(d))
    };
    !given.get_raw(id).is_some_and(|mut values| values.all(same))
}

/// Fail if an option was given that would be ignored.
fn check_effects(args: &TestArgs, given: &ArgMatches, protocol: Protocol) -> Result<()> {
    let command = <TestArgs as clap::Args>::augment_args(clap::Command::new(""));
    let is_given = |id: &str| differs_from_default(&command, given, id);
    let mode = args.rate.rate_mode;
    let plugin_type = args.plugin.kind()?;
    let has_plugin = plugin_type.is_some();
    let flag = |id: &str| format!("--{}", id.replace('_', "-"));
    let allowed = Group::all_of(protocol);
    for id in given.ids().map(|id| id.as_str()) {
        let group = Group::with(id).filter(|group| !allowed.contains(group));
        if let Some(group) = group.filter(|_| is_given(id)) {
            let names = Protocol::names(&group.protocols());
            bail!(
                "{} is only for {names}, but the target is {protocol}",
                flag(id)
            );
        }
    }
    for (rule, ids) in RULES {
        let problem = match rule {
            For::Native if has_plugin => {
                "has no effect with a plugin, which generates the requests".into()
            }
            For::Mode(needed) if *needed != mode => {
                format!("has no effect without --rate-mode {}", needed.name())
            }
            For::Https if !has_plugin && !args.url.iter().any(|url| is_encrypted(url)) => {
                "is only for https:// targets".into()
            }
            For::TcpModes(modes)
                if protocol == Protocol::Tcp && !modes.contains(&args.tcp.mode) =>
            {
                format!("has no effect with --mode {}", raw(given, "mode"))
            }
            For::Together(id) if given.value_source(id).is_none() => {
                format!("has no effect without {}", flag(id))
            }
            For::Without(id) if given.get_flag(id) => {
                format!("has no effect together with {}", flag(id))
            }
            For::With(id, value) if !raw(given, id).eq_ignore_ascii_case(value) => {
                format!("has no effect without {} {value}", flag(id))
            }
            _ => continue,
        };
        if let Some(id) = ids.iter().find(|id| is_given(id)) {
            bail!("{} {problem}", flag(id));
        }
    }
    if let Some(kind) = plugin_type.filter(|kind| !kind.facts().generates_requests) {
        ensure!(
            !is_given("plugin_call_timeout"),
            "--plugin-call-timeout has no effect with a {kind} plugin, which is only called when \
             it is loaded"
        );
    }
    if mode == RateMode::Step && is_given("rps") {
        bail!("--rps has no effect with --rate-mode step, where --steps has the rates");
    }
    if is_given("rate_config") {
        let ids = given.ids().map(|id| id.as_str());
        if let Some(id) = ids
            .filter(|id| part_of_rate_config(id))
            .find(|id| is_given(id))
        {
            bail!("{} has no effect together with --rate-config", flag(id));
        }
    }
    // A limit of one's own takes the place of the automatic one.
    let (limits_latency, limits_errors) = args.rate.limited();
    let replaced = [
        (limits_latency, "ramp_multiplier"),
        (limits_latency, "baseline_floor"),
        (limits_errors, "ramp_max_errors"),
    ];
    for (is_replaced, id) in replaced {
        if is_replaced && is_given(id) {
            bail!("{} has no effect together with such a --limit", flag(id));
        }
    }
    let ignored_with = [
        ("ramp_max_errors", "error_rate_limit"),
        ("ramp_multiplier", "latency_limit"),
        ("ramp_multiplier", "latency_setpoint"),
        ("ramp_multiplier", "setpoint"),
        ("baseline_floor", "latency_limit"),
        ("baseline_floor", "latency_setpoint"),
        ("baseline_floor", "setpoint"),
    ];
    for (ignored, other) in ignored_with {
        if is_given(ignored) && is_given(other) {
            bail!(
                "{} has no effect together with {}",
                flag(ignored),
                flag(other)
            );
        }
    }
    Ok(())
}

/// An option as it was written.
fn raw<'a>(given: &'a ArgMatches, id: &str) -> std::borrow::Cow<'a, str> {
    let raw = given.get_raw(id).and_then(|mut values| values.next());
    raw.unwrap_or_default().to_string_lossy()
}

impl TestArgs {
    /// Read all files and put everything into one configuration. `given` is what
    /// this was parsed from, to tell defaults from what the user asked for.
    pub fn into_config(self, given: &ArgMatches) -> Result<TestConfig> {
        self.build(given, std::env::var_os(REDIS_PASSWORD))
    }

    fn build(self, given: &ArgMatches, redis_password: Option<OsString>) -> Result<TestConfig> {
        let protocol = match self.url.first() {
            Some(target) => Protocol::from_target(target)?,
            // Then the plugin returns URLs.
            None => Protocol::Http,
        };
        check_effects(&self, given, protocol)?;
        crate::check_metrics_url(self.records.external_metrics_url.as_ref())?;
        let plugin = self.plugin.load()?;
        let has_plugin = plugin.is_some();
        // Others may leave out the payload, and then get this one.
        let kind = plugin.as_ref().map(|plugin| plugin.plugin_type);
        if let Some(kind) = kind.filter(|kind| kind.facts().always_sets_payload) {
            ensure!(
                !self.payload.is_given(),
                "a payload has no effect with a {kind} plugin, which always generates one"
            );
        }

        // clap makes sure that both are given or none.
        let external_metrics = self.records.external_metrics_url;
        let external_metrics = external_metrics
            .zip(self.records.external_metrics_field)
            .map(|(url, field)| MetricsSource { url, field });

        let options = match protocol {
            Protocol::Http => {
                let mut body = None;
                if self.payload.is_given() {
                    ensure!(
                        !has_plugin,
                        "a payload has no effect with a plugin, which generates the requests"
                    );
                    body = Some(RequestBody(self.payload.read(false)?));
                }
                let mut http = HttpProtocolConfig {
                    method: self.http.method,
                    headers: self.http.header,
                    body,
                    error_threshold: self.http.error_threshold,
                    response_signal_headers: self.http.response_signal,
                    tracked_response_headers: self.http.track_header,
                    check_md5: self.http.check_md5,
                    health_sample_rate: self.http.health_sample_rate,
                    connections: self.connections.build(),
                    ..Default::default()
                };
                self.client.apply(&mut http)?;
                ProtocolConfig::Http(http)
            }
            Protocol::Tcp => {
                let mode_name = raw(given, "mode");
                let payload = self.payload.read(true)?;
                let tcp = self.tcp.build(&mode_name, has_plugin, payload)?;
                ProtocolConfig::Tcp(TcpProtocolConfig {
                    expect_response: !self.replies.no_response,
                    connections: self.connections.build(),
                    ..tcp
                })
            }
            Protocol::Udp => ProtocolConfig::Udp(UdpProtocolConfig {
                payload: self.payload.read(true)?,
                expect_response: !self.replies.no_response,
                matching: self.udp.udp_matching,
                max_sockets: self.udp.udp_max_sockets,
                loss_timeout: self.udp.udp_loss_timeout,
            }),
            Protocol::Dns => ProtocolConfig::Dns(self.dns.build()),
            Protocol::Redis => {
                let connections = self.connections.build();
                ProtocolConfig::Redis(self.redis.build(redis_password, connections)?)
            }
        };

        Ok(TestConfig {
            targets: self.url,
            duration: self.duration,
            cores: self.cores,
            spin: !self.no_spin,
            scheduler: self.scheduler,
            rate: self.rate.build()?,
            timeout: self.limits.timeout,
            max_in_flight: self.limits.max_in_flight,
            protocol: options,
            plugin,
            criteria: self.course.require,
            warmup: self.course.warmup,
            max_requests: self.course.max_requests,
            max_errors: self.course.max_errors,
            max_refused: self.course.max_refused,
            max_bytes: self.course.max_bytes,
            drain_timeout: self.course.drain_timeout,
            control_interval: self.course.control_interval,
            external_metrics,
            event_log: self.records.event_log_dir.map(|output_dir| EventLogOutput {
                output_dir,
                sample_rate: self.records.event_sample_rate,
            }),
            control_trace: self.records.control_trace,
        })
    }
}

impl PluginArgs {
    fn kind(&self) -> Result<Option<PluginType>> {
        let path = self.plugin.as_deref();
        path.map(|path| detect_plugin_type(path, &self.plugin_type))
            .transpose()
    }

    /// Read the plugin into the form that is embedded in the configuration.
    fn load(&self) -> Result<Option<PluginConfig>> {
        let (Some(path), Some(plugin_type)) = (&self.plugin, self.kind()?) else {
            return Ok(None);
        };
        let source = std::fs::read(path).context(format!("failed to read plugin: {path}"))?;
        tracing::info!(plugin = %path, ?plugin_type, size = source.len(), "loaded plugin");
        Ok(Some(PluginConfig {
            plugin_type,
            source,
            limits: PluginLimits {
                load_timeout: self.plugin_load_timeout,
                call_timeout: self.plugin_call_timeout,
                memory_mb: self.plugin_memory,
            },
        }))
    }
}

impl PayloadArgs {
    fn is_given(&self) -> bool {
        self.payload.is_some() || self.payload_hex.is_some() || self.payload_file.is_some()
    }

    fn read(&self, unescape: bool) -> Result<Vec<u8>> {
        if let Some(text) = &self.payload {
            Ok(match unescape {
                true => text
                    .replace("\\r", "\r")
                    .replace("\\n", "\n")
                    .replace("\\t", "\t"),
                false => text.clone(),
            }
            .into_bytes())
        } else if let Some(hex) = &self.payload_hex {
            netanvil_types::parse::decode_hex(hex).context("invalid --payload-hex")
        } else if let Some(path) = &self.payload_file {
            std::fs::read(path)
                .with_context(|| format!("cannot read --payload-file {}", path.display()))
        } else {
            Ok(Vec::new())
        }
    }
}

impl TcpArgs {
    /// `mode_name` is what the user calls the mode.
    fn build(
        self,
        mode_name: &str,
        has_plugin: bool,
        payload: Vec<u8>,
    ) -> Result<TcpProtocolConfig> {
        let mode = self.mode;
        let framing = match self.framing.as_str() {
            "delimiter" => TcpFraming::Delimiter(
                netanvil_types::parse::unescape_bytes(&self.delimiter)
                    .context("invalid --delimiter")?,
            ),
            text => text.parse().context("invalid --framing")?,
        };
        let sends_chunks = matches!(mode, TcpTestMode::Sink | TcpTestMode::Bidir);
        let request_size = match self.request_size {
            Some(size) => size,
            // Without an effect.
            None if matches!(mode, TcpTestMode::Echo | TcpTestMode::Source) => {
                ValueDistribution::Fixed(0)
            }
            // As large as the payload that the plugin generates.
            None if has_plugin && payload.is_empty() => ValueDistribution::Fixed(0),
            None if sends_chunks && payload.is_empty() => ValueDistribution::Fixed(u16::MAX),
            None => ValueDistribution::Fixed(u16::try_from(payload.len()).with_context(|| {
                format!(
                    "payload is {} bytes, --mode {mode_name} allows at most {}",
                    payload.len(),
                    u16::MAX
                )
            })?),
        };
        let is_unknown = has_plugin && request_size.is_zero();
        let response_size = match (self.response_size, mode) {
            (Some(size), _) => size,
            (None, TcpTestMode::Echo | TcpTestMode::Sink) => ValueDistribution::Fixed(0),
            (None, TcpTestMode::Source) => ValueDistribution::Fixed(u16::MAX.into()),
            (None, TcpTestMode::Bidir) if is_unknown => ValueDistribution::Fixed(u16::MAX.into()),
            (None, TcpTestMode::RR | TcpTestMode::CRR) if is_unknown => bail!(
                "--mode {mode_name} with a plugin needs --response-size, or --request-size if both \
                 have the same size"
            ),
            (None, _) => request_size.clone().into(),
        };
        Ok(TcpProtocolConfig {
            mode,
            payload,
            framing,
            request_size,
            response_size,
            max_response_bytes: self.max_response_bytes,
            latency_us: self.latency_us,
            error_rate: self.error_rate,
            ..Default::default()
        })
    }
}

impl DnsArgs {
    fn build(self) -> DnsProtocolConfig {
        let domains = self.dns_domains.iter().map(|name| name.trim());
        let mut domains: Vec<_> = domains
            .filter(|name| !name.is_empty())
            .map(String::from)
            .collect();
        if self.dns_domains.is_empty() {
            domains.push(DNS_DOMAIN.into());
        }
        DnsProtocolConfig {
            domains,
            query_type: self.dns_query_type,
            recursion: !self.dns_no_recursion,
        }
    }
}

impl RedisArgs {
    fn build(
        self,
        from_environment: Option<OsString>,
        connections: ConnectionConfig,
    ) -> Result<RedisProtocolConfig> {
        let default = RedisProtocolConfig::default();
        Ok(RedisProtocolConfig {
            password: password(self.redis_password_file.as_deref(), from_environment)?,
            db: self.redis_db,
            command: self.redis_command.unwrap_or(default.command),
            args: self.redis_arg,
            connections,
        })
    }
}

/// Errors do not repeat anything of the password.
fn password(file: Option<&Path>, from_environment: Option<OsString>) -> Result<Option<Secret>> {
    let (source, text) = match (file, from_environment) {
        (Some(path), _) => {
            let source = format!("--redis-password-file {}", path.display());
            let text = std::fs::read(path).with_context(|| format!("cannot read {source}"))?;
            (source, String::from_utf8(text).ok())
        }
        (None, Some(value)) if value.is_empty() => return Ok(None),
        (None, Some(value)) => (REDIS_PASSWORD.into(), value.into_string().ok()),
        (None, None) => return Ok(None),
    };
    let text = text.with_context(|| format!("{source}: not text"))?;
    let password = text.trim_end_matches(['\r', '\n']);
    ensure!(!password.is_empty(), "{source}: the password is empty");
    ensure!(
        !password.contains(['\r', '\n']),
        "{source}: a password has only one line"
    );
    Ok(Some(password.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, FromArgMatches, Parser};
    use serde_json::Value;
    use std::collections::BTreeSet;

    #[derive(Parser)]
    struct Command {
        #[command(flatten)]
        test: TestArgs,
    }

    /// `args` are separated by spaces.
    fn parse(args: &str) -> Result<(TestConfig, ArgMatches)> {
        let args = std::iter::once("test").chain(args.split_whitespace());
        let given = Command::command().try_get_matches_from(args)?;
        let config = Command::from_arg_matches(&given)?
            .test
            .build(&given, None)?;
        // As it arrives at a leader daemon.
        let config: TestConfig = serde_json::from_str(&serde_json::to_string(&config)?)?;
        config.validate()?;
        Ok((config, given))
    }

    fn config(args: &str) -> TestConfig {
        parse(args).unwrap_or_else(|e| panic!("{args}: {e:#}")).0
    }

    fn error(args: &str) -> String {
        match parse(args) {
            Ok(_) => panic!("{args}: must be an error"),
            Err(e) => format!("{e:#}"),
        }
    }

    #[test]
    fn the_defaults_are_those_of_the_configuration() {
        for protocol in Protocol::ALL {
            let target = format!("{}://localhost:8080", protocol.name());
            // The only thing that a test needs.
            let (more, payload) = match protocol {
                Protocol::Tcp => ("--payload x", b"x".to_vec()),
                _ => ("", Vec::new()),
            };
            let expected = TestConfig {
                targets: vec![target.clone()],
                protocol: match protocol {
                    Protocol::Http => ProtocolConfig::Http(Default::default()),
                    Protocol::Tcp => ProtocolConfig::Tcp(TcpProtocolConfig {
                        payload,
                        ..Default::default()
                    }),
                    Protocol::Udp => ProtocolConfig::Udp(Default::default()),
                    // In a configuration, there have to be some.
                    Protocol::Dns => ProtocolConfig::Dns(DnsProtocolConfig {
                        domains: vec![DNS_DOMAIN.into()],
                        ..Default::default()
                    }),
                    Protocol::Redis => ProtocolConfig::Redis(Default::default()),
                },
                ..Default::default()
            };
            let config = config(&format!("--url {target} {more}"));
            assert_eq!(format!("{config:?}"), format!("{expected:?}"));
        }
        let dir = tempfile::tempdir().unwrap();
        let plugin = dir.path().join("plugin.lua");
        std::fs::write(&plugin, "-- nothing").unwrap();
        let plugin = config(&format!("--url http://a --plugin {}", plugin.display())).plugin;
        assert_eq!(plugin.unwrap().limits, PluginLimits::default());
    }

    #[test]
    fn a_default_can_depend_on_the_protocol() {
        let default = default_by_protocol(|p| p.credentials.map(|_| "some".into()));
        assert_eq!(default, "some for HTTP and Redis");
        let default = default_by_protocol(|p| Some(p.schemes[0].name.len().to_string()));
        assert_eq!(default, "4 for HTTP, 3 for TCP, UDP and DNS, 5 for Redis");
    }

    /// Two sets of arguments that differ in one option. In between is what they
    /// have in common.
    type Case = (&'static str, &'static str, &'static str);

    /// Every option has to be here, with an effect. `@NAME` is a file.
    const CASES: &[Case] = &[
        ("", "http://a", "http://a --url http://b"),
        ("", "http://a", "http://a --duration 5s"),
        ("", "http://a", "http://a --cores 3"),
        ("", "http://a", "http://a --no-spin"),
        ("", "http://a", "http://a --scheduler poisson:7"),
        ("", "http://a", "http://a --plugin @plugin.lua"),
        (
            "",
            "http://a --plugin @plugin.lua",
            "http://a --plugin @other.lua",
        ),
        (
            "--plugin @plugin.lua",
            "http://a",
            "http://a --plugin-type hybrid",
        ),
        (
            "--plugin @plugin.lua",
            "http://a",
            "http://a --plugin-load-timeout 5s",
        ),
        (
            "--plugin @plugin.lua",
            "http://a",
            "http://a --plugin-call-timeout 50ms",
        ),
        (
            "--plugin @plugin.lua",
            "http://a",
            "http://a --plugin-memory 64",
        ),
        // Rate.
        ("", "http://a", "http://a --rps 5"),
        ("", "http://a", "http://a --rate-mode adaptive"),
        (
            "--rate-mode step",
            "http://a --steps 0s:1",
            "http://a --steps 0s:2",
        ),
        ("--rate-mode adaptive", "http://a", "http://a --min-rps 5"),
        (
            "--rate-mode adaptive",
            "http://a",
            "http://a --max-rps 5000",
        ),
        (
            "--rate-mode adaptive",
            "http://a",
            "http://a --latency-limit 5",
        ),
        (
            "--rate-mode adaptive",
            "http://a",
            "http://a --error-rate-limit 2",
        ),
        ("--rate-mode adaptive", "http://a", "http://a --limit p99<5"),
        (
            "--rate-mode adaptive",
            "http://a",
            "http://a --latency-setpoint 5",
        ),
        (
            "--rate-mode adaptive",
            "http://a",
            "http://a --setpoint p90=5",
        ),
        (
            "--rate-mode adaptive --setpoint p90=5",
            "http://a",
            "http://a --gains 1,1,0",
        ),
        (
            "--rate-mode adaptive --setpoint p90=5",
            "http://a",
            "http://a --autotune-duration 1m",
        ),
        (
            "--rate-mode adaptive",
            "http://a",
            "http://a --additive-increase 5",
        ),
        (
            "--rate-mode adaptive",
            "http://a",
            "http://a --ramp-warmup 5s",
        ),
        (
            "--rate-mode adaptive",
            "http://a",
            "http://a --ramp-multiplier 2",
        ),
        (
            "--rate-mode adaptive",
            "http://a",
            "http://a --ramp-max-errors 2",
        ),
        (
            "--rate-mode adaptive",
            "http://a",
            "http://a --baseline-floor 2",
        ),
        (
            "--rate-mode adaptive",
            "http://a",
            "http://a --rate-config @rate.json",
        ),
        // HTTP requests.
        ("", "http://a", "http://a --method PUT"),
        ("", "http://a", "http://a --header X-A:1"),
        ("", "http://a", "http://a --error-threshold 500"),
        ("", "http://a", "http://a --response-signal X-A:max"),
        (
            "",
            "http://a --response-signal X-A",
            "http://a --response-signal X-B:max",
        ),
        ("", "http://a", "http://a --track-header X-A"),
        ("", "http://a", "http://a --check-md5"),
        ("", "http://a", "http://a --health-sample-rate 0.5"),
        ("", "http://a", "http://a --payload body"),
        ("", "http://a", "http://a --payload-hex 00ff"),
        ("", "http://a", "http://a --payload-file @file"),
        // TCP and UDP.
        ("", "tcp://a:1 --payload a", "tcp://a:1 --payload b"),
        ("", "udp://a:1", "udp://a:1 --payload body"),
        (
            "--payload x",
            "tcp://a:1",
            "tcp://a:1 --framing length-prefix:2",
        ),
        (
            "--framing delimiter",
            "tcp://a:1",
            "tcp://a:1 --delimiter x",
        ),
        (
            "--framing delimiter",
            "tcp://a:1",
            "tcp://a:1 --max-response-bytes 5",
        ),
        ("--payload x", "tcp://a:1", "tcp://a:1 --no-response"),
        ("", "udp://a:1", "udp://a:1 --no-response"),
        ("--payload x", "tcp://a:1", "tcp://a:1 --mode rr"),
        (
            "--mode rr --payload x",
            "tcp://a:1",
            "tcp://a:1 --request-size 5",
        ),
        (
            "--mode rr --payload x",
            "tcp://a:1",
            "tcp://a:1 --response-size 5",
        ),
        (
            "--mode rr --payload x",
            "tcp://a:1",
            "tcp://a:1 --latency-us 5",
        ),
        (
            "--mode rr --payload x",
            "tcp://a:1",
            "tcp://a:1 --error-rate 5",
        ),
        ("", "udp://a:1", "udp://a:1 --udp-matching sequenced"),
        ("", "udp://a:1", "udp://a:1 --udp-max-sockets 5"),
        ("", "udp://a:1", "udp://a:1 --udp-loss-timeout 5s"),
        (
            "--udp-matching sequenced",
            "udp://a:1",
            "udp://a:1 --udp-loss-timeout 5s",
        ),
        // DNS.
        (
            "",
            "dns://a:1",
            "dns://a:1 --dns-domains b.example,c.example",
        ),
        ("", "dns://a:1", "dns://a:1 --dns-query-type AAAA"),
        ("", "dns://a:1", "dns://a:1 --dns-no-recursion"),
        // Redis.
        ("", "redis://a:1", "redis://a:1 --redis-command GET"),
        (
            "--redis-command GET",
            "redis://a:1",
            "redis://a:1 --redis-arg k",
        ),
        ("", "redis://a:1", "redis://a:1 --redis-db 3"),
        ("", "redis://a:1", "redis://a:1 --redis-password-file @file"),
        // Connections.
        ("", "http://a", "http://a --http-version 2"),
        ("", "http://a", "http://a --timeout 5s"),
        ("", "http://a", "http://a --connect-timeout 1s"),
        ("", "http://a", "http://a --max-connections 5"),
        ("", "redis://a:1", "redis://a:1 --max-connections 5"),
        ("--payload x", "tcp://a:1", "tcp://a:1 --max-connections 5"),
        ("", "http://a", "http://a --max-in-flight 5"),
        ("", "http://a", "http://a --connection-policy always-new"),
        (
            "",
            "redis://a:1",
            "redis://a:1 --connection-policy always-new",
        ),
        (
            "--payload x",
            "tcp://a:1",
            "tcp://a:1 --connection-policy always-new",
        ),
        (
            "--connection-policy mixed",
            "http://a",
            "http://a --persistent-ratio 0.1",
        ),
        (
            "--connection-policy mixed",
            "http://a",
            "http://a --conn-lifetime fixed:5",
        ),
        ("", "http://a", "http://a --bandwidth 56k"),
        ("", "http://a", "http://a --dns-mode v4"),
        ("", "http://a", "http://a --tcp-fast-open"),
        ("", "redis://a:1", "redis://a:1 --tcp-fast-open"),
        ("--payload x", "tcp://a:1", "tcp://a:1 --tcp-fast-open"),
        (
            "--target-no-resumption",
            "https://a",
            "https://a --target-ca @cert",
        ),
        (
            "--target-no-resumption",
            "https://a",
            "https://a --target-insecure",
        ),
        (
            "--target-no-resumption",
            "https://a",
            "https://a --target-sni b",
        ),
        (
            "--target-no-resumption",
            "https://a",
            "https://a --target-ciphers HIGH",
        ),
        (
            "--target-sni b",
            "https://a",
            "https://a --target-no-resumption",
        ),
        (
            "--target-key @key",
            "https://a --target-cert @cert",
            "https://a --target-cert @cert2",
        ),
        (
            "--target-cert @cert",
            "https://a --target-key @key",
            "https://a --target-key @key2",
        ),
        // The end.
        ("", "http://a", "http://a --require rps>5"),
        ("", "http://a", "http://a --warmup 2s"),
        ("", "http://a", "http://a --max-requests 5"),
        ("", "http://a", "http://a --max-errors 5"),
        ("", "http://a", "http://a --max-refused 5"),
        ("", "http://a", "http://a --max-bytes 5"),
        ("", "http://a", "http://a --drain-timeout 5s"),
        ("", "http://a", "http://a --control-interval 2s"),
        // Signals and logs.
        (
            "--external-metrics-field load",
            "http://a --external-metrics-url http://b",
            "http://a --external-metrics-url http://c",
        ),
        (
            "--external-metrics-url http://b",
            "http://a --external-metrics-field load",
            "http://a --external-metrics-field cpu",
        ),
        (
            "",
            "http://a --event-log-dir a",
            "http://a --event-log-dir b",
        ),
        (
            "--event-log-dir a",
            "http://a",
            "http://a --event-sample-rate 0.5",
        ),
        (
            "--rate-mode adaptive",
            "http://a",
            "http://a --control-trace trace",
        ),
    ];

    /// Fields of the configuration that no option sets, with the reason.
    const WITHOUT_OPTION: &[(&str, &str)] = &[(
        "protocol.Http.response_signal_headers.0.signal_name",
        "only another name for the signal",
    )];

    struct Files(tempfile::TempDir);

    impl Files {
        fn new() -> Self {
            let files = Self(tempfile::tempdir().unwrap());
            let rate = config("--url http://a --rate-mode adaptive --max-rps 77").rate;
            let fixed = netanvil_types::RateConfig::Static { rps: 1.0 };
            for (name, text) in [
                ("file", "content".to_owned()),
                ("plugin.lua", "function generate(ctx) end".into()),
                ("other.lua", "function generate(x) end".into()),
                ("plugin.wasm", "not read".into()),
                ("rate.json", serde_json::to_string(&rate).unwrap()),
                ("static.json", serde_json::to_string(&fixed).unwrap()),
                ("cert", "-----BEGIN CERTIFICATE-----\n1".into()),
                ("cert2", "-----BEGIN CERTIFICATE-----\n2".into()),
                ("key", "-----BEGIN PRIVATE KEY-----\n1".into()),
                ("key2", "-----BEGIN PRIVATE KEY-----\n2".into()),
            ] {
                std::fs::write(files.0.path().join(name), text).unwrap();
            }
            files
        }

        /// `@NAME` becomes the path of a file.
        fn line(&self, args: &str) -> String {
            args.replace('@', &format!("{}/", self.0.path().display()))
        }

        /// The arguments of both sides.
        fn args(&self, (common, before, after): &Case) -> (String, String) {
            let args = |own: &str| self.line(&format!("--url {own} {common}"));
            (args(before), args(after))
        }
    }

    /// Values that one option sets as a whole.
    const VALUES: &[&str] = &[
        "rate",
        "scheduler",
        "duration",
        "warmup",
        "drain_timeout",
        "control_interval",
        "timeout",
        "protocol.Http.body",
        "protocol.Http.connect_timeout",
        "protocol.Http.connections.connection_policy",
        "protocol.Tcp.connections.connection_policy",
        "protocol.Tcp.request_size",
        "protocol.Tcp.response_size",
        "protocol.Udp.loss_timeout",
        "protocol.Redis.connections.connection_policy",
    ];

    /// The fields of `value` at `path`, unless it is a single value. Those of a protocol
    /// have its name in their path: that an option works for one protocol says nothing
    /// about the others.
    fn children(value: &Value, path: &str) -> Option<Vec<(String, Value)>> {
        let with_path = |key: &str| match path {
            "" => key.into(),
            _ => format!("{path}.{key}"),
        };
        match value {
            _ if VALUES.contains(&path) => None,
            Value::Object(fields) if path == "protocol" => {
                let mut fields = fields.clone();
                let Some(Value::String(kind)) = fields.remove("type") else {
                    panic!("no type in {fields:?}");
                };
                Some(vec![(with_path(&kind), fields.into())])
            }
            Value::Object(fields) => {
                let fields = fields.iter();
                Some(fields.map(|(k, v)| (with_path(k), v.clone())).collect())
            }
            Value::Array(items) if items.iter().any(Value::is_object) => {
                let items = items.iter().enumerate();
                let items = items.map(|(i, v)| (with_path(&i.to_string()), v.clone()));
                Some(items.collect())
            }
            _ => None,
        }
    }

    /// The paths of what differs. Where only one side has anything, it is the
    /// path of that.
    fn differences(a: &Value, b: &Value, path: &str, found: &mut BTreeSet<String>) {
        if a == b {
            return;
        }
        let (Some(a), Some(b)) = (children(a, path), children(b, path)) else {
            found.insert(path.into());
            return;
        };
        let find = |side: &[(String, Value)], key: &str| {
            let found = side.iter().find(|(k, _)| k == key);
            found.map_or(Value::Null, |(_, v)| v.clone())
        };
        let keys: BTreeSet<_> = a.iter().chain(&b).map(|(k, _)| k).collect();
        for key in keys {
            differences(&find(&a, key), &find(&b, key), key, found);
        }
    }

    fn fields(value: &Value, path: &str, found: &mut BTreeSet<String>) {
        match children(value, path) {
            Some(children) => {
                for (path, value) in children {
                    fields(&value, &path, found);
                }
            }
            None => drop(found.insert(path.into())),
        }
    }

    /// The fields that `config` has or could have at `pointer`, which is `path` in the
    /// words of [`children`]. Some are not in the JSON as long as they have no value, but
    /// the error about an unknown field names them all.
    fn possible_fields(config: &Value, pointer: &str, path: &str, found: &mut BTreeSet<String>) {
        let value = config.pointer(pointer).unwrap();
        if VALUES.contains(&path) {
            return;
        }
        let mut below = Vec::new();
        match value {
            Value::Object(fields) => {
                let path = match path {
                    "" => String::new(),
                    "protocol" => format!("protocol.{}.", fields["type"].as_str().unwrap()),
                    _ => format!("{path}."),
                };
                let mut wrong = config.clone();
                wrong.pointer_mut(pointer).unwrap()["?"] = Value::Null;
                let error = serde_json::from_value::<TestConfig>(wrong).unwrap_err();
                let error = error.to_string();
                let known = error.split_once("unknown field `?`, expected ");
                let (_, known) = known.unwrap_or_else(|| panic!("{pointer}: {error}"));
                // Between backticks.
                let known = known.split('`').skip(1).step_by(2);
                found.extend(known.map(|name| format!("{path}{name}")));
                below.extend(fields.keys().map(|k| (k.clone(), format!("{path}{k}"))));
            }
            Value::Array(items) if items.iter().any(Value::is_object) => {
                let items = 0..items.len();
                below.extend(items.map(|i| (i.to_string(), format!("{path}.{i}"))));
            }
            _ => {}
        }
        for (name, path) in below {
            possible_fields(config, &format!("{pointer}/{name}"), &path, found);
        }
    }

    fn differing_options(a: &ArgMatches, b: &ArgMatches) -> Vec<String> {
        let command = Command::command();
        let raw = |given: &ArgMatches, id: &str| -> Option<Vec<OsString>> {
            Some(given.get_raw(id)?.map(Into::into).collect())
        };
        let ids = command.get_arguments().map(|arg| arg.get_id().as_str());
        ids.filter(|id| a.try_contains_id(id).is_ok() && raw(a, id) != raw(b, id))
            .map(String::from)
            .collect()
    }

    /// An option that is parsed and then forgotten, or a field that cannot be
    /// reached, must not go unnoticed.
    #[test]
    fn every_option_and_every_field_has_a_counterpart() {
        let files = Files::new();
        let (mut covered, mut changed) = (BTreeSet::new(), BTreeSet::new());
        let mut all_fields = BTreeSet::new();
        for case in CASES {
            let (before, after) = files.args(case);
            let (a, given_a) = parse(&before).unwrap_or_else(|e| panic!("{before}: {e:#}"));
            let (b, given_b) = parse(&after).unwrap_or_else(|e| panic!("{after}: {e:#}"));
            let options = differing_options(&given_a, &given_b);
            assert_eq!(options.len(), 1, "{case:?} is about {options:?}");
            let (a, b) = (serde_json::to_value(a), serde_json::to_value(b));
            let (a, b) = (a.unwrap(), b.unwrap());
            assert_ne!(a, b, "--{} is ignored: {after}", options[0]);
            covered.extend(options);
            differences(&a, &b, "", &mut changed);
            fields(&a, "", &mut all_fields);
            fields(&b, "", &mut all_fields);
            possible_fields(&a, "", "", &mut all_fields);
            possible_fields(&b, "", "", &mut all_fields);
        }

        let command = Command::command();
        let options = command
            .get_arguments()
            .filter(|arg| !arg.is_hide_set())
            .map(|arg| arg.get_id().to_string());
        let forgotten: Vec<_> = options.filter(|id| !covered.contains(id)).collect();
        assert!(forgotten.is_empty(), "no case for {forgotten:?}");

        for (exception, reason) in WITHOUT_OPTION {
            assert!(!changed.contains(*exception), "{exception} is not {reason}");
            assert!(all_fields.remove(*exception), "there is no {exception}");
        }
        // In some cases, a structure is missing. Then its fields count.
        let has_fields = |path: &str| {
            let prefix = format!("{path}.");
            all_fields.iter().any(|other| other.starts_with(&prefix))
        };
        let unreachable = all_fields.difference(&changed);
        let unreachable: Vec<_> = unreachable.filter(|path| !has_fields(path)).collect();
        assert!(unreachable.is_empty(), "no option changes {unreachable:?}");
    }

    /// Whoever knows one of them knows the other.
    #[test]
    fn fields_have_the_names_of_options() {
        let command = Command::command();
        let options: BTreeSet<_> = command.get_arguments().map(|arg| arg.get_id()).collect();
        let has_option = |name: &str| options.iter().any(|id| id.as_str() == name);
        let config = serde_json::to_value(TestConfig::default()).unwrap();
        let names = |value: &Value| -> Vec<String> {
            let fields = value.as_object().unwrap();
            fields.keys().cloned().collect()
        };
        let mut others = names(&config);
        others.extend(names(&config["protocol"]));
        others.extend(names(&config["protocol"]["connections"]));
        others.retain(|name| !has_option(name));
        others.sort();
        let expected = [
            // Several options for one structure.
            "connections",
            "event_log",
            "external_metrics",
            "protocol",
            "rate",
            "tls_client",
            // Follows from the target.
            "type",
            // Options that can be repeated are in the singular.
            "criteria",
            "headers",
            "response_signal_headers",
            "targets",
            "tracked_response_headers",
            // Also for JSON, but with other ways to say it.
            "body",
            "spin",
        ];
        let expected: BTreeSet<_> = expected.into_iter().collect();
        assert_eq!(
            others.iter().map(|s| &**s).collect::<BTreeSet<_>>(),
            expected
        );
    }

    /// Where each option has an effect, independently of `Group` and `RULES`: the
    /// option, what it needs besides, and the protocols.
    const EFFECTS: &[Case] = &[
        ("--duration 5s", "", "all"),
        ("--cores 3", "", "all"),
        ("--no-spin", "", "all"),
        ("--scheduler poisson", "", "all"),
        ("--timeout 5s", "", "all"),
        ("--max-in-flight 5", "", "all"),
        ("--require rps>5", "", "all"),
        ("--warmup 2s", "", "all"),
        ("--max-requests 5", "", "all"),
        ("--max-errors 5", "", "all"),
        ("--max-refused 5", "", "all"),
        ("--max-bytes 5", "", "all"),
        ("--drain-timeout 5s", "", "all"),
        ("--control-interval 2s", "", "all"),
        (
            "--external-metrics-url http://b",
            "--external-metrics-field load",
            "all",
        ),
        (
            "--external-metrics-field load",
            "--external-metrics-url http://b",
            "all",
        ),
        ("--event-log-dir a", "", "all"),
        ("--event-sample-rate 0.5", "--event-log-dir a", "all"),
        ("--plugin-type rhai", "--plugin @file", "all"),
        ("--plugin-load-timeout 5s", "--plugin @plugin.lua", "all"),
        ("--plugin-call-timeout 5s", "--plugin @plugin.lua", "all"),
        ("--plugin-memory 64", "--plugin @plugin.lua", "all"),
        ("--method PUT", "", "http"),
        ("--header X-A:1", "", "http"),
        ("--error-threshold 500", "", "http"),
        ("--response-signal X-A", "", "http"),
        ("--track-header X-A", "", "http"),
        ("--check-md5", "", "http"),
        ("--health-sample-rate 0.5", "", "http"),
        ("--http-version 2", "", "http"),
        ("--connect-timeout 1s", "", "http"),
        ("--bandwidth 56k", "", "http"),
        ("--dns-mode v4", "", "http"),
        ("--payload body", "", "http tcp udp"),
        ("--payload-hex 00ff", "", "http tcp udp"),
        ("--payload-file @file", "", "http tcp udp"),
        ("--no-response", "", "tcp udp"),
        ("--framing length-prefix:2", "", "tcp"),
        ("--delimiter y", "--framing delimiter", "tcp"),
        ("--max-response-bytes 5", "--framing length-prefix:2", "tcp"),
        ("--mode maerts", "", "tcp"),
        ("--request-size 5", "--mode rr", "tcp"),
        ("--response-size 5", "--mode rr", "tcp"),
        ("--latency-us 5", "--mode rr --request-size 5", "tcp"),
        ("--error-rate 5", "--mode rr --request-size 5", "tcp"),
        ("--udp-matching sequenced", "", "udp"),
        ("--udp-max-sockets 5", "", "udp"),
        ("--udp-loss-timeout 5s", "", "udp"),
        ("--dns-domains b.example", "", "dns"),
        ("--dns-query-type MX", "", "dns"),
        ("--dns-no-recursion", "", "dns"),
        ("--redis-command GET", "", "redis"),
        ("--redis-arg k", "--redis-command GET", "redis"),
        ("--redis-db 3", "", "redis"),
        ("--redis-password-file @file", "", "redis"),
        ("--max-connections 5", "", "http tcp redis"),
        ("--connection-policy always-new", "", "http tcp redis"),
        ("--tcp-fast-open", "", "http tcp redis"),
        (
            "--persistent-ratio 0.1",
            "--connection-policy mixed",
            "http tcp redis",
        ),
        (
            "--conn-lifetime fixed:5",
            "--connection-policy mixed",
            "http tcp redis",
        ),
        ("--target-ca @cert", "", "https"),
        ("--target-cert @cert", "--target-key @key", "https"),
        ("--target-key @key", "--target-cert @cert", "https"),
        ("--target-sni b", "", "https"),
        ("--target-insecure", "", "https"),
        ("--target-ciphers HIGH", "", "https"),
        ("--target-no-resumption", "", "https"),
    ];

    /// The same for the rate modes.
    const RATE_EFFECTS: &[Case] = &[
        ("--rps 5", "", "static adaptive"),
        ("--steps 0s:1", "", "step"),
        ("--min-rps 5", "", "adaptive"),
        ("--max-rps 5000", "", "adaptive"),
        ("--latency-limit 5", "", "adaptive"),
        ("--error-rate-limit 2", "", "adaptive"),
        ("--limit p99<5", "", "adaptive"),
        ("--latency-setpoint 5", "", "adaptive"),
        ("--setpoint p90=5", "", "adaptive"),
        ("--gains 1,1,0", "--setpoint p90=5", "adaptive"),
        ("--autotune-duration 1m", "--setpoint p90=5", "adaptive"),
        ("--additive-increase 5", "", "adaptive"),
        ("--ramp-warmup 5s", "", "adaptive"),
        ("--ramp-multiplier 2", "", "adaptive"),
        ("--ramp-max-errors 2", "", "adaptive"),
        ("--baseline-floor 2", "", "adaptive"),
        ("--rate-config @rate.json", "", "adaptive"),
        ("--control-trace trace", "", "adaptive"),
    ];

    /// And for the modes of TCP.
    const TCP_EFFECTS: &[(&str, &str)] = &[
        ("--payload body", "echo rr crr stream bidir"),
        ("--payload-hex 00", "echo rr crr stream bidir"),
        ("--payload-file @file", "echo rr crr stream bidir"),
        ("--framing length-prefix:2", "echo"),
        ("--framing delimiter --delimiter y", "echo"),
        ("--max-response-bytes 5 --framing delimiter", "echo"),
        ("--no-response", "echo"),
        ("--request-size 5", "rr crr stream bidir"),
        ("--response-size 5", "rr crr maerts bidir"),
        ("--latency-us 5", "rr crr maerts"),
        ("--error-rate 5", "rr crr"),
        (
            "--connection-policy keep-alive",
            "echo rr stream maerts bidir",
        ),
        (
            "--connection-policy mixed --conn-lifetime fixed:5",
            "echo rr stream maerts bidir",
        ),
        ("--timeout 5s", "echo rr crr stream maerts bidir"),
        ("--tcp-fast-open", "echo rr crr maerts"),
    ];

    fn id(option: &str) -> String {
        let name = option.split(' ').next().unwrap();
        name.trim_start_matches('-').replace('-', "_")
    }

    #[test]
    fn options_are_refused_exactly_where_they_have_no_effect() {
        let files = Files::new();
        let targets = [
            ("http", "http://a"),
            ("https", "https://a"),
            ("tcp", "tcp://a:1"),
            ("udp", "udp://a:1"),
            ("dns", "dns://a:1"),
            ("redis", "redis://a:1"),
        ];
        for protocol in Protocol::ALL {
            for scheme in protocol.facts().schemes {
                let is_covered = targets.iter().any(|(name, _)| *name == scheme.name);
                assert!(is_covered, "no target with {}://", scheme.name);
            }
            // Every protocol says something about its requests.
            let has_own = EFFECTS.iter().any(|(_, _, only)| *only == protocol.name());
            assert!(has_own, "no option that is only for {protocol}");
        }
        for (option, needs, protocols) in EFFECTS {
            for (protocol, target) in targets {
                let has_effect =
                    |p| ["all", protocol].contains(&p) || (p, protocol) == ("http", "https");
                if protocols.split(' ').any(has_effect) {
                    let all = format!("{needs} {option}");
                    let payload = match all.contains("payload") || all.contains("mode") {
                        false if protocol == "tcp" => "--payload x",
                        _ => "",
                    };
                    config(&files.line(&format!("--url {target} {payload} {all}")));
                } else {
                    // Alone, so that nothing else can be what is refused, unless
                    // clap insists on a second one.
                    let mut args = files.line(&format!("--url {target} {option}"));
                    let mut error = self::error(&args);
                    let mut name = option.split(' ').next().unwrap();
                    if error.contains("arguments were not provided") {
                        args = files.line(&format!("--url {target} {option} {needs}"));
                        error = self::error(&args);
                        name = "--";
                    }
                    let is_named = error.starts_with(name) && error.contains(" is only for ");
                    assert!(is_named, "{args}: {error}");
                }
            }
        }

        for (option, needs, modes) in RATE_EFFECTS {
            for mode in RateMode::ALL.iter().map(|mode| mode.name()) {
                let has_effect = modes.split(' ').any(|m| m == mode);
                let steps = match mode {
                    "step" if *option != "--steps 0s:1" => "--steps 0s:1",
                    _ => "",
                };
                let needs = if has_effect { *needs } else { "" };
                let args = format!("--url http://a --rate-mode {mode} {steps} {needs} {option}");
                let args = files.line(&args);
                match parse(&args) {
                    Ok(_) => assert!(has_effect, "{args}"),
                    Err(e) => assert!(!has_effect, "{args}: {e:#}"),
                }
            }
        }

        for (option, modes) in TCP_EFFECTS {
            for mode in ["echo", "rr", "crr", "stream", "maerts", "bidir"] {
                let has_effect = modes.split(' ').any(|m| m == mode);
                // Something to transfer.
                let size = match mode {
                    "echo" if option.contains("payload") => "",
                    "echo" => "--payload-hex 00",
                    "rr" | "crr" if !option.contains("size") => "--request-size 7",
                    _ => "",
                };
                let args = format!("--url tcp://a:1 --mode {mode} {size} {option}");
                let args = files.line(&args);
                match parse(&args) {
                    Ok(_) => assert!(has_effect, "{args}"),
                    Err(e) => assert!(
                        !has_effect && e.to_string().contains("has no effect with --mode"),
                        "{args}: {e:#}"
                    ),
                }
            }
        }

        // A new option has to be entered above.
        let listed = EFFECTS
            .iter()
            .chain(RATE_EFFECTS)
            .map(|(option, _, _)| id(option));
        let listed: BTreeSet<_> = listed.collect();
        for option in Command::command().get_arguments() {
            let always = ["url", "plugin", "rate_mode"];
            let id = option.get_id().as_str();
            assert!(
                option.is_hide_set() || always.contains(&id) || listed.contains(id),
                "where does --{id} have an effect?"
            );
        }
    }

    #[test]
    fn a_target_needs_a_known_scheme() {
        for target in ["a:1", "ftp://a", "tpc://a:1"] {
            let error = error(&format!("--url {target} --mode echo"));
            assert!(error.contains("invalid target"), "{error}");
            assert!(error.contains("https://, tcp://"), "{error}");
        }
        assert_eq!(
            config("--url TCP://a:1 --payload x").protocol.kind(),
            Protocol::Tcp
        );
    }

    #[test]
    fn what_a_plugin_generates_cannot_be_given() {
        let files = Files::new();
        let refused = [
            ("http://a", "--method PUT"),
            ("http://a", "--payload x"),
            ("http://a", "--payload-hex 00"),
            ("http://a", "--payload-file @file"),
            ("dns://a:1", "--dns-domains b.example"),
            ("redis://a:1", "--redis-command GET"),
        ];
        let used = [
            ("http://a", "--header X-A:1"),
            // The plugin may ask for https:// URLs.
            ("http://a", "--target-insecure"),
            // For plugins that leave it out.
            ("tcp://a:1", "--payload x"),
            ("udp://a:1", "--payload x"),
            ("tcp://a:1", "--mode rr --response-size 5"),
            ("dns://a:1", "--dns-query-type MX"),
            ("redis://a:1", "--redis-db 3"),
        ];
        let with = |target: &str, option: &str| {
            files.line(&format!("--url {target} --plugin @plugin.lua {option}"))
        };
        for (target, option) in refused {
            let error = error(&with(target, option));
            assert!(
                error.contains("no effect with a plugin"),
                "{option}: {error}"
            );
        }
        for (target, option) in used {
            config(&with(target, option));
        }
        for target in ["tcp://a:1", "udp://a:1"] {
            let args = with(target, "--payload x").replace("plugin.lua", "plugin.wasm");
            let error = error(&args);
            assert!(error.contains("no effect with a wasm plugin"), "{error}");
        }
    }

    /// Scripts may write out all options.
    #[test]
    fn defaults_can_be_given_everywhere() {
        let files = Files::new();
        for args in [
            "tcp://a:1 --payload x --method GET --error-threshold 400 --http-version 1.1",
            "http://a --plugin @plugin.lua --method GET",
            "http://a --plugin-type auto --plugin-load-timeout 10s --plugin-memory 128",
            "http://a --plugin @plugin.lua --plugin-type hybrid --plugin-call-timeout 1000ms",
            "dns://a:1 --connection-policy keepalive --mode echo --framing raw",
            "http://a --min-rps 10 --ramp-multiplier 3 --baseline-floor 4.00",
            "http://a --event-sample-rate 1",
            "http://a --rate-mode step --steps 0s:1 --rps 100",
            "http://a --rate-mode adaptive --rate-config @rate.json --rps 100 --max-rps 10000",
            "http://a --rate-mode adaptive --error-rate-limit 2 --ramp-max-errors 5",
            "redis://a:1 --dns-query-type a --health-sample-rate 0",
            // The same time in other units.
            "http://a --udp-loss-timeout 1000ms",
            "dns://a:1 --udp-loss-timeout 1.0s",
            "udp://a:1 --no-response --udp-loss-timeout 1",
        ] {
            config(&files.line(&format!("--url {args}")));
        }
    }

    #[test]
    fn a_rate_in_the_format_of_an_older_release_is_shown_in_the_new_one() {
        let files = Files::new();
        let read = |text: &str| {
            std::fs::write(files.0.path().join("own.json"), text).unwrap();
            parse(&files.line("--url http://a --rate-mode adaptive --rate-config @own.json"))
        };
        let old = r#"{"Adaptive": {"bounds": {"min_rps": 1.0, "max_rps": 77.0},
            "warmup": {"rps": 5.0, "duration": {"secs": 4, "nanos": 0}}, "constraints": []}}"#;
        let error = format!("{:#}", read(old).err().unwrap());
        assert!(error.contains("own.json"), "{error}");
        let (_, new) = error.split_once("current format: ").unwrap();
        let rate = serde_json::to_value(read(new).unwrap().0.rate).unwrap();
        assert_eq!(rate["bounds"]["max_rps"], 77.0);
        assert_eq!(rate["warmup"]["duration"], "4s");
        // Taken as gains of today, they would make another controller.
        let old = r#"{"type": "Adaptive", "bounds": {"min_rps": 1, "max_rps": 77}, "constraints": [
            {"type": "Setpoint", "id": "s", "metric": "LatencyP99", "target": 50,
             "gains": {"kp": 0.1, "ki": 0.02, "kd": 0}}]}"#;
        let error = format!("{:#}", read(old).err().unwrap());
        assert!(error.contains("other units"), "{error}");
        let new = old
            .replace("\"ki\"", "\"ki_per_s\"")
            .replace("\"kd\"", "\"kd_s\"");
        assert!(read(&new).is_ok());
        let error = format!("{:#}", read(r#"{"Adaptive": 5}"#).err().unwrap());
        assert!(error.contains("missing field `type`"), "{error}");
    }

    #[test]
    fn options_without_the_one_they_belong_to_are_errors() {
        for (args, expected) in [
            (
                "http://a --steps 0s:1",
                "--steps has no effect without --rate-mode step",
            ),
            (
                "http://a --latency-limit 5",
                "--latency-limit has no effect without --rate-mode adaptive",
            ),
            ("http://a --control-trace t", "--rate-mode adaptive"),
            (
                "http://a --rate-mode step --steps 0s:1 --rps 5",
                "--rps has no effect",
            ),
            (
                "http://a --persistent-ratio 0.5",
                "--persistent-ratio has no effect without --connection-policy mixed",
            ),
            ("tcp://a:1 --delimiter x", "without --framing delimiter"),
            (
                "udp://a:1 --udp-matching sequenced --udp-max-sockets 5",
                "--udp-max-sockets has no effect without --udp-matching raw",
            ),
            (
                "udp://a:1 --no-response --udp-loss-timeout 5s",
                "--udp-loss-timeout has no effect together with --no-response",
            ),
            (
                "http://a --rate-mode adaptive --rate-config @rate.json --max-rps 5",
                "--max-rps has no effect together with --rate-config",
            ),
            (
                "http://a --rate-mode adaptive --rate-config @rate.json --rps 5",
                "--rps has no effect together with --rate-config",
            ),
            (
                "http://a --rate-mode adaptive --ramp-multiplier 5 --latency-limit 5",
                "--ramp-multiplier has no effect together with --latency-limit",
            ),
            (
                "http://a --rate-mode adaptive --rate-config @static.json",
                "no configuration for adaptive mode",
            ),
            ("http://a --rate-mode adaptive --rps nan", "--rps must be"),
            ("http://a --rate-mode adaptive --rps=-7", "--rps must be"),
            ("http://a --rate-mode adaptive --rps 0", "--rps must be"),
            ("http://a --event-sample-rate 0.5", "--event-log-dir"),
            (
                "http://a --plugin-type rhai",
                "--plugin-type has no effect without --plugin",
            ),
            (
                "http://a --plugin-load-timeout 5s",
                "--plugin-load-timeout has no effect without --plugin",
            ),
            (
                "http://a --plugin-call-timeout 5s",
                "--plugin-call-timeout has no effect without --plugin",
            ),
            (
                "http://a --plugin-memory 64",
                "--plugin-memory has no effect without --plugin",
            ),
            (
                "http://a --plugin @plugin.lua --plugin-type hybrid --plugin-call-timeout 5s",
                "--plugin-call-timeout has no effect with a hybrid plugin",
            ),
            (
                "tcp://a:1 --mode rr --plugin @plugin.lua",
                "needs --response-size",
            ),
            (
                "http://a --payload x --payload-hex 00",
                "cannot be used with",
            ),
            ("tcp://a:1 --mode stream --chunk-size 5", "--request-size"),
            // Two modes have two names, and the user need not know the other.
            (
                "tcp://a:1 --mode maerts --request-size 10",
                "--request-size has no effect with --mode maerts",
            ),
            (
                "tcp://a:1 --mode source --request-size 10",
                "no effect with --mode source",
            ),
            (
                "tcp://a:1 --mode STREAM --response-size 10",
                "no effect with --mode STREAM",
            ),
            ("tcp://a:1 --mode maerts --response-size 0", "maerts/source"),
        ] {
            let files = Files::new();
            let (args, _) = files.args(&("", args, ""));
            let error = error(&args);
            assert!(error.contains(expected), "{args}: {error}");
        }
    }

    #[test]
    fn limits_take_the_place_of_the_automatic_ones() {
        for (automatic, others) in [
            (
                "--ramp-multiplier 5",
                &[
                    "latency-limit 5",
                    "latency-setpoint 5",
                    "setpoint p90=5",
                    "limit p50<5",
                ][..],
            ),
            (
                "--baseline-floor 5",
                &[
                    "latency-limit 5",
                    "latency-setpoint 5",
                    "setpoint p90=5",
                    "limit p50<5",
                ],
            ),
            (
                "--ramp-max-errors 7",
                &["error-rate-limit 5", "limit errors<5"],
            ),
        ] {
            for other in others {
                let args = format!("--url http://a --rate-mode adaptive {automatic} --{other}");
                let name = automatic.split(' ').next().unwrap();
                let error = error(&args);
                let expected = format!("{name} has no effect together with");
                assert!(error.contains(&expected), "{args}: {error}");
            }
        }
        config("--url http://a --rate-mode adaptive --ramp-multiplier 5 --limit errors<5");
        config("--url http://a --rate-mode adaptive --ramp-max-errors 7 --limit p99<5");
    }

    #[test]
    fn the_rules_are_about_options_that_exist() {
        let command = Command::command();
        for id in RULES.iter().flat_map(|(_, ids)| ids.iter()) {
            let option = command.get_arguments().find(|arg| arg.get_id() == id);
            // Messages have the name that this gives.
            let name = id.replace('_', "-");
            assert_eq!(option.and_then(|arg| arg.get_long()), Some(&name[..]));
        }
    }

    /// The command line and JSON have the same defaults.
    #[test]
    fn plugins_have_the_default_limits() {
        let files = Files::new();
        let config = config(&files.line("--url http://a --plugin @plugin.lua"));
        assert_eq!(config.plugin.unwrap().limits, PluginLimits::default());
    }

    fn tcp(args: &str) -> TcpProtocolConfig {
        match config(&format!("--url tcp://a:1 {args}")).protocol {
            ProtocolConfig::Tcp(tcp) => tcp,
            other => panic!("expected TCP, got {other:?}"),
        }
    }

    #[test]
    fn tcp_options() {
        let options = tcp("--payload-hex 00ff --framing delimiter --delimiter \\x01");
        assert_eq!(options.payload, [0, 0xff]);
        assert!(options.request_size.is_zero() && options.response_size.is_zero());
        assert_eq!(options.framing, TcpFraming::Delimiter(vec![1]));
        let options = tcp("--payload-hex 00ff --mode crr");
        assert_eq!(options.mode, TcpTestMode::CRR);
        assert_eq!(options.request_size, ValueDistribution::Fixed(2));
        assert_eq!(options.response_size, ValueDistribution::Fixed(2));
        assert!(options.expect_response);
        assert_eq!(tcp("--payload a\\r\\n").payload, b"a\r\n");

        // Without a size, these would send or ask for nothing.
        assert_eq!(
            tcp("--mode stream").request_size,
            ValueDistribution::Fixed(65_535)
        );
        assert_eq!(
            tcp("--mode maerts").response_size,
            ValueDistribution::Fixed(65_535)
        );
        let own = tcp("--mode stream --payload abc");
        assert_eq!(own.request_size, ValueDistribution::Fixed(3));
        assert!(own.response_size.is_zero());

        // Not the size of a payload that there is not.
        let own = tcp("--mode rr --request-size uniform:100,200");
        let same = ValueDistribution::Uniform { min: 100, max: 200 };
        assert_eq!(own.response_size, same);
        for mode in ["rr", "crr", "echo"] {
            let nothing = error(&format!("--url tcp://a:1 --mode {mode}"));
            assert!(nothing.contains("not transfer anything"), "{nothing}");
        }

        let files = Files::new();
        let plugin = |args: &str| tcp(&files.line(&format!("--plugin @plugin.lua {args}")));
        // As large as what the plugin generates.
        let stream = plugin("--mode stream");
        assert_eq!(stream.request_size, ValueDistribution::Fixed(0));
        let bidir = plugin("--mode bidir");
        assert_eq!(bidir.request_size, ValueDistribution::Fixed(0));
        assert_eq!(bidir.response_size, ValueDistribution::Fixed(65_535));
        let rr = plugin("--mode rr --request-size 7");
        assert_eq!(rr.response_size, ValueDistribution::Fixed(7));

        for bad in [
            "--payload-hex abc",
            "--mode ech",
            "--framing length-prefix:3",
            "--request-size x",
        ] {
            error(&format!("--url tcp://a:1 {bad}"));
        }
        error("--url dns://a:53 --dns-query-type AAAAA");
    }

    #[test]
    fn the_default_request_size_does_not_wrap() {
        let big = "x".repeat(70_000);
        error(&format!("--url tcp://a:1 --mode rr --payload {big}"));
        assert_eq!(tcp(&format!("--payload {big}")).payload.len(), 70_000);
    }

    #[test]
    fn the_default_timeout_depends_on_the_protocol() {
        let timeout = |args: &str| config(&format!("--url {args}")).request_timeout();
        for (args, seconds) in [
            ("http://a", 30),
            ("redis://a:1", 30),
            ("udp://a:1", 5),
            ("dns://a:1", 5),
            ("udp://a:1 --timeout 30s", 30),
        ] {
            assert_eq!(timeout(args), Duration::from_secs(seconds), "{args}");
        }
        error("--url http://a --timeout soon");
    }

    /// `\n` is an escape sequence in JSON, too.
    #[test]
    fn a_body_is_sent_as_it_is() {
        let config = config(r#"--url http://a --method POST --payload {"a":"b\nc"}"#);
        let http = config.protocol.http().unwrap();
        assert_eq!(http.body.as_ref().unwrap().0, br#"{"a":"b\nc"}"#);
    }

    #[test]
    fn redis_passwords_come_from_a_file_or_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("password");
        let from_file = |text: &[u8], environment: Option<&str>| {
            std::fs::write(&path, text).unwrap();
            password(Some(&path), environment.map(Into::into))
        };
        assert_eq!(password(None, None).unwrap(), None);
        let environment = password(None, Some("a b".into())).unwrap();
        assert_eq!(environment.as_ref().map(Secret::reveal), Some("a b"));
        let file = from_file(b"from-file\r\n", Some("other")).unwrap();
        assert_eq!(file.as_ref().map(Secret::reveal), Some("from-file"));

        for bad in [&b""[..], b"\n", b"c2VjcmV0\nc2VjcmV0", b"c2VjcmV0\xff"] {
            let error = format!("{:#}", from_file(bad, None).unwrap_err());
            assert!(error.contains("--redis-password-file"), "{error}");
            assert!(!error.contains("c2VjcmV0"), "{error}");
        }
        // That is how a script unsets it.
        assert_eq!(password(None, Some("".into())).unwrap(), None);
        let blank = password(None, Some("\n".into())).unwrap_err().to_string();
        assert!(blank.contains(REDIS_PASSWORD), "{blank}");

        std::fs::write(&path, "c2VjcmV0").unwrap();
        let args = format!("--url redis://a:1 --redis-password-file {}", path.display());
        let config = config(&args);
        let ProtocolConfig::Redis(redis) = &config.protocol else {
            panic!("not Redis");
        };
        assert_eq!(
            redis.password.as_ref().map(Secret::reveal),
            Some("c2VjcmV0")
        );
        assert!(!format!("{config:?}").contains("c2VjcmV0"));
    }
}
