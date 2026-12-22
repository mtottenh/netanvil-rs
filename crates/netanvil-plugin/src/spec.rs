//! Turning plugin output into request specs.
//!
//! Every runtime produces the same per-protocol output shape. A runtime only
//! has to say how to read a named field ([`OutputFields`]); what the fields
//! mean, which are required and what replaces the optional ones is defined
//! once per protocol by [`PluginSpec`].
//!
//! Socket protocols need an address. A plugin may return its own `target`;
//! when it does not, the configured targets are used round-robin.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::str::FromStr;

use netanvil_sampling::Sampler;
use netanvil_types::{
    target::{resolve_target, resolve_targets},
    DnsProtocolConfig, DnsQueryType, DnsRequestSpec, HttpRequestSpec, Protocol, ProtocolSpec,
    RedisProtocolConfig, RedisRequestSpec, TcpProtocolConfig, TcpRequestSpec, UdpProtocolConfig,
    UdpRequestSpec, ValueDistribution,
};
use rand::rngs::SmallRng;
use rand::SeedableRng;
use serde::de::DeserializeOwned;

use crate::error::{PluginError, Result};
use crate::types::{
    PluginDnsSpec, PluginHttpRequestSpec, PluginRedisSpec, PluginTcpSpec, PluginUdpSpec,
};

const RESPONSE_MAX_BYTES: usize = 65536;

/// Upper bound on remembered plugin-supplied host names, so that a script
/// generating names cannot grow the cache without limit.
const MAX_CACHED_NAMES: usize = 4096;

/// Reads named fields of the value a script's `generate()` returned.
///
/// A missing (nil, null, unit) field is `Ok(None)`. A field of the wrong type
/// is an error: substituting a default would send traffic the script did not
/// ask for.
pub trait OutputFields {
    fn string(&mut self, key: &str) -> Result<Option<String>>;
    fn bytes(&mut self, key: &str) -> Result<Option<Vec<u8>>>;
    fn boolean(&mut self, key: &str) -> Result<Option<bool>>;
    fn strings(&mut self, key: &str) -> Result<Option<Vec<String>>>;
    /// A list of two-element `[name, value]` lists.
    fn pairs(&mut self, key: &str) -> Result<Option<Vec<(String, String)>>>;
}

/// The error for a field whose value has an unusable type.
pub fn wrong_type(key: &str, expected: &str) -> PluginError {
    PluginError::InvalidResponse(format!("'{key}' must be {expected}"))
}

fn missing(key: &str) -> PluginError {
    PluginError::InvalidResponse(format!("missing '{key}'"))
}

fn required(fields: &mut impl OutputFields, key: &str) -> Result<String> {
    fields.string(key)?.ok_or_else(|| missing(key))
}

/// A request spec that plugins can produce.
pub trait PluginSpec: ProtocolSpec + Sized + 'static {
    const PROTOCOL: Protocol;

    /// Test options that fill in what the plugin leaves out.
    type Config: Clone + Default + Send + 'static;

    /// The plugin's output before defaults are applied.
    type Output;

    /// Per-core state for applying defaults.
    type Defaults;

    fn defaults(config: Self::Config, targets: Vec<SocketAddr>) -> Self::Defaults;

    fn replace_targets(defaults: &mut Self::Defaults, targets: Vec<SocketAddr>);

    /// Read the output of a scripting runtime.
    fn read(fields: &mut impl OutputFields) -> Result<Self::Output>;

    /// Decode the output of a WASM guest.
    fn decode(bytes: &[u8]) -> Result<Self::Output>;

    fn build(output: Self::Output, defaults: &mut Self::Defaults) -> Result<Self>;

    /// A spec that is certain to fail in the executor without contacting any
    /// server, so that a broken `generate()` shows up as failed requests.
    fn unsendable() -> Self;
}

/// Everything a plugin generator needs besides its code. Cheap to clone, one
/// clone per core.
pub struct PluginSetup<S: PluginSpec> {
    targets: Vec<String>,
    resolved: Vec<SocketAddr>,
    config: S::Config,
}

impl<S: PluginSpec> Clone for PluginSetup<S> {
    fn clone(&self) -> Self {
        Self {
            targets: self.targets.clone(),
            resolved: self.resolved.clone(),
            config: self.config.clone(),
        }
    }
}

impl<S: PluginSpec> PluginSetup<S> {
    /// Resolves the targets, so this may block on DNS.
    pub fn new(targets: &[String], config: S::Config) -> Result<Self> {
        Ok(Self {
            targets: targets.to_vec(),
            resolved: resolve_for::<S>(targets)?,
            config,
        })
    }

    /// The configured targets as the user wrote them, for `init()`.
    pub fn targets(&self) -> &[String] {
        &self.targets
    }
}

/// HTTP plugins build whole URLs, so there is nothing to resolve.
fn resolve_for<S: PluginSpec>(targets: &[String]) -> Result<Vec<SocketAddr>> {
    match S::PROTOCOL {
        Protocol::Http => Ok(Vec::new()),
        protocol => {
            resolve_targets(targets, protocol).map_err(|e| PluginError::Init(e.to_string()))
        }
    }
}

/// Converts the output of one generator's `generate()` calls.
pub struct SpecBuilder<S: PluginSpec> {
    defaults: S::Defaults,
    failures: u64,
}

impl<S: PluginSpec> SpecBuilder<S> {
    pub fn new(setup: PluginSetup<S>) -> Self {
        Self {
            defaults: S::defaults(setup.config, setup.resolved),
            failures: 0,
        }
    }

    pub fn from_fields(&mut self, fields: &mut impl OutputFields) -> Result<S> {
        S::build(S::read(fields)?, &mut self.defaults)
    }

    pub fn from_postcard(&mut self, bytes: &[u8]) -> Result<S> {
        S::build(S::decode(bytes)?, &mut self.defaults)
    }

    /// Unwrap a conversion result, turning an error into a request that will
    /// be counted as failed. Logged at exponentially growing intervals: a
    /// broken script fails on every request.
    pub fn finish(&mut self, result: Result<S>) -> S {
        result.unwrap_or_else(|error| {
            self.failures += 1;
            if self.failures.is_power_of_two() {
                tracing::error!(
                    %error,
                    failures = self.failures,
                    "plugin generate() failed; the request is counted as an error"
                );
            }
            S::unsendable()
        })
    }

    /// Switch to new targets. The old ones stay in use when any is invalid.
    pub fn update_targets(&mut self, targets: &[String]) {
        match resolve_for::<S>(targets) {
            Ok(resolved) => S::replace_targets(&mut self.defaults, resolved),
            Err(error) => tracing::error!(%error, "ignoring target update"),
        }
    }
}

/// Picks the address of each request: the plugin's own target if it gave one,
/// otherwise the configured targets in turn.
pub struct TargetPicker {
    protocol: Protocol,
    targets: Vec<SocketAddr>,
    next: usize,
    names: HashMap<String, std::result::Result<SocketAddr, String>>,
}

impl TargetPicker {
    fn new(protocol: Protocol, targets: Vec<SocketAddr>) -> Self {
        Self {
            protocol,
            targets,
            next: 0,
            names: HashMap::new(),
        }
    }

    fn replace(&mut self, targets: Vec<SocketAddr>) {
        self.targets = targets;
        self.next = 0;
    }

    fn pick(&mut self, own: Option<String>) -> Result<SocketAddr> {
        if let Some(own) = own {
            return self.lookup(own);
        }
        if self.targets.is_empty() {
            return Err(PluginError::InvalidResponse(
                "no 'target' returned and no targets configured".into(),
            ));
        }
        let target = self.targets[self.next % self.targets.len()];
        self.next = self.next.wrapping_add(1);
        Ok(target)
    }

    /// Host names are resolved on first use and remembered, failures
    /// included, because resolution blocks the worker.
    fn lookup(&mut self, target: String) -> Result<SocketAddr> {
        if let Ok(addr) = SocketAddr::from_str(&target) {
            if addr.port() != 0 {
                return Ok(addr);
            }
        }
        let protocol = self.protocol;
        if self.names.len() >= MAX_CACHED_NAMES && !self.names.contains_key(&target) {
            self.names.clear();
        }
        self.names
            .entry(target)
            .or_insert_with_key(|t| resolve_target(t, protocol).map_err(|e| e.to_string()))
            .clone()
            .map_err(PluginError::InvalidResponse)
    }
}

fn unsendable_addr() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 0))
}

fn decode_error(e: postcard::Error) -> PluginError {
    PluginError::InvalidResponse(format!("postcard: {e}"))
}

/// Decode `T` followed by an optional `target`. Postcard is positional, so
/// the target trails the original layout: guests that predate it end after
/// `T` and keep working.
fn decode_with_target<T: DeserializeOwned>(bytes: &[u8]) -> Result<(T, Option<String>)> {
    let (output, rest) = postcard::take_from_bytes::<T>(bytes).map_err(decode_error)?;
    if rest.is_empty() {
        return Ok((output, None));
    }
    let (target, rest) = postcard::take_from_bytes::<Option<String>>(rest).map_err(decode_error)?;
    if !rest.is_empty() {
        return Err(PluginError::InvalidResponse(format!(
            "{} unexpected trailing bytes",
            rest.len()
        )));
    }
    Ok((output, target))
}

impl PluginSpec for HttpRequestSpec {
    const PROTOCOL: Protocol = Protocol::Http;
    type Config = ();
    type Output = PluginHttpRequestSpec;
    type Defaults = ();

    fn defaults(_: (), _: Vec<SocketAddr>) {}

    fn replace_targets(_: &mut (), _: Vec<SocketAddr>) {}

    fn read(fields: &mut impl OutputFields) -> Result<Self::Output> {
        Ok(PluginHttpRequestSpec {
            method: fields.string("method")?.unwrap_or_else(|| "GET".into()),
            url: required(fields, "url")?,
            headers: fields.pairs("headers")?.unwrap_or_default(),
            body: fields.bytes("body")?,
        })
    }

    fn decode(bytes: &[u8]) -> Result<Self::Output> {
        postcard::from_bytes(bytes).map_err(decode_error)
    }

    fn build(output: Self::Output, _: &mut ()) -> Result<Self> {
        output.into_http_request_spec()
    }

    fn unsendable() -> Self {
        HttpRequestSpec {
            method: http::Method::GET,
            url: "http://0.0.0.0:0/".into(),
            headers: vec![],
            body: None,
        }
    }
}

/// TCP output: payload bytes and the plugin's own target.
pub struct PayloadOutput {
    payload: Option<Vec<u8>>,
    target: Option<String>,
}

impl PayloadOutput {
    fn read(fields: &mut impl OutputFields) -> Result<Self> {
        Ok(Self {
            payload: fields.bytes("payload")?,
            target: fields.string("target")?,
        })
    }
}

/// Per-core state behind [`TcpRequestSpec`] defaults.
pub struct TcpDefaults {
    targets: TargetPicker,
    config: TcpProtocolConfig,
    /// `None` when the config leaves the size at zero, meaning "whatever the
    /// plugin's payload is".
    request_size: Option<Sampler<u16>>,
    response_size: Sampler<u32>,
    rng: SmallRng,
}

impl PluginSpec for TcpRequestSpec {
    const PROTOCOL: Protocol = Protocol::Tcp;
    type Config = TcpProtocolConfig;
    type Output = PayloadOutput;
    type Defaults = TcpDefaults;

    fn defaults(config: TcpProtocolConfig, targets: Vec<SocketAddr>) -> TcpDefaults {
        TcpDefaults {
            targets: TargetPicker::new(Self::PROTOCOL, targets),
            request_size: (config.request_size != ValueDistribution::Fixed(0))
                .then(|| Sampler::new(&config.request_size)),
            response_size: Sampler::new(&config.response_size),
            config,
            rng: SmallRng::from_entropy(),
        }
    }

    fn replace_targets(defaults: &mut TcpDefaults, targets: Vec<SocketAddr>) {
        defaults.targets.replace(targets);
    }

    fn read(fields: &mut impl OutputFields) -> Result<PayloadOutput> {
        PayloadOutput::read(fields)
    }

    fn decode(bytes: &[u8]) -> Result<PayloadOutput> {
        let (output, target) = decode_with_target::<PluginTcpSpec>(bytes)?;
        Ok(PayloadOutput {
            payload: Some(output.into_payload()),
            target,
        })
    }

    fn build(output: PayloadOutput, defaults: &mut TcpDefaults) -> Result<Self> {
        let config = &defaults.config;
        let payload = output.payload.unwrap_or_else(|| config.payload.clone());
        let request_size = match &defaults.request_size {
            Some(sampler) => sampler.sample(&mut defaults.rng),
            // The size only travels in the header of the framed test modes;
            // echo mode sends the payload as is, whatever its length.
            None if config.mode == netanvil_types::TcpTestMode::Echo => 0,
            None => u16::try_from(payload.len()).map_err(|_| {
                PluginError::InvalidResponse(format!(
                    "payload is {} bytes, TCP mode '{}' allows at most {}",
                    payload.len(),
                    config.mode,
                    u16::MAX
                ))
            })?,
        };
        Ok(TcpRequestSpec {
            target: defaults.targets.pick(output.target)?,
            payload,
            framing: config.framing.clone(),
            expect_response: config.expect_response,
            response_max_bytes: RESPONSE_MAX_BYTES,
            mode: config.mode,
            request_size,
            response_size: defaults.response_size.sample(&mut defaults.rng),
            latency_us: config.latency_us,
            error_rate: config.error_rate,
        })
    }

    fn unsendable() -> Self {
        TcpRequestSpec {
            target: unsendable_addr(),
            payload: vec![],
            framing: netanvil_types::TcpFraming::Raw,
            expect_response: true,
            response_max_bytes: RESPONSE_MAX_BYTES,
            mode: netanvil_types::TcpTestMode::Echo,
            request_size: 0,
            response_size: 0,
            latency_us: None,
            error_rate: None,
        }
    }
}

impl PluginSpec for UdpRequestSpec {
    const PROTOCOL: Protocol = Protocol::Udp;
    type Config = UdpProtocolConfig;
    type Output = PayloadOutput;
    type Defaults = (TargetPicker, UdpProtocolConfig);

    fn defaults(config: UdpProtocolConfig, targets: Vec<SocketAddr>) -> Self::Defaults {
        (TargetPicker::new(Self::PROTOCOL, targets), config)
    }

    fn replace_targets((picker, _): &mut Self::Defaults, targets: Vec<SocketAddr>) {
        picker.replace(targets);
    }

    fn read(fields: &mut impl OutputFields) -> Result<PayloadOutput> {
        PayloadOutput::read(fields)
    }

    fn decode(bytes: &[u8]) -> Result<PayloadOutput> {
        let (output, target) = decode_with_target::<PluginUdpSpec>(bytes)?;
        Ok(PayloadOutput {
            payload: Some(output.into_payload()),
            target,
        })
    }

    fn build(output: PayloadOutput, (picker, config): &mut Self::Defaults) -> Result<Self> {
        Ok(UdpRequestSpec {
            target: picker.pick(output.target)?,
            payload: output.payload.unwrap_or_else(|| config.payload.clone()),
            expect_response: config.expect_response,
            response_max_bytes: RESPONSE_MAX_BYTES,
        })
    }

    fn unsendable() -> Self {
        UdpRequestSpec {
            target: unsendable_addr(),
            payload: vec![],
            expect_response: true,
            response_max_bytes: RESPONSE_MAX_BYTES,
        }
    }
}

/// DNS output before defaults.
pub struct DnsOutput {
    query_name: String,
    query_type: Option<String>,
    recursion: Option<bool>,
    dnssec: bool,
    target: Option<String>,
}

impl PluginSpec for DnsRequestSpec {
    const PROTOCOL: Protocol = Protocol::Dns;
    type Config = DnsProtocolConfig;
    type Output = DnsOutput;
    type Defaults = (TargetPicker, DnsProtocolConfig);

    fn defaults(config: DnsProtocolConfig, targets: Vec<SocketAddr>) -> Self::Defaults {
        (TargetPicker::new(Self::PROTOCOL, targets), config)
    }

    fn replace_targets((picker, _): &mut Self::Defaults, targets: Vec<SocketAddr>) {
        picker.replace(targets);
    }

    fn read(fields: &mut impl OutputFields) -> Result<DnsOutput> {
        Ok(DnsOutput {
            query_name: required(fields, "query_name")?,
            query_type: fields.string("query_type")?,
            recursion: fields.boolean("recursion")?,
            dnssec: fields.boolean("dnssec")?.unwrap_or(false),
            target: fields.string("target")?,
        })
    }

    fn decode(bytes: &[u8]) -> Result<DnsOutput> {
        let (output, target) = decode_with_target::<PluginDnsSpec>(bytes)?;
        Ok(DnsOutput {
            query_name: output.query_name,
            query_type: Some(output.query_type),
            recursion: Some(output.recursion),
            dnssec: output.dnssec,
            target,
        })
    }

    fn build(output: DnsOutput, (picker, config): &mut Self::Defaults) -> Result<Self> {
        let query_type = match output.query_type {
            Some(name) => DnsQueryType::from_str(&name)
                .map_err(|e| PluginError::InvalidResponse(e.to_string()))?,
            None => config.query_type,
        };
        Ok(DnsRequestSpec {
            server: picker.pick(output.target)?,
            query_name: output.query_name,
            query_type,
            recursion: output.recursion.unwrap_or(config.recursion),
            dnssec: output.dnssec,
            txid: 0,
        })
    }

    fn unsendable() -> Self {
        DnsRequestSpec {
            server: unsendable_addr(),
            query_name: "plugin.invalid".into(),
            query_type: DnsQueryType::A,
            recursion: false,
            dnssec: false,
            txid: 0,
        }
    }
}

/// Redis output before defaults.
pub struct RedisOutput {
    command: PluginRedisSpec,
    target: Option<String>,
}

impl PluginSpec for RedisRequestSpec {
    const PROTOCOL: Protocol = Protocol::Redis;
    type Config = RedisProtocolConfig;
    type Output = RedisOutput;
    type Defaults = TargetPicker;

    /// Authentication and database selection belong to the connection, so the
    /// executor handles them; a plugin always names its command.
    fn defaults(_: RedisProtocolConfig, targets: Vec<SocketAddr>) -> TargetPicker {
        TargetPicker::new(Self::PROTOCOL, targets)
    }

    fn replace_targets(picker: &mut TargetPicker, targets: Vec<SocketAddr>) {
        picker.replace(targets);
    }

    fn read(fields: &mut impl OutputFields) -> Result<RedisOutput> {
        Ok(RedisOutput {
            command: PluginRedisSpec {
                command: required(fields, "command")?,
                args: fields.strings("args")?.unwrap_or_default(),
            },
            target: fields.string("target")?,
        })
    }

    fn decode(bytes: &[u8]) -> Result<RedisOutput> {
        let (command, target) = decode_with_target(bytes)?;
        Ok(RedisOutput { command, target })
    }

    fn build(output: RedisOutput, picker: &mut TargetPicker) -> Result<Self> {
        Ok(RedisRequestSpec {
            target: picker.pick(output.target)?,
            command: output.command.command,
            args: output.command.args,
        })
    }

    fn unsendable() -> Self {
        RedisRequestSpec {
            target: unsendable_addr(),
            command: "PING".into(),
            args: vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;

    fn builder<S: PluginSpec>(targets: &[&str], config: S::Config) -> SpecBuilder<S> {
        let targets: Vec<String> = targets.iter().map(|t| t.to_string()).collect();
        SpecBuilder::new(PluginSetup::new(&targets, config).unwrap())
    }

    fn encode(value: &impl Serialize) -> Vec<u8> {
        postcard::to_allocvec(value).unwrap()
    }

    fn udp(payload: &[u8], payload_str: Option<&str>) -> PluginUdpSpec {
        PluginUdpSpec {
            payload: payload.to_vec(),
            payload_str: payload_str.map(Into::into),
        }
    }

    #[test]
    fn invalid_postcard_is_an_error() {
        let bad = &[0xFF, 0xFF, 0xFF];
        let t = &["127.0.0.1:1"];
        assert!(builder::<HttpRequestSpec>(&[], ())
            .from_postcard(bad)
            .is_err());
        assert!(builder::<TcpRequestSpec>(t, Default::default())
            .from_postcard(bad)
            .is_err());
        assert!(builder::<DnsRequestSpec>(t, Default::default())
            .from_postcard(bad)
            .is_err());
        assert!(builder::<UdpRequestSpec>(t, Default::default())
            .from_postcard(bad)
            .is_err());
        assert!(builder::<RedisRequestSpec>(t, Default::default())
            .from_postcard(bad)
            .is_err());
    }

    #[test]
    fn postcard_payload_as_string_or_bytes() {
        let mut b = builder::<UdpRequestSpec>(&["127.0.0.1:1"], Default::default());
        let spec = b.from_postcard(&encode(&udp(b"", Some("HELLO")))).unwrap();
        assert_eq!(spec.payload, b"HELLO");
        assert!(spec.expect_response);
        let spec = b.from_postcard(&encode(&udp(&[0xCA, 0xFE], None))).unwrap();
        assert_eq!(spec.payload, vec![0xCA, 0xFE]);
    }

    #[test]
    fn configured_targets_are_used_in_turn() {
        let mut b =
            builder::<UdpRequestSpec>(&["udp://127.0.0.1:1", "127.0.0.2:2"], Default::default());
        let bytes = encode(&udp(b"x", None));
        let mut next = || b.from_postcard(&bytes).unwrap().target.to_string();
        assert_eq!(next(), "127.0.0.1:1");
        assert_eq!(next(), "127.0.0.2:2");
        assert_eq!(next(), "127.0.0.1:1");
    }

    #[test]
    fn trailing_postcard_target_overrides_the_configured_ones() {
        let mut b = builder::<UdpRequestSpec>(&["127.0.0.1:1"], Default::default());
        let own = |t: Option<&str>| encode(&(udp(b"x", None), t));
        for (given, expected) in [
            (Some("127.0.0.9:9"), "127.0.0.9:9"),
            (Some("udp://127.0.0.8:8"), "127.0.0.8:8"),
            (None, "127.0.0.1:1"),
        ] {
            let spec = b.from_postcard(&own(given)).unwrap();
            assert_eq!(spec.target.to_string(), expected);
        }
        let named = b.from_postcard(&own(Some("localhost:7"))).unwrap();
        assert!(named.target.ip().is_loopback());
        assert!(b.from_postcard(&own(Some("nonsense"))).is_err());
        assert!(b.from_postcard(&own(Some("127.0.0.1:0"))).is_err());

        let mut junk = own(None);
        junk.push(7);
        assert!(b.from_postcard(&junk).is_err());
    }

    #[test]
    fn no_target_at_all_is_an_error() {
        let mut b = builder::<UdpRequestSpec>(&[], Default::default());
        assert!(b.from_postcard(&encode(&udp(b"x", None))).is_err());
    }

    #[test]
    fn target_updates_apply_only_when_valid() {
        let mut b = builder::<UdpRequestSpec>(&["127.0.0.1:1"], Default::default());
        let bytes = encode(&udp(b"x", None));
        b.update_targets(&["127.0.0.2:2".into(), "garbage".into()]);
        assert_eq!(b.from_postcard(&bytes).unwrap().target.port(), 1);
        b.update_targets(&["udp://localhost:3".into()]);
        assert_eq!(b.from_postcard(&bytes).unwrap().target.port(), 3);
    }

    #[test]
    fn tcp_options_come_from_the_config() {
        let config = TcpProtocolConfig {
            mode: netanvil_types::TcpTestMode::RR,
            framing: netanvil_types::TcpFraming::LengthPrefixed { width: 2 },
            response_size: ValueDistribution::Fixed(77),
            expect_response: false,
            latency_us: Some(5),
            error_rate: Some(6),
            ..Default::default()
        };
        let tcp = |len: usize| {
            encode(&PluginTcpSpec {
                payload: vec![1; len],
                payload_str: None,
            })
        };
        let mut b = builder::<TcpRequestSpec>(&["127.0.0.1:1"], config.clone());
        let spec = b.from_postcard(&tcp(9)).unwrap();
        assert_eq!(spec.mode, config.mode);
        assert_eq!(spec.framing, config.framing);
        assert_eq!((spec.request_size, spec.response_size), (9, 77));
        assert!(!spec.expect_response);
        assert_eq!((spec.latency_us, spec.error_rate), (Some(5), Some(6)));
        assert!(b.from_postcard(&tcp(70_000)).is_err());

        let sized = TcpProtocolConfig {
            request_size: ValueDistribution::Fixed(4),
            ..config
        };
        let mut b = builder::<TcpRequestSpec>(&["127.0.0.1:1"], sized);
        assert_eq!(b.from_postcard(&tcp(9)).unwrap().request_size, 4);

        let mut b = builder::<TcpRequestSpec>(&["127.0.0.1:1"], Default::default());
        assert_eq!(b.from_postcard(&tcp(70_000)).unwrap().payload.len(), 70_000);
    }

    #[test]
    fn unknown_query_type_and_method_are_errors() {
        let mut dns = builder::<DnsRequestSpec>(&["127.0.0.1:53"], Default::default());
        let query = |query_type: &str| {
            encode(&PluginDnsSpec {
                query_name: "a.example".into(),
                query_type: query_type.into(),
                recursion: true,
                dnssec: false,
            })
        };
        assert!(dns.from_postcard(&query("aaaa")).is_ok());
        assert!(dns.from_postcard(&query("BOGUS")).is_err());

        let mut web = builder::<HttpRequestSpec>(&[], ());
        let request = |method: &str| {
            encode(&PluginHttpRequestSpec {
                method: method.into(),
                url: "http://a/".into(),
                headers: vec![],
                body: None,
            })
        };
        assert_eq!(
            web.from_postcard(&request("post")).unwrap().method,
            http::Method::POST
        );
        assert!(web.from_postcard(&request("NOT A METHOD")).is_err());
    }
}
