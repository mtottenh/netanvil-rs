//! Validation of [`TestConfig`].
//!
//! Everything that can be judged from the configuration alone is judged here,
//! so that the CLI, the leader and the agent reject the same configurations
//! with the same message. Checks that need the network, the file system or a
//! plugin runtime happen when the runner prepares the test.

use std::fmt::Debug;
use std::ops::RangeInclusive;
use std::time::Duration;

use crate::config::{
    ConnectionConfig, ConnectionPolicy, ConstraintConfig, DnsProtocolConfig, EventLogOutput,
    HttpProtocolConfig, MetricRef, PluginConfig, PluginLimits, ProtocolConfig, RateConfig,
    RedisProtocolConfig, TcpProtocolConfig, TestConfig, TlsClientConfig, UdpMatching,
    UdpProtocolConfig,
};
use crate::error::{NetAnvilError, Result};
use crate::hidden::HIDDEN;
use crate::kinds::{is_encrypted, Protocol};
use crate::old_format::PLACEHOLDER;
use crate::secret::Secret;
use crate::signal::SignalName;
use crate::target::{check_target, quoted};
use crate::tcp_spec::{TcpFraming, TcpTestMode};

/// Upper bound on configured durations. Far beyond any real test, and small
/// enough that adding a few of them to an `Instant` cannot overflow.
pub const MAX_DURATION: Duration = Duration::from_secs(365 * 24 * 3600);

/// The control intervals that a test may have. Agents report on windows of one
/// second, so a leader would find nothing new more often than that. The upper
/// limit is there because the progress and metrics of a running test are only
/// updated once per interval.
pub const CONTROL_INTERVALS: RangeInclusive<Duration> =
    Duration::from_secs(1)..=Duration::from_secs(60);

/// More than any machine has CPUs. Whether there are enough CPUs is not checked:
/// a leader does not know those of its agents, and tests may want to share them.
const MAX_CORES: usize = 10_000;

/// The lowest rate above zero, one request in about twelve days. With a much
/// lower one the time between requests does not fit in a `Duration`.
pub const MIN_RPS: f64 = 1e-6;

/// The highest rate. Schedulers count in nanoseconds, so requests cannot be
/// closer together than one.
pub const MAX_RPS: f64 = 1e9;

/// Largest payload that fits in one UDP datagram over IPv4.
const MAX_UDP_PAYLOAD: usize = 65_507;

/// Sequenced matching puts a number of this size in front of each payload.
const UDP_SEQUENCE_NUMBER: usize = 8;

fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(NetAnvilError::Config(message.into()))
}

fn check_duration(name: &str, d: Duration) -> Result<()> {
    if d.is_zero() {
        return fail(format!("{name} must be greater than zero"));
    }
    check_not_too_long(name, d)
}

/// Refuse durations above [`MAX_DURATION`].
pub fn check_not_too_long(name: &str, d: Duration) -> Result<()> {
    if d > MAX_DURATION {
        return fail(format!(
            "{name} must not be longer than {}, got {d:?}",
            max_duration()
        ));
    }
    Ok(())
}

/// [`MAX_DURATION`] in messages.
pub(crate) fn max_duration() -> String {
    format!("{} days", MAX_DURATION.as_secs() / (24 * 3600))
}

/// Check a requested rate: 0, which pauses the load, or a rate that the
/// schedulers can keep.
pub fn check_rps(name: &str, rps: f64) -> Result<()> {
    if rps == 0.0 || (MIN_RPS..=MAX_RPS).contains(&rps) {
        Ok(())
    } else {
        fail(format!(
            "{name} must be 0 or between {MIN_RPS} and {MAX_RPS}, got {rps}"
        ))
    }
}

fn check_fraction(name: &str, v: f64) -> Result<()> {
    if (0.0..=1.0).contains(&v) {
        Ok(())
    } else {
        fail(format!("{name} must be between 0.0 and 1.0, got {v}"))
    }
}

fn check_plugin_limits(limits: &PluginLimits) -> Result<()> {
    fn check<T: PartialOrd + Debug>(
        name: &str,
        value: T,
        allowed: RangeInclusive<T>,
    ) -> Result<()> {
        if allowed.contains(&value) {
            Ok(())
        } else {
            fail(format!(
                "plugin.limits.{name} must be between {:?} and {:?}, got {value:?}",
                allowed.start(),
                allowed.end()
            ))
        }
    }
    let PluginLimits {
        load_timeout,
        call_timeout,
        memory_mb,
    } = *limits;
    check("load_timeout", load_timeout, PluginLimits::LOAD_TIMEOUT)?;
    check("call_timeout", call_timeout, PluginLimits::CALL_TIMEOUT)?;
    check("memory_mb", memory_mb, PluginLimits::MEMORY_MB)
}

impl TestConfig {
    /// Check the configuration, returning an error that names the offending
    /// field and value.
    pub fn validate(&self) -> Result<()> {
        if let Some(name) = self.placeholder() {
            return fail(format!(
                "{name} has {HIDDEN:?} or {PLACEHOLDER:?}, which only stands for a value that \
                 was not shown: replace it by the original one"
            ));
        }
        // Without `..`, so that a new option needs a decision about what is allowed. The
        // same is done below with the options of each protocol.
        let Self {
            rate,
            duration,
            cores,
            control_interval,
            warmup,
            max_requests,
            max_errors,
            max_refused,
            max_bytes,
            drain_timeout,
            plugin,
            external_metrics,
            event_log,
            control_trace,

            // In functions of their own.
            targets: _,
            protocol: _,
            criteria: _,
            // With the default of the protocol, see `request_timeout`.
            timeout: _,
            // Whatever can be read is allowed.
            scheduler: _,
            max_in_flight: _,
            spin: _,
        } = self;
        let protocol = self.protocol.kind();
        self.validate_targets(protocol)?;
        self.validate_rates()?;
        self.validate_lists()?;
        rate.validate()?;
        if control_trace.is_some() && !matches!(rate, RateConfig::Adaptive { .. }) {
            return fail(
                "control_trace has no effect without an adaptive rate, which is what it records",
            );
        }
        check_duration("duration", *duration)?;
        if !CONTROL_INTERVALS.contains(control_interval) {
            return fail(format!(
                "control_interval must be between {:?} and {:?}, got {:?}",
                CONTROL_INTERVALS.start(),
                CONTROL_INTERVALS.end(),
                control_interval
            ));
        }
        for (name, option, limit) in [
            ("max_requests", "--max-requests", max_requests),
            ("max_errors", "--max-errors", max_errors),
            ("max_refused", "--max-refused", max_refused),
            ("max_bytes", "--max-bytes", max_bytes),
        ] {
            // It would be reached before the first request.
            if *limit == Some(0) {
                return fail(format!(
                    "{name} ({option}) must be at least 1; leave it out for no limit"
                ));
            }
        }
        if *cores > MAX_CORES {
            return fail(format!(
                "cores must not exceed {MAX_CORES}, got {}. Each one is a thread with its \
                 own memory and connections, and more of them than CPUs make requests late",
                cores
            ));
        }
        if let Some(d) = *drain_timeout {
            check_not_too_long("drain_timeout", d)?;
        }
        if let Some(d) = *warmup {
            check_not_too_long("warmup", d)?;
            if !d.is_zero() && d >= *duration {
                return fail(format!(
                    "warmup of {d:?} leaves nothing to measure in a test of {duration:?}"
                ));
            }
        }
        if let Some(source) = external_metrics {
            source.check()?;
        }
        check_duration("timeout", self.request_timeout())?;
        if let Some(connections) = self.protocol.connections() {
            check_connections(connections)?;
        }

        if let Some(plugin) = plugin {
            let PluginConfig {
                plugin_type,
                source,
                limits,
            } = plugin;
            if source.is_empty() {
                return fail("plugin source is empty");
            }
            let kind = plugin_type.facts();
            if kind.is_text && std::str::from_utf8(source).is_err() {
                return fail("plugin source is not valid UTF-8 text");
            }
            if kind.only_http && protocol != Protocol::Http {
                return fail(format!(
                    "{} plugins only support HTTP, but the test protocol is {protocol}",
                    kind.name
                ));
            }
            check_plugin_limits(limits)?;
            if !kind.generates_requests
                && limits.call_timeout != PluginLimits::default().call_timeout
            {
                return fail(format!(
                    "plugin.limits.call_timeout has no effect with a {} plugin, which is \
                     only called when it is loaded",
                    kind.name
                ));
            }
        }

        if let Some(log) = event_log {
            let EventLogOutput {
                output_dir,
                sample_rate,
            } = log;
            if output_dir.is_empty() {
                return fail("event_log.output_dir must not be empty");
            }
            check_fraction("event_log.sample_rate", *sample_rate)?;
        }

        self.validate_protocol()
    }

    /// The first option in which something stands for a value that this program did not
    /// repeat. It would be sent as it is.
    fn placeholder(&self) -> Option<&'static str> {
        let is_one = |text: &str| text == HIDDEN || text == PLACEHOLDER;
        // There, it is what comes after the host or a question mark.
        let ends_with_one = |url: &String| url.ends_with(HIDDEN) || url.ends_with(PLACEHOLDER);
        let any = |texts: &[String]| texts.iter().any(|text| is_one(text));
        let source = self.external_metrics.as_ref();
        let mut options = vec![
            ("targets", self.targets.iter().any(ends_with_one)),
            (
                "external_metrics.url",
                source.is_some_and(|source| ends_with_one(&source.url)),
            ),
        ];
        // Without `..`, as this has to name all that is hidden, or left out of an old test.
        match &self.protocol {
            ProtocolConfig::Http(http) => {
                let HttpProtocolConfig {
                    headers,
                    body,
                    tls_client,

                    // Nothing stands for these.
                    method: _,
                    error_threshold: _,
                    http_version: _,
                    connect_timeout: _,
                    connections: _,
                    dns_mode: _,
                    bandwidth: _,
                    // If it is one, it is no name of a header, which is an error already.
                    tracked_response_headers: _,
                    response_signal_headers: _,
                    check_md5: _,
                    health_sample_rate: _,
                } = http;
                let mut pem = tls_client.iter().flat_map(|tls| {
                    let TlsClientConfig {
                        client_cert,
                        client_key,
                        ca_cert,
                        verify_server: _,
                        sni_override: _,
                        cipher_list: _,
                        disable_session_resumption: _,
                    } = tls;
                    [client_cert, client_key, ca_cert]
                });
                let body = body.as_ref().map_or([].as_slice(), |body| &body.0);
                options.extend([
                    (
                        "protocol.headers",
                        headers.iter().any(|(n, v)| is_one(n) || is_one(v)),
                    ),
                    ("protocol.body", std::str::from_utf8(body).is_ok_and(is_one)),
                    (
                        "protocol.tls_client",
                        pem.any(|pem| pem.as_ref().is_some_and(|pem| is_one(pem.reveal()))),
                    ),
                ]);
            }
            ProtocolConfig::Redis(redis) => {
                let RedisProtocolConfig {
                    password,
                    command,
                    args,
                    db: _,
                    connections: _,
                } = redis;
                let password = password.as_ref().map(Secret::reveal);
                options.extend([
                    ("protocol.password", password.is_some_and(is_one)),
                    ("protocol.command", is_one(command)),
                    ("protocol.args", any(args)),
                ]);
            }
            // Payloads are hexadecimal digits, and nothing else is hidden.
            ProtocolConfig::Tcp(TcpProtocolConfig {
                mode: _,
                payload: _,
                framing: _,
                request_size: _,
                response_size: _,
                expect_response: _,
                max_response_bytes: _,
                latency_us: _,
                error_rate: _,
                connections: _,
            }) => {}
            ProtocolConfig::Udp(UdpProtocolConfig {
                payload: _,
                expect_response: _,
                matching: _,
                max_sockets: _,
                loss_timeout: _,
            }) => {}
            ProtocolConfig::Dns(DnsProtocolConfig {
                domains: _,
                query_type: _,
                recursion: _,
            }) => {}
        }
        let mut found = options.into_iter().filter(|(_, is_there)| *is_there);
        found.next().map(|(name, _)| name)
    }

    /// The names of the external signals that the test measures itself. Others
    /// can only come from the control API.
    pub fn measured_signals(&self) -> Vec<&str> {
        let http = self.protocol.http().into_iter();
        let headers = http.flat_map(|http| &http.response_signal_headers);
        headers
            .map(|signal| signal.signal_name())
            .chain(self.external_metrics.iter().map(|s| s.field.as_str()))
            .collect()
    }

    /// The names of the external signals that the rate depends on.
    pub fn used_signals(&self) -> Vec<&str> {
        let RateConfig::Adaptive { constraints, .. } = &self.rate else {
            return Vec::new();
        };
        let metrics = constraints.iter().map(|constraint| match constraint {
            ConstraintConfig::Threshold(c) => &c.metric,
            ConstraintConfig::Setpoint(c) => &c.metric,
        });
        metrics
            .filter_map(|metric| match metric {
                MetricRef::External(signal) => Some(signal.name.as_str()),
                MetricRef::Internal(_) => None,
            })
            .collect()
    }

    /// What there is one of in every result, report or look at a test cannot be there any
    /// number of times, and its names cannot be long.
    fn validate_lists(&self) -> Result<()> {
        let constraints = match &self.rate {
            RateConfig::Adaptive { constraints, .. } => constraints.len(),
            RateConfig::Static { .. } | RateConfig::Step { .. } => 0,
        };
        let http = self.protocol.http();
        let tracked = http.map_or(&[][..], |http| &http.tracked_response_headers);
        let of_responses = http.map_or(&[][..], |http| &http.response_signal_headers);
        for (what, number, most) in [
            (
                "tracked_response_headers (--track-header)",
                tracked.len(),
                MAX_HEADERS,
            ),
            (
                "response_signal_headers (--response-signal)",
                of_responses.len(),
                MAX_HEADERS,
            ),
            ("rate.constraints", constraints, MAX_CONSTRAINTS),
            ("criteria (--require)", self.criteria.len(), MAX_CRITERIA),
        ] {
            if number > most {
                return fail(format!(
                    "{what}: there are {number}, but no more than {most} are supported"
                ));
            }
        }
        let signals = self.measured_signals().into_iter();
        for (what, name) in signals
            .chain(self.used_signals())
            .map(|name| ("the name of a signal", name))
            .chain(
                self.constraint_ids()
                    .map(|id| ("the id of a constraint", id)),
            )
            .chain(
                tracked
                    .iter()
                    .map(|name| ("the name of a tracked header", name.as_str())),
            )
        {
            if name.len() > SignalName::MAX_BYTES {
                return fail(format!(
                    "{what} has {} bytes, but no more than {} are possible",
                    name.len(),
                    SignalName::MAX_BYTES
                ));
            }
        }
        Ok(())
    }

    fn constraint_ids(&self) -> impl Iterator<Item = &str> {
        let constraints = match &self.rate {
            RateConfig::Adaptive { constraints, .. } => constraints.as_slice(),
            RateConfig::Static { .. } | RateConfig::Step { .. } => &[],
        };
        constraints.iter().map(|constraint| match constraint {
            ConstraintConfig::Threshold(c) => c.id.as_str(),
            ConstraintConfig::Setpoint(c) => c.id.as_str(),
        })
    }

    /// The limits on every rate in the configuration. Whether they make sense
    /// together is for `RateConfig::validate` to judge.
    fn validate_rates(&self) -> Result<()> {
        match &self.rate {
            RateConfig::Static { rps } => check_rps("rate.rps", *rps),
            RateConfig::Step { steps } => steps
                .iter()
                .try_for_each(|(at, rps)| check_rps(&format!("rate: rps of step {at:?}"), *rps)),
            RateConfig::Adaptive {
                bounds,
                warmup,
                initial_rps,
                ..
            } => {
                check_rps("rate.bounds.min_rps", bounds.min_rps)?;
                check_rps("rate.bounds.max_rps", bounds.max_rps)?;
                if let Some(w) = warmup {
                    check_rps("rate.warmup.rps", w.rps)?;
                }
                initial_rps.map_or(Ok(()), |rps| check_rps("rate.initial_rps", rps))
            }
        }
    }

    fn validate_targets(&self, protocol: Protocol) -> Result<()> {
        // An HTTP plugin returns full URLs, so it can work without targets.
        // The socket protocols always need an address to fall back on.
        if self.targets.is_empty() && !(protocol == Protocol::Http && self.plugin.is_some()) {
            return fail("at least one target is required");
        }
        for target in &self.targets {
            if protocol == Protocol::Http {
                let implied = Protocol::from_target(target)?;
                if implied != protocol {
                    return fail(format!(
                        "target{} needs a '{implied}' protocol section, but that of this test is for \
                         {protocol}",
                        quoted(target)
                    ));
                }
            }
            check_target(target, protocol)?;
        }
        Ok(())
    }

    /// How long the body of every request is, or `None` if a plugin decides.
    pub fn body_length(&self) -> Option<usize> {
        match self.plugin {
            Some(_) => None,
            None => {
                let body = self.protocol.http().and_then(|http| http.body.as_ref());
                Some(body.map_or(0, |body| body.0.len()))
            }
        }
    }

    fn validate_http(&self, http: &HttpProtocolConfig) -> Result<()> {
        let HttpProtocolConfig {
            method,
            headers,
            body,
            tracked_response_headers,
            response_signal_headers,
            health_sample_rate,
            connect_timeout,
            connections,
            bandwidth,
            tls_client,

            // Whatever can be read is allowed.
            error_threshold: _,
            check_md5: _,
            http_version: _,
            dns_mode: _,
        } = http;
        check_method(method)?;
        if self.plugin.is_some() && *method != HttpProtocolConfig::default().method {
            return fail("method has no effect with a plugin, which generates the whole request");
        }
        if body.is_some() && self.plugin.is_some() {
            return fail("body has no effect with a plugin, which generates the whole request");
        }
        check_duration("connect_timeout", *connect_timeout)?;
        check_fraction("health_sample_rate", *health_sample_rate)?;
        let signals = response_signal_headers.iter().map(|s| &s.header);
        for name in tracked_response_headers.iter().chain(signals) {
            if name.parse::<http::HeaderName>().is_err() {
                return fail("invalid response header name");
            }
        }
        check_headers(Protocol::Http, headers, self.body_length())?;
        if *bandwidth == Some(0) {
            return fail("bandwidth must be greater than zero");
        }
        let limit = connections.max_connections.unwrap_or(0);
        if limit > 0 && connections.connection_policy == ConnectionPolicy::NoReuse {
            return fail(
                "a connection limit does not work with the no-reuse policy: connections stay \
                 open, so no request could be sent once the limit is reached",
            );
        }
        if let Some(tls) = tls_client {
            let TlsClientConfig {
                client_cert,
                client_key,

                // The TLS library judges them when the test is prepared.
                ca_cert: _,
                cipher_list: _,
                sni_override: _,
                // Whatever can be read is allowed.
                verify_server: _,
                disable_session_resumption: _,
            } = tls;
            // A plugin returns full URLs, which may well be https.
            if self.plugin.is_none() && !self.targets.iter().any(|t| is_encrypted(t)) {
                return fail("tls_client has no effect without an https:// target or a plugin");
            }
            if client_cert.is_some() != client_key.is_some() {
                return fail("tls_client: client_cert and client_key must be given together");
            }
        }
        Ok(())
    }

    fn validate_protocol(&self) -> Result<()> {
        // A plugin replaces the generated request, so the options describing
        // that request are only required without one.
        let has_plugin = self.plugin.is_some();
        match &self.protocol {
            ProtocolConfig::Http(http) => self.validate_http(http),
            // Nothing would notice a refusal: the kernel takes the data before
            // the server has answered at all.
            ProtocolConfig::Tcp(tcp) if tcp.connections.tcp_fast_open && !tcp.awaits_replies() => {
                fail(
                    "tcp: connections.tcp_fast_open needs requests that wait for a reply: it does not \
                     work in the modes sink and bidir, or without expect_response",
                )
            }
            ProtocolConfig::Tcp(tcp) => {
                let policy = &tcp.connections.connection_policy;
                if tcp.mode == TcpTestMode::CRR && *policy != ConnectionPolicy::KeepAlive {
                    return fail(
                        "tcp: connections.connection_policy (--connection-policy, --conn-lifetime) has \
                         no effect in mode crr, where every request has a connection of its own; \
                         leave it out, or use mode rr",
                    );
                }
                validate_tcp(tcp, has_plugin)
            }
            ProtocolConfig::Udp(udp) => {
                let UdpProtocolConfig {
                    payload,
                    expect_response,
                    matching,
                    max_sockets,
                    loss_timeout,
                } = udp;
                let len = payload.len();
                let (max, with_number) = match matching {
                    UdpMatching::Raw => (MAX_UDP_PAYLOAD, ""),
                    UdpMatching::Sequenced => (
                        MAX_UDP_PAYLOAD - UDP_SEQUENCE_NUMBER,
                        " with sequenced matching, which adds a number of 8 bytes",
                    ),
                };
                if len > max {
                    return fail(format!(
                        "udp: payload is {len} bytes, the maximum is {max}{with_number}"
                    ));
                }
                if *max_sockets == Some(0) {
                    return fail("udp: max_sockets must be at least 1");
                }
                check_duration("udp: loss_timeout", *loss_timeout)?;
                // Both are about waiting for replies, and the first is about
                // sockets that wait for a reply of their own.
                let has_limit = max_sockets.is_some();
                let has_timeout = *loss_timeout != UdpProtocolConfig::default().loss_timeout;
                let no_effect = |name, reason| fail(format!("udp: {name} has no effect {reason}"));
                match (*expect_response, matching) {
                    (false, _) if has_limit => no_effect("max_sockets", "without expect_response"),
                    (false, _) if has_timeout => {
                        no_effect("loss_timeout", "without expect_response")
                    }
                    (true, UdpMatching::Sequenced) if has_limit => {
                        no_effect("max_sockets", "with sequenced matching")
                    }
                    _ => Ok(()),
                }
            }
            ProtocolConfig::Dns(dns) => {
                let DnsProtocolConfig {
                    domains,
                    // Whatever can be read is allowed.
                    query_type: _,
                    recursion: _,
                } = dns;
                if domains.is_empty() && !has_plugin {
                    return fail("dns: at least one domain is required");
                }
                domains.iter().try_for_each(|d| validate_domain(d))
            }
            ProtocolConfig::Redis(redis) => {
                let RedisProtocolConfig {
                    command,
                    // In `validate`.
                    connections: _,
                    // Whatever can be read is allowed.
                    password: _,
                    args: _,
                    db: _,
                } = redis;
                if command.trim().is_empty() && !has_plugin {
                    return fail("redis: command must not be empty");
                }
                Ok(())
            }
        }
    }
}

fn check_connections(connections: &ConnectionConfig) -> Result<()> {
    let ConnectionConfig {
        connection_policy,
        // Whether they fit the other options depends on the protocol, which looks at them.
        max_connections: _,
        tcp_fast_open: _,
    } = connections;
    if let ConnectionPolicy::Mixed {
        persistent_ratio,
        connection_lifetime,
    } = connection_policy
    {
        check_fraction("connection_policy.persistent_ratio", *persistent_ratio)?;
        if let Some(dist) = connection_lifetime {
            dist.validate().map_err(|e| {
                NetAnvilError::Config(format!("connection_policy.connection_lifetime: {e}"))
            })?;
        }
    }
    Ok(())
}

/// The most headers that can be configured. A request holds a few more at most,
/// far below what the client can store.
pub const MAX_HEADERS: usize = 1000;

/// The most pass/fail criteria. A result has a verdict on each of them.
pub const MAX_CRITERIA: usize = 1000;

/// The most constraints of an adaptive rate. Each has its own metrics, and all of them are
/// looked at in each control interval.
pub const MAX_CONSTRAINTS: usize = 100;

/// Check headers to be added to every request of a test, whether it is about to
/// start or already running. `body_length` is that of every request, or `None`
/// if a plugin decides it.
pub fn check_headers(
    protocol: Protocol,
    headers: &[(String, String)],
    body_length: Option<usize>,
) -> Result<()> {
    if protocol != Protocol::Http && !headers.is_empty() {
        return fail("headers are only supported for HTTP");
    }
    if headers.len() > MAX_HEADERS {
        return fail(format!(
            "{} headers are more than the {MAX_HEADERS} that are supported",
            headers.len()
        ));
    }
    let mut lengths = 0;
    for (number, (name, value)) in (1..).zip(headers) {
        let Ok(name) = name.parse::<http::HeaderName>() else {
            // It may be a whole header, with a password in it.
            return fail(format!("invalid header name (header {number})"));
        };
        if value.parse::<http::HeaderValue>().is_err() {
            return fail(format!("invalid value for header '{name}'"));
        }
        // With HTTP/2, the host becomes part of the address.
        if name == http::header::HOST && value.parse::<http::uri::Authority>().is_err() {
            return fail(format!("invalid value for header '{name}'"));
        }
        if name == http::header::CONTENT_LENGTH {
            lengths += 1;
            check_content_length(value, body_length)?;
        }
    }
    if lengths > 1 {
        return fail("header 'content-length' is given more than once");
    }
    Ok(())
}

/// A length that does not fit the body fails every request with HTTP/2, and
/// with HTTP/1 leaves the server waiting or cuts the body short.
fn check_content_length(value: &str, body_length: Option<usize>) -> Result<()> {
    let digits = !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    let Some(length) = digits.then(|| value.parse::<usize>().ok()).flatten() else {
        return fail("invalid value for header 'content-length'");
    };
    match body_length {
        Some(body) if body != length => fail(format!(
            "header 'content-length' is {length}, but the body of each request has {body} bytes; \
             without the header, the right one is sent where one is needed"
        )),
        _ => Ok(()),
    }
}

/// Methods are case-sensitive, so `get` is not GET but a method that hardly any
/// server knows.
fn check_method(method: &str) -> Result<()> {
    const COMMON: [&str; 9] = [
        "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH",
    ];
    if method.parse::<http::Method>().is_err() {
        return fail(format!("invalid HTTP method '{method}'"));
    }
    let same = |m: &&&str| m.eq_ignore_ascii_case(method) && **m != method;
    match COMMON.iter().find(same) {
        Some(m) => fail(format!("HTTP method '{method}' has to be written as '{m}'")),
        None => Ok(()),
    }
}

fn validate_tcp(tcp: &TcpProtocolConfig, has_plugin: bool) -> Result<()> {
    let config = |e: String| NetAnvilError::Config(format!("tcp: {e}"));
    let TcpProtocolConfig {
        mode,
        payload,
        framing,
        request_size,
        response_size,
        expect_response,
        max_response_bytes,
        latency_us,
        error_rate,
        // In `validate` and `validate_protocol`.
        connections: _,
    } = tcp;
    framing.validate().map_err(config)?;
    request_size
        .validate()
        .map_err(|e| config(format!("request_size: {e}")))?;
    response_size
        .validate()
        .map_err(|e| config(format!("response_size: {e}")))?;
    let len = payload.len();
    match framing {
        TcpFraming::Raw => {}
        TcpFraming::LengthPrefixed { width } => {
            let max = (1u64 << (8 * u32::from(*width))) - 1;
            if len as u64 > max {
                return fail(format!(
                    "tcp: payload of {len} bytes does not fit a {width}-byte length prefix; use \
                     {}",
                    match (*width, len) {
                        (1, ..=0xFFFF) => "framing length-prefix:2",
                        (1 | 2, _) => "framing length-prefix:4",
                        _ => "a shorter payload",
                    }
                ));
            }
        }
        TcpFraming::FixedSize(size) => {
            if len > *size {
                return fail(format!(
                    "tcp: payload of {len} bytes does not fit framing fixed:{size}; use a shorter \
                     payload or framing fixed:{len}"
                ));
            }
        }
        TcpFraming::Delimiter(delimiter) => {
            if let Some(at) = early_end(payload, delimiter) {
                return fail(format!(
                    "tcp: the delimiter '{}' already occurs at byte {at} of the payload, where the \
                     message would end; use another delimiter, or framing length-prefix or raw",
                    delimiter.escape_ascii()
                ));
            }
        }
    }
    // Of the modes with a protocol header, only some have single responses that
    // a server could delay or cut.
    let answers = matches!(mode, TcpTestMode::RR | TcpTestMode::CRR);
    let is_echo = *mode == TcpTestMode::Echo;
    let sends_only = *mode == TcpTestMode::Sink;
    let receives_only = *mode == TcpTestMode::Source;
    let default = TcpProtocolConfig::default();
    let ignored = [
        ("framing", !is_echo && *framing != TcpFraming::Raw),
        ("expect_response", !is_echo && !*expect_response),
        (
            "max_response_bytes",
            !is_echo && *max_response_bytes != default.max_response_bytes,
        ),
        ("payload_hex", receives_only && !payload.is_empty()),
        (
            "request_size",
            (is_echo || receives_only) && !request_size.is_zero(),
        ),
        (
            "response_size",
            (is_echo || sends_only) && !response_size.is_zero(),
        ),
        (
            "latency_us",
            latency_us.is_some() && !answers && !receives_only,
        ),
        ("error_rate", error_rate.is_some() && !answers),
    ];
    if let Some((name, _)) = ignored.iter().find(|(_, ignored)| *ignored) {
        return fail(format!(
            "tcp: {name} has no effect in mode {}",
            mode.names()
        ));
    }
    if answers && !has_plugin && !payload.is_empty() && request_size.is_zero() {
        return fail(format!(
            "tcp: payload_hex has no effect with a request_size of 0 in mode {}; set request_size \
             to the size of the payload, which is {} bytes",
            mode.names(),
            payload.len()
        ));
    }
    if *max_response_bytes != default.max_response_bytes {
        let limit = "tcp: max_response_bytes (--max-response-bytes)";
        if *max_response_bytes == 0 {
            return fail(format!("{limit} must be at least 1"));
        }
        if !*expect_response {
            return fail(format!("{limit} has no effect without expect_response"));
        }
        if matches!(framing, TcpFraming::Raw | TcpFraming::FixedSize(_)) {
            return fail(format!(
                "{limit} has no effect with {} framing, which defines the size of the response; \
                 it is for length-prefix and delimiter",
                framing
            ));
        }
    }
    // Such a test would pass without having tested anything.
    let sends_nothing = request_size.is_zero() && payload.is_empty() && !has_plugin;
    let missing = match mode {
        // Other framings send at least a length or a delimiter.
        TcpTestMode::Echo if payload.is_empty() && !has_plugin => {
            matches!(framing, TcpFraming::Raw).then_some("a payload")
        }
        TcpTestMode::Echo => None,
        TcpTestMode::RR | TcpTestMode::CRR => {
            (request_size.is_zero() && response_size.is_zero() && !has_plugin)
                .then_some("a request size or a response size")
        }
        TcpTestMode::Sink | TcpTestMode::Bidir => {
            sends_nothing.then_some("a request size or a payload")
        }
        TcpTestMode::Source => response_size.is_zero().then_some("a response size"),
    };
    if let Some(missing) = missing {
        return fail(format!(
            "tcp: the test would not transfer anything: mode {} needs {missing}",
            mode.names()
        ));
    }
    match *error_rate {
        Some(rate) if rate > 10_000 => fail(format!(
            "tcp: error_rate is per 10,000 requests and must not exceed 10000, got {rate}"
        )),
        _ => Ok(()),
    }
}

/// Where a message of `payload` and `delimiter` would end before the end of
/// `payload`.
fn early_end(payload: &[u8], delimiter: &[u8]) -> Option<usize> {
    let ends_at = |window: &[u8]| window == delimiter;
    payload
        .windows(delimiter.len())
        .position(ends_at)
        .or_else(|| {
            // The last bytes of the payload can combine with the delimiter.
            let from = payload.len().saturating_sub(delimiter.len() - 1);
            let end = [&payload[from..], delimiter].concat();
            let at = from + end.windows(delimiter.len()).position(ends_at)?;
            (at < payload.len()).then_some(at)
        })
}

fn validate_domain(domain: &str) -> Result<()> {
    let name = domain.strip_suffix('.').unwrap_or(domain);
    // "." alone is the root zone, which is a valid name to query.
    if domain == "." {
        return Ok(());
    }
    if name.is_empty() || name.len() > 253 {
        return fail(format!("dns: invalid domain name '{domain}'"));
    }
    match name.split('.').find(|l| l.is_empty() || l.len() > 63) {
        Some(label) => fail(format!(
            "dns: invalid domain name '{domain}': label '{label}' must be 1 to 63 bytes"
        )),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::*;
    use crate::distribution::ValueDistribution;
    use crate::dns_spec::DnsQueryType;
    use crate::MetricsSource;
    use crate::PluginType;

    fn with(edit: impl FnOnce(&mut TestConfig)) -> Result<()> {
        let mut config = TestConfig::default();
        edit(&mut config);
        config.validate()
    }

    fn with_http(edit: impl FnOnce(&mut HttpProtocolConfig)) -> Result<()> {
        with(|c| edit(c.protocol.http_mut().unwrap()))
    }

    fn tcp(edit: impl FnOnce(&mut TcpProtocolConfig)) -> Result<()> {
        let mut options = TcpProtocolConfig {
            payload: b"ping".to_vec(),
            ..Default::default()
        };
        edit(&mut options);
        with(|c| {
            c.targets = vec!["tcp://127.0.0.1:9".into()];
            c.protocol = ProtocolConfig::Tcp(options);
        })
    }

    #[test]
    fn a_test_has_only_so_many_parts_with_short_names() {
        let list = |item: &dyn Fn(usize) -> serde_json::Value, number: usize| {
            (0..number).map(item).collect::<serde_json::Value>()
        };
        let check = |field: &str, value: serde_json::Value| {
            let mut config = serde_json::json!({
                "targets": ["http://a"],
                "duration": "10s",
                "rate": {"type": "Static", "rps": 1.0},
            });
            match field {
                "constraints" => {
                    config["rate"] = serde_json::json!({
                        "type": "Adaptive", "initial_rps": 1.0, "constraints": value,
                        "bounds": {"min_rps": 1.0, "max_rps": 9.0},
                    });
                }
                "criteria" => config[field] = value,
                _ => config["protocol"] = serde_json::json!({"type": "Http", field: value}),
            }
            let config: TestConfig = serde_json::from_value(config).unwrap();
            config.validate().map_err(|e| e.to_string())
        };
        let signal = |i| serde_json::json!({ "header": format!("x-{i}") });
        let constraint = |id: String, signal: String| {
            serde_json::json!({
                "type": "Threshold", "id": id, "threshold": 1.0,
                "metric": {"name": signal, "direction": "HigherIsWorse"},
            })
        };
        let latency = |i: usize| constraint(i.to_string(), "x".into());
        for (field, item, most) in [
            (
                "tracked_response_headers",
                &|i: usize| serde_json::Value::String(format!("x-{i}")),
                1000,
            ),
            ("response_signal_headers", &signal, 1000),
            ("criteria", &|_| "error-rate < 1".into(), 1000),
            ("constraints", &latency, 100),
        ]
            as [(&str, &dyn Fn(usize) -> serde_json::Value, usize); 4]
        {
            check(field, list(item, most)).unwrap_or_else(|e| panic!("{field}: {e}"));
            let error = check(field, list(item, most + 1)).unwrap_err();
            assert!(error.contains(&format!("no more than {most}")), "{error}");
        }
        let long = |bytes| "x".repeat(bytes);
        for (bytes, is_possible) in [(256, true), (257, false)] {
            for (field, value) in [
                (
                    "response_signal_headers",
                    serde_json::json!([{"header": "x", "signal_name": long(bytes)}]),
                ),
                ("tracked_response_headers", serde_json::json!([long(bytes)])),
                (
                    "constraints",
                    serde_json::json!([constraint(long(bytes), "x".into())]),
                ),
                (
                    "constraints",
                    serde_json::json!([constraint("x".into(), long(bytes))]),
                ),
            ] {
                let result = check(field, value);
                assert_eq!(result.is_ok(), is_possible, "{field}: {result:?}");
            }
        }
    }

    #[test]
    fn headers_that_would_fail_every_request_are_refused() {
        let check = |headers: &[(&str, &str)], body| {
            let owned = |(k, v): &(&str, &str)| (k.to_string(), v.to_string());
            let headers: Vec<_> = headers.iter().map(owned).collect();
            check_headers(Protocol::Http, &headers, body)
        };
        for host in ["example.org", "example.org:81", "[::1]:80"] {
            check(&[("Host", host)], Some(0)).unwrap();
        }
        for host in ["a b", "", "a/b"] {
            check(&[("host", host)], Some(0)).unwrap_err();
        }
        check(&[("Content-Length", "0")], Some(0)).unwrap();
        check(&[("content-length", "3")], Some(3)).unwrap();
        check(&[("content-length", "3")], None).unwrap();
        for value in ["5", "abc", "+3", "", "99999999999999999999999"] {
            check(&[("content-length", value)], Some(3)).unwrap_err();
        }
        check(&[("content-length", "abc")], None).unwrap_err();
        check(&[("content-length", "3"), ("Content-Length", "3")], Some(3)).unwrap_err();
        check(&vec![("x", "1"); MAX_HEADERS], Some(0)).unwrap();
        check(&vec![("x", "1"); MAX_HEADERS + 1], Some(0)).unwrap_err();
    }

    /// The start of a test checks against its own body.
    #[test]
    fn a_configured_content_length_has_to_fit_the_configured_body() {
        let length = |body: Option<&str>, length: &str| {
            with_http(|c| {
                c.method = "POST".into();
                c.body = body.map(|body| RequestBody(body.into()));
                c.headers = vec![("content-length".into(), length.into())];
            })
        };
        length(Some("abc"), "3").unwrap();
        length(None, "0").unwrap();
        length(Some("abc"), "5").unwrap_err();
        length(None, "5").unwrap_err();
    }

    #[track_caller]
    #[test]
    fn http_methods_have_their_usual_case() {
        for method in ["GET", "PATCH", "PURGE", "m-search"] {
            with_http(|c| c.method = method.into()).unwrap();
        }
        for method in ["get", "Post", "oPTIONS"] {
            let upper = format!("'{}'", method.to_uppercase());
            rejects(with_http(|c| c.method = method.into()), &upper);
        }
    }

    /// Ignoring them would test something else than was asked for.
    #[test]
    fn options_without_effect_on_the_protocol_are_errors() {
        let fields = |protocol: &str| {
            let json = format!("{{\"type\": \"{protocol}\"}}");
            let protocol: ProtocolConfig = serde_json::from_str(&json).unwrap();
            let is_there = protocol.connections().is_some();
            assert_eq!(protocol.kind().facts().has_connections(), is_there);
            match serde_json::to_value(protocol).unwrap() {
                serde_json::Value::Object(fields) => fields,
                other => panic!("{other}"),
            }
        };
        for protocol in Protocol::ALL.iter().filter(|p| **p != Protocol::Http) {
            let mut kind = protocol.name().to_owned();
            kind[..1].make_ascii_uppercase();
            let name = ["Tcp", "Udp", "Dns", "Redis"];
            let name = name.iter().find(|n| **n == kind).unwrap();
            let own = fields(name);
            let http = fields("Http");
            let http_only = http.iter().filter(|(field, _)| !own.contains_key(*field));
            let expected = http.len() - 1 - usize::from(own.contains_key("connections"));
            assert_eq!(http_only.clone().count(), expected);
            for (field, value) in http_only {
                let mut test = own.clone();
                test.insert(field.clone(), value.clone());
                let error = serde_json::from_value::<ProtocolConfig>(test.into()).unwrap_err();
                let expected = format!("unknown field `{field}`");
                assert!(error.to_string().contains(&expected), "{error}");
            }
        }
    }

    fn rejects(result: Result<()>, expected: &str) {
        let err = result.expect_err("must be rejected").to_string();
        assert!(
            err.contains(expected),
            "{err:?} should mention {expected:?}"
        );
    }

    #[test]
    fn a_connection_limit_needs_a_policy_that_frees_connections() {
        let check = |policy: ConnectionPolicy, limit| {
            with_http(|c| {
                c.connections.connection_policy = policy;
                c.connections.max_connections = limit;
            })
        };
        check(ConnectionPolicy::NoReuse, None).unwrap();
        check(ConnectionPolicy::NoReuse, Some(0)).unwrap();
        rejects(check(ConnectionPolicy::NoReuse, Some(5)), "no-reuse");
        check(ConnectionPolicy::AlwaysNew, Some(5)).unwrap();
    }

    #[test]
    fn response_header_names_are_checked() {
        let track = |name: &str| with_http(|c| c.tracked_response_headers = vec![name.into()]);
        track("X-Cache").unwrap();
        rejects(track("X Cache"), "invalid response header name");
        let signal = |header: &str| {
            with_http(|c| {
                c.response_signal_headers = vec![ResponseSignalConfig {
                    header: header.into(),
                    signal_name: None,
                    aggregation: Default::default(),
                }]
            })
        };
        signal("X-Load").unwrap();
        rejects(signal(""), "response header name");
    }

    #[test]
    fn default_config_is_valid() {
        TestConfig::default().validate().unwrap();
        tcp(|_| {}).unwrap();
    }

    #[test]
    fn targets() {
        rejects(with(|c| c.targets.clear()), "at least one target");
        rejects(with(|c| c.targets = vec!["nope".into()]), "'nope'");
        rejects(
            with(|c| c.targets = vec!["tcp://127.0.0.1:1".into()]),
            "'tcp' protocol section",
        );
        rejects(
            with(|c| {
                c.targets = vec!["http://127.0.0.1:1".into()];
                c.protocol = ProtocolConfig::Redis(Default::default());
            }),
            "expected 'redis'",
        );
        // Host names are accepted without being looked up.
        with(|c| {
            c.targets = vec!["redis://no-such-host.invalid:6379".into()];
            c.protocol = ProtocolConfig::Redis(Default::default());
        })
        .unwrap();
    }

    #[test]
    fn limits_that_are_reached_from_the_start_are_refused() {
        type Limit = fn(&mut TestConfig) -> &mut Option<u64>;
        let limits: [(Limit, &str); 4] = [
            (|c| &mut c.max_requests, "max_requests"),
            (|c| &mut c.max_errors, "max_errors"),
            (|c| &mut c.max_refused, "max_refused"),
            (|c| &mut c.max_bytes, "max_bytes"),
        ];
        for (limit, name) in limits {
            rejects(with(|c| *limit(c) = Some(0)), name);
            with(|c| *limit(c) = Some(1)).unwrap();
        }
    }

    #[test]
    fn durations_and_rates() {
        rejects(with(|c| c.duration = Duration::ZERO), "duration");
        let day = Duration::from_secs(24 * 3600);
        with(|c| c.duration = 365 * day).unwrap();
        with(|c| c.drain_timeout = Some(365 * day)).unwrap();
        for too_long in [366 * day, Duration::MAX] {
            rejects(with(|c| c.duration = too_long), "duration");
            rejects(with(|c| c.drain_timeout = Some(too_long)), "drain_timeout");
        }
        rejects(with(|c| c.timeout = Some(Duration::ZERO)), "timeout");
        for millis in [0, 999, 60_001, 300_000_000_000] {
            rejects(
                with(|c| c.control_interval = Duration::from_millis(millis)),
                "control_interval must be between 1s and 60s",
            );
        }
        for secs in [1, 60] {
            with(|c| c.control_interval = Duration::from_secs(secs)).unwrap();
        }
        rejects(with(|c| c.cores = 100_000), "cores");
        rejects(with(|c| c.warmup = Some(c.duration)), "nothing to measure");
        let static_rate = |rps| with(|c| c.rate = RateConfig::Static { rps });
        let steps = |rps| {
            with(|c| {
                c.rate = RateConfig::Step {
                    steps: vec![(Duration::ZERO, rps), (Duration::from_secs(1), 5.0)],
                }
            })
        };
        for rps in [1e-300, -1.0, 1e10, f64::NAN, f64::INFINITY] {
            rejects(static_rate(rps), "rps");
            rejects(steps(rps), "rps");
        }
        for rps in [0.0, MIN_RPS, MAX_RPS] {
            static_rate(rps).unwrap();
            steps(rps).unwrap();
        }
        rejects(
            with(|c| c.rate = RateConfig::Step { steps: vec![] }),
            "step",
        );
    }

    #[test]
    fn http_options() {
        rejects(with_http(|c| c.method = "GE T".into()), "GE T");
        rejects(
            with_http(|c| c.headers = vec![("bad name".into(), "x".into())]),
            "invalid header name (header 1)",
        );
        rejects(
            with_http(|c| c.headers = vec![("x".into(), "a\nb".into())]),
            "header 'x'",
        );
        rejects(with_http(|c| c.bandwidth = Some(0)), "bandwidth");
        rejects(
            with_http(|c| c.health_sample_rate = 1.5),
            "health_sample_rate",
        );
        rejects(
            with_http(|c| c.health_sample_rate = f64::NAN),
            "health_sample_rate",
        );
    }

    #[test]
    fn external_metrics_need_a_url() {
        let given = |url: &str| {
            with(|c| {
                c.external_metrics = Some(MetricsSource {
                    url: url.into(),
                    field: "load".into(),
                });
            })
        };
        given("http://127.0.0.1/load").unwrap();
        for url in ["127.0.0.1/load", "file:///load", "http://"] {
            rejects(given(url), "URL of the external metrics");
        }
    }

    #[test]
    fn plugin_source_is_compact_in_json() {
        let source: Vec<u8> = (0..=255).cycle().take(30_000).collect();
        let plugin = PluginConfig {
            plugin_type: PluginType::Wasm,
            source: source.clone(),
            limits: PluginLimits::default(),
        };
        let json = serde_json::to_string(&plugin).unwrap();
        assert!(json.len() < source.len() * 3 / 2, "{}", json.len());
        let read = |json: &str| serde_json::from_str::<PluginConfig>(json);
        assert_eq!(read(&json).unwrap().source, source);
        let array = r#"{"plugin_type": "Lua", "source": [97, 98]}"#;
        assert_eq!(read(array).unwrap().source, b"ab");
        for bad in [r#""a b""#, "[256]", "5"] {
            let json = format!(r#"{{"plugin_type": "Lua", "source": {bad}}}"#);
            assert!(read(&json).is_err(), "{bad}");
        }
    }

    #[test]
    fn plugins() {
        let plugin = |plugin_type, source: &[u8]| {
            Some(PluginConfig {
                plugin_type,
                source: source.to_vec(),
                limits: PluginLimits::default(),
            })
        };
        for (limits, name) in [
            (
                r#"{"load_timeout": "60001ms"}"#,
                "load_timeout must be between 1ms and 60s, got 60.001s",
            ),
            (r#"{"call_timeout": "0s"}"#, "call_timeout"),
            (r#"{"call_timeout": "10.001s"}"#, "call_timeout"),
            (r#"{"memory_mb": 15}"#, "memory_mb"),
            (r#"{"memory_mb": 2049}"#, "memory_mb"),
        ] {
            let limits: PluginLimits = serde_json::from_str(limits).unwrap();
            let config = with(|c| {
                c.plugin = plugin(PluginType::Lua, b"x");
                c.plugin.as_mut().unwrap().limits = limits;
            });
            rejects(config, name);
        }
        rejects(with(|c| c.plugin = plugin(PluginType::Lua, b"")), "empty");
        rejects(
            with(|c| c.plugin = plugin(PluginType::Lua, b"\xff")),
            "UTF-8",
        );
        rejects(
            with(|c| {
                c.targets = vec!["udp://127.0.0.1:1".into()];
                c.protocol = ProtocolConfig::Udp(UdpProtocolConfig {
                    payload: vec![],
                    ..Default::default()
                });
                c.plugin = plugin(PluginType::Hybrid, b"x");
            }),
            "hybrid",
        );
        rejects(
            with(|c| {
                c.plugin = plugin(PluginType::Hybrid, b"x");
                c.plugin.as_mut().unwrap().limits.call_timeout = Duration::from_millis(5);
            }),
            "call_timeout has no effect with a hybrid plugin",
        );
        with(|c| {
            c.targets.clear();
            c.plugin = plugin(PluginType::Lua, b"x");
        })
        .unwrap();
        rejects(
            with(|c| {
                c.protocol.http_mut().unwrap().method = "POST".into();
                c.plugin = plugin(PluginType::Lua, b"x");
            }),
            "method has no effect with a plugin",
        );
    }

    #[test]
    fn tcp_tests_that_would_not_transfer_anything_are_refused() {
        let zero = || ValueDistribution::Uniform { min: 0, max: 0 };
        for (mode, edit, needs) in [
            ("echo", None, Some("a payload")),
            ("rr", None, Some("a request size or a response size")),
            ("crr", None, Some("a request size or a response size")),
            ("stream", None, Some("a request size or a payload")),
            ("bidir", None, Some("a request size or a payload")),
            ("maerts", None, Some("a response size")),
            ("rr", Some("payload"), Some("request_size of 0")),
            ("crr", Some("payload"), Some("request_size of 0")),
            // These are ignored, so they are no replacement.
            ("maerts", Some("payload"), Some("payload_hex")),
            ("maerts", Some("request"), Some("request_size")),
            ("echo", Some("request"), Some("request_size")),
            ("echo", Some("framing"), None),
            ("echo", Some("payload"), None),
            ("rr", Some("request"), None),
            ("crr", Some("response"), None),
            ("stream", Some("request"), None),
            ("bidir", Some("payload"), None),
            ("maerts", Some("response"), None),
        ] {
            let result = tcp(|t| {
                t.mode = mode.parse().unwrap();
                t.payload.clear();
                t.request_size = zero();
                t.response_size = ValueDistribution::Fixed(0);
                match edit {
                    Some("payload") => t.payload = vec![1],
                    Some("request") => {
                        t.request_size = ValueDistribution::Normal {
                            mean: 0.0,
                            stddev: 1.0,
                        }
                    }
                    Some("response") => t.response_size = ValueDistribution::Fixed(1),
                    Some("framing") => t.framing = TcpFraming::LengthPrefixed { width: 2 },
                    _ => {}
                }
            });
            match needs {
                Some(needs) => rejects(result, needs),
                None => result.unwrap(),
            }
        }
    }

    /// The size decides how much is sent. A plugin brings its own payload.
    #[test]
    fn a_tcp_payload_needs_a_request_size_to_be_sent() {
        for (mode, is_exchange) in [("rr", true), ("crr", true), ("stream", false)] {
            let result = |request_size, has_plugin| {
                let options = TcpProtocolConfig {
                    mode: mode.parse().unwrap(),
                    payload: b"ping".to_vec(),
                    request_size: ValueDistribution::Fixed(request_size),
                    response_size: ValueDistribution::Fixed(if is_exchange { 9 } else { 0 }),
                    ..Default::default()
                };
                validate_tcp(&options, has_plugin)
            };
            match is_exchange {
                true => rejects(result(0, false), "size of the payload, which is 4 bytes"),
                false => result(0, false).unwrap(),
            }
            result(4, false).unwrap();
            result(0, true).unwrap();
        }
    }

    #[test]
    fn only_adaptive_rates_have_decisions_to_trace() {
        let traced = |rate| {
            with(|c| {
                c.rate = rate;
                c.control_trace = Some("trace.jsonl".into());
            })
        };
        let steps = vec![(Duration::ZERO, 5.0)];
        for rate in [RateConfig::Static { rps: 5.0 }, RateConfig::Step { steps }] {
            rejects(traced(rate), "control_trace has no effect");
        }
        let adaptive = serde_json::json!({ "type": "Adaptive",
            "bounds": {"min_rps": 20.0, "max_rps": 50.0},
            "constraints": [{
                "type": "Threshold", "id": "errors", "metric": "ErrorRate", "threshold": 5.0,
            }],
        });
        traced(serde_json::from_value(adaptive).unwrap()).unwrap();
    }

    #[test]
    fn fast_open_needs_replies() {
        for (mode, expect_response, is_valid) in [
            ("echo", true, true),
            ("echo", false, false),
            ("rr", true, true),
            ("crr", true, true),
            ("stream", true, false),
            ("maerts", true, true),
            ("bidir", true, false),
        ] {
            let options = TcpProtocolConfig {
                connections: ConnectionConfig {
                    tcp_fast_open: true,
                    ..Default::default()
                },
                mode: mode.parse().unwrap(),
                expect_response,
                response_size: ValueDistribution::Fixed(if mode == "echo" { 0 } else { 5 }),
                payload: if mode == "maerts" { vec![] } else { vec![1] },
                request_size: match mode {
                    "echo" | "maerts" => ValueDistribution::Fixed(0),
                    _ => ValueDistribution::Fixed(1),
                },
                ..Default::default()
            };
            let result = with(|c| {
                c.targets = vec!["tcp://127.0.0.1:9".into()];
                c.protocol = ProtocolConfig::Tcp(options);
            });
            match is_valid {
                true => result.unwrap(),
                false => rejects(result, "tcp_fast_open needs requests that wait for a reply"),
            }
        }
    }

    /// Accepting an option means that it has an effect.
    #[test]
    fn tcp_options_have_to_fit_the_mode() {
        type Edit = fn(&mut TcpProtocolConfig);
        let options: [(&str, Edit, &str); 8] = [
            (
                "framing",
                |t| t.framing = TcpFraming::LengthPrefixed { width: 2 },
                "echo",
            ),
            ("expect_response", |t| t.expect_response = false, "echo"),
            (
                "payload_hex",
                |t| t.payload = vec![1],
                "echo rr crr stream bidir",
            ),
            (
                "request_size",
                |t| t.request_size = ValueDistribution::Fixed(9),
                "rr crr stream bidir",
            ),
            (
                "response_size",
                |t| t.response_size = ValueDistribution::Fixed(9),
                "rr crr maerts bidir",
            ),
            ("latency_us", |t| t.latency_us = Some(5), "rr crr maerts"),
            ("error_rate", |t| t.error_rate = Some(5), "rr crr"),
            (
                "max_response_bytes",
                |t| {
                    if t.mode == TcpTestMode::Echo {
                        t.framing = TcpFraming::LengthPrefixed { width: 4 };
                    }
                    t.max_response_bytes = 5;
                },
                "echo",
            ),
        ];
        for mode in ["echo", "rr", "crr", "stream", "maerts", "bidir"] {
            // Something to transfer.
            let needed = match mode {
                "echo" => 2,
                "maerts" => 4,
                _ => 3,
            };
            for (name, edit, modes) in options {
                let result = tcp(|t| {
                    t.mode = mode.parse().unwrap();
                    t.payload.clear();
                    options[needed].1(t);
                    edit(t);
                });
                match modes.split(' ').any(|m| m == mode) {
                    true => result.unwrap(),
                    false => rejects(result, &format!("tcp: {name} has no effect in mode")),
                }
            }
        }
    }

    #[test]
    fn payloads_have_to_fit_the_framing() {
        let framed = |framing: TcpFraming, payload: &[u8]| {
            tcp(|t| {
                t.framing = framing;
                t.payload = payload.to_vec();
            })
        };
        let prefix = |width| TcpFraming::LengthPrefixed { width };
        framed(prefix(1), &[0; 255]).unwrap();
        rejects(framed(prefix(1), &[0; 256]), "use framing length-prefix:2");
        rejects(framed(prefix(1), &[0; 65536]), "length-prefix:4");
        rejects(framed(prefix(2), &[0; 65536]), "length-prefix:4");
        framed(TcpFraming::FixedSize(4), b"ping").unwrap();
        rejects(framed(TcpFraming::FixedSize(3), b"ping"), "fixed:4");

        let delimited = |by: &[u8], payload: &[u8]| {
            let framing = TcpFraming::Delimiter(by.to_vec());
            framed(framing, payload)
        };
        for payload in [&b"PING"[..], b"PING\r", b"\n\r", b""] {
            delimited(b"\r\n", payload).unwrap();
        }
        rejects(
            delimited(b"\r\n", b"PING\r\n"),
            "'\\r\\n' already occurs at byte 4",
        );
        rejects(delimited(b"\n", b"\na"), "at byte 0");
        // The message is "abbb", and its first "bb" is one byte early.
        rejects(delimited(b"bb", b"ab"), "at byte 1");
    }

    #[test]
    fn a_connection_per_request_leaves_nothing_to_a_policy() {
        let crr = |policy: ConnectionPolicy, mode| {
            with(|c| {
                c.targets = vec!["tcp://127.0.0.1:9".into()];
                c.protocol = ProtocolConfig::Tcp(TcpProtocolConfig {
                    connections: ConnectionConfig {
                        connection_policy: policy,
                        ..Default::default()
                    },
                    request_size: ValueDistribution::Fixed(5),
                    mode,
                    ..Default::default()
                });
            })
        };
        let policies = [
            ConnectionPolicy::AlwaysNew,
            ConnectionPolicy::Mixed {
                persistent_ratio: 1.0,
                connection_lifetime: Some(ValueDistribution::Fixed(5)),
            },
        ];
        crr(ConnectionPolicy::KeepAlive, TcpTestMode::CRR).unwrap();
        for policy in policies {
            crr(policy.clone(), TcpTestMode::RR).unwrap();
            rejects(crr(policy, TcpTestMode::CRR), "use mode rr");
        }
    }

    #[test]
    fn a_limit_on_responses_needs_a_server_that_decides_their_size() {
        let limited = |framing: &str, expect_response, max| {
            tcp(|t| {
                t.framing = framing.parse().unwrap();
                t.expect_response = expect_response;
                t.max_response_bytes = max;
            })
        };
        for framing in ["length-prefix:1", "length-prefix:4", "delimiter"] {
            limited(framing, true, 5).unwrap();
            limited(framing, true, usize::MAX).unwrap();
            rejects(limited(framing, true, 0), "at least 1");
            rejects(limited(framing, false, 5), "without expect_response");
        }
        for framing in ["raw", "fixed:9"] {
            rejects(
                limited(framing, true, 5),
                &format!("with {framing} framing"),
            );
        }
    }

    #[test]
    fn udp_options_need_a_reply_to_wait_for() {
        let udp = |edit: fn(&mut UdpProtocolConfig), matching, expect_response| {
            let mut options = UdpProtocolConfig {
                matching,
                expect_response,
                ..Default::default()
            };
            edit(&mut options);
            with(|c| {
                c.targets = vec!["udp://127.0.0.1:9".into()];
                c.protocol = ProtocolConfig::Udp(options);
            })
        };
        type Edit = fn(&mut UdpProtocolConfig);
        let options: [(&str, Edit); 2] = [
            ("max_sockets", |u| u.max_sockets = Some(5)),
            ("loss_timeout", |u| u.loss_timeout = Duration::from_secs(5)),
        ];
        for (name, edit) in options {
            udp(edit, UdpMatching::Raw, true).unwrap();
            for (matching, expect_response, reason) in [
                (UdpMatching::Sequenced, true, "with sequenced matching"),
                (UdpMatching::Raw, false, "without expect_response"),
                (UdpMatching::Sequenced, false, "without expect_response"),
            ] {
                if expect_response && name == "loss_timeout" {
                    // Too many can wait for replies on a single socket as well.
                    udp(edit, matching, expect_response).unwrap();
                    continue;
                }
                let expected = format!("udp: {name} has no effect {reason}");
                rejects(udp(edit, matching, expect_response), &expected);
                // As if it had not been given.
                let default = Duration::from_millis(1000);
                assert_eq!(UdpProtocolConfig::default().loss_timeout, default);
                udp(|_| {}, matching, expect_response).unwrap();
            }
        }
    }

    #[test]
    fn tls_settings_need_a_target_with_tls() {
        let check = |targets: &[&str], plugin: bool| {
            with(|c| {
                c.targets = targets.iter().map(|t| t.to_string()).collect();
                c.protocol.http_mut().unwrap().tls_client = Some(Default::default());
                c.plugin = plugin.then(|| PluginConfig {
                    plugin_type: PluginType::Lua,
                    source: b"x".to_vec(),
                    limits: Default::default(),
                });
            })
        };
        rejects(check(&["http://a", "http://b"], false), "tls_client");
        rejects(check(&["http://a/?u=https://b"], false), "tls_client");
        check(&["http://a", "HTTPS://b"], false).unwrap();
        check(&["http://a"], true).unwrap();
        check(&[], true).unwrap();
    }

    #[test]
    fn latency_and_errors_are_only_injected_into_responses() {
        for (mode, latency, errors) in [
            ("echo", false, false),
            ("rr", true, true),
            ("crr", true, true),
            ("stream", false, false),
            ("bidir", false, false),
            ("maerts", true, false),
        ] {
            let with = |latency_us, error_rate| {
                tcp(|t| {
                    t.mode = mode.parse().unwrap();
                    match mode {
                        "echo" => {}
                        "maerts" => {
                            t.payload.clear();
                            t.response_size = ValueDistribution::Fixed(1);
                        }
                        _ => t.request_size = ValueDistribution::Fixed(1),
                    }
                    t.latency_us = latency_us;
                    t.error_rate = error_rate;
                })
            };
            assert_eq!(with(Some(5), None).is_ok(), latency, "{mode}");
            assert_eq!(with(None, Some(5)).is_ok(), errors, "{mode}");
        }
    }

    #[test]
    fn tcp_options() {
        rejects(
            tcp(|t| {
                t.framing = TcpFraming::LengthPrefixed { width: 1 };
                t.payload = vec![0; 256];
            }),
            "length prefix",
        );
        tcp(|t| {
            t.framing = TcpFraming::LengthPrefixed { width: 4 };
            t.payload = vec![0; 256];
        })
        .unwrap();
        rejects(
            tcp(|t| t.request_size = ValueDistribution::Uniform { min: 9, max: 1 }),
            "request_size",
        );
        let too_many = |t: &mut TcpProtocolConfig| {
            t.mode = TcpTestMode::RR;
            t.request_size = ValueDistribution::Fixed(1);
            t.error_rate = Some(10_001);
        };
        rejects(tcp(too_many), "must not exceed 10000");
        rejects(tcp(|t| t.framing = TcpFraming::FixedSize(0)), "fixed size");
    }

    #[test]
    fn unsampleable_distributions_are_rejected_with_the_config() {
        let bad = ValueDistribution::Normal {
            mean: f64::NAN,
            stddev: 1.0,
        };
        rejects(tcp(|t| t.response_size = bad), "response_size");
        rejects(
            with_http(|c| {
                c.connections.connection_policy = ConnectionPolicy::Mixed {
                    persistent_ratio: 0.5,
                    connection_lifetime: Some(ValueDistribution::Exponential { mean: 0.0 }),
                }
            }),
            "connection_lifetime",
        );
    }

    #[test]
    fn a_datagram_has_room_for_the_payload_and_its_number() {
        let udp = |matching, size| {
            with(|c| {
                c.targets = vec!["udp://127.0.0.1:1".into()];
                c.protocol = ProtocolConfig::Udp(UdpProtocolConfig {
                    payload: vec![0; size],
                    matching,
                    ..Default::default()
                });
            })
        };
        udp(UdpMatching::Raw, 65_507).unwrap();
        rejects(udp(UdpMatching::Raw, 65_508), "the maximum is 65507");
        udp(UdpMatching::Sequenced, 65_499).unwrap();
        for size in [65_500, 65_507, 65_508] {
            rejects(udp(UdpMatching::Sequenced, size), "the maximum is 65499");
        }
    }

    #[test]
    fn udp_dns_and_redis_options() {
        let run = |target: &str, protocol| {
            with(|c| {
                c.targets = vec![target.into()];
                c.protocol = protocol;
            })
        };
        rejects(
            run(
                "udp://127.0.0.1:1",
                ProtocolConfig::Udp(UdpProtocolConfig {
                    payload: vec![0; MAX_UDP_PAYLOAD + 1],
                    ..Default::default()
                }),
            ),
            "udp",
        );
        rejects(
            run(
                "udp://127.0.0.1:1",
                ProtocolConfig::Udp(UdpProtocolConfig {
                    max_sockets: Some(0),
                    ..Default::default()
                }),
            ),
            "max_sockets",
        );
        rejects(
            run(
                "udp://127.0.0.1:1",
                ProtocolConfig::Udp(UdpProtocolConfig {
                    loss_timeout: Duration::ZERO,
                    ..Default::default()
                }),
            ),
            "loss_timeout",
        );
        let dns = |domains: &[&str]| {
            run(
                "dns://127.0.0.1:53",
                ProtocolConfig::Dns(DnsProtocolConfig {
                    domains: domains.iter().map(|s| s.to_string()).collect(),
                    query_type: DnsQueryType::A,
                    recursion: true,
                }),
            )
        };
        dns(&["example.com", "example.com.", "."]).unwrap();
        rejects(dns(&[]), "domain");
        rejects(dns(&["a..b"]), "a..b");
        rejects(dns(&[&"x".repeat(64)]), "63 bytes");
        rejects(
            run(
                "redis://127.0.0.1:1",
                ProtocolConfig::Redis(RedisProtocolConfig {
                    command: " ".into(),
                    ..Default::default()
                }),
            ),
            "command",
        );
    }

    #[test]
    fn debug_output_does_not_contain_the_redis_password() {
        let options = ProtocolConfig::Redis(RedisProtocolConfig {
            password: Some("hunter2".into()),
            ..Default::default()
        });
        let text = format!("{options:?}");
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("redacted") && text.contains("PING"), "{text}");
    }

    #[test]
    fn protocol_json_uses_the_documented_strings() {
        let json = r#"{"type":"Tcp","mode":"stream","payload_hex":"0aFF","framing":"delimiter",
            "request_size":{"type":"Fixed","params":4},
            "response_size":{"type":"Fixed","params":8}}"#;
        let parsed: ProtocolConfig = serde_json::from_str(json).unwrap();
        let ProtocolConfig::Tcp(tcp) = &parsed else {
            panic!("expected TCP, got {parsed:?}");
        };
        assert_eq!(tcp.payload, [0x0a, 0xff]);
        assert_eq!(tcp.framing, TcpFraming::Delimiter(b"\r\n".to_vec()));
        assert!(tcp.expect_response);
        let value = serde_json::to_value(&parsed).unwrap();
        assert_eq!(value["mode"], "sink");
        assert_eq!(value["payload_hex"], "0aff");
        assert_eq!(value["framing"], "delimiter:\\r\\n");
        assert_eq!(
            serde_json::from_value::<ProtocolConfig>(value).unwrap(),
            parsed
        );

        let dns: ProtocolConfig = serde_json::from_str(
            r#"{"type":"Dns","domains":"a.com, b.com","query_type":"aaaa","recursion":false}"#,
        )
        .unwrap();
        let value = serde_json::to_value(&dns).unwrap();
        assert_eq!(value["domains"], "a.com,b.com");
        assert_eq!(value["query_type"], "AAAA");
    }

    #[test]
    fn unknown_protocol_strings_fail_to_deserialize() {
        for (field, value) in [
            ("mode", "ech"),
            ("framing", "rawr"),
            ("payload_hex", "0g"),
            ("payload_hex", "abc"),
        ] {
            let mut json =
                serde_json::to_value(ProtocolConfig::Tcp(TcpProtocolConfig::default())).unwrap();
            json[field] = value.into();
            let err = serde_json::from_value::<ProtocolConfig>(json).unwrap_err();
            assert!(!err.to_string().is_empty(), "{field}={value}");
        }
        assert!(serde_json::from_str::<ProtocolConfig>(
            r#"{"type":"Dns","domains":"a.com","query_type":"AAAAA","recursion":true}"#
        )
        .is_err());
    }
}
