//! Turning plugin output into request specs.
//!
//! Every runtime produces the same per-protocol output shape. A runtime only
//! has to say how to read a named field ([`OutputFields`]); what the fields
//! mean, which are required and what replaces the optional ones is defined
//! once per protocol by [`PluginSpec`].
//!
//! Socket protocols need an address. A plugin may return its own `target`;
//! when it does not, the configured targets are used round-robin.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use bytes::Bytes;
use netanvil_sampling::Sampler;
use netanvil_types::{
    kinds::TargetForm,
    target::{check_target, resolve_target, OwnTargets, TargetChanges, Targets},
    DnsProtocolConfig, DnsQueryType, DnsRequestSpec, HttpRequestSpec, PluginLimits, Protocol,
    ProtocolSpec, RedisProtocolConfig, RedisRequestSpec, TcpProtocolConfig, TcpRequestSpec,
    UdpProtocolConfig, UdpRequestSpec, ValueDistribution,
};
use rand::rngs::SmallRng;
use rand::SeedableRng;
use serde::de::DeserializeOwned;

use crate::error::{PluginError, Result};
use crate::types::PluginHttpRequestSpec;

/// Larger than any datagram.
const UDP_RESPONSE_MAX_BYTES: usize = 65536;

/// Upper bound on remembered plugin-supplied host names, so that a script
/// generating names cannot grow the cache without limit.
const MAX_CACHED_NAMES: usize = 4096;

/// Upper bound on the length of a target. A host name has at most 253 bytes.
const MAX_TARGET_BYTES: usize = 300;

/// Upper bound on unfinished lookups per generator.
const MAX_WAITING_LOOKUPS: usize = 16;

/// What a list element costs besides its text. Many tiny elements would
/// otherwise take far more memory here than they do in the plugin.
const ELEMENT_BYTES: usize = 32;

/// Limits what a plugin can make the host copy. A script can return a huge
/// list that refers to the same string over and over.
pub struct Budget(usize);

impl Budget {
    pub fn new(bytes: usize) -> Self {
        Self(bytes)
    }

    /// Hand the rest to a nested value. It has to be handed back.
    pub fn split(&mut self) -> Self {
        Self(std::mem::take(&mut self.0))
    }

    /// Pay for a list element or field with `len` bytes of text.
    pub fn take(&mut self, len: usize) -> Result<()> {
        match self.0.checked_sub(len.saturating_add(ELEMENT_BYTES)) {
            Some(left) => {
                self.0 = left;
                Ok(())
            }
            None => Err(PluginError::InvalidResponse(
                "the request is too large; a request may use up to an eighth of the plugin's \
                 memory limit"
                    .into(),
            )),
        }
    }
}

/// Reads named fields of the value a script's `generate()` returned.
///
/// A missing (nil, null, unit) field is `Ok(None)`. A field of the wrong type
/// is an error, and so is one that is not asked for: substituting a default
/// would send traffic the script did not ask for.
pub trait OutputFields {
    fn string(&mut self, key: &'static str) -> Result<Option<String>>;
    fn bytes(&mut self, key: &'static str) -> Result<Option<Vec<u8>>>;
    fn boolean(&mut self, key: &'static str) -> Result<Option<bool>>;
    fn strings(&mut self, key: &'static str) -> Result<Option<Vec<String>>>;
    /// Names with their values: a list of two-element `[name, value]` lists,
    /// or a map from names to values. Those of a map come sorted by name, so
    /// that they are the same every time.
    fn pairs(&mut self, key: &'static str) -> Result<Option<Vec<(String, String)>>>;
    /// To be called after the other methods: fails if there is a field that
    /// none of them has asked for, such as a misspelled one.
    fn finish(&mut self) -> Result<()>;
}

/// The error for a field whose value has an unusable type.
pub fn wrong_type(key: &str, expected: &str) -> PluginError {
    PluginError::InvalidResponse(format!("'{key}' must be {expected}"))
}

/// As `wrong_type`, for a field of which one part is at fault. `part` says
/// which one, if that is known.
pub fn wrong_part(key: &str, expected: &str, part: Option<String>) -> PluginError {
    match part {
        Some(part) => PluginError::InvalidResponse(format!(
            "'{key}' must be {expected}; {part} is something else"
        )),
        None => wrong_type(key, expected),
    }
}

fn missing(key: &str) -> PluginError {
    PluginError::InvalidResponse(format!("missing '{key}'"))
}

fn required(fields: &mut impl OutputFields, key: &'static str) -> Result<String> {
    fields.string(key)?.ok_or_else(|| missing(key))
}

/// The error for a field that nothing reads. `known` are those that are read.
pub fn unknown_field(name: impl std::fmt::Display, known: &[&str]) -> PluginError {
    PluginError::InvalidResponse(format!(
        "unknown field '{name}'; the fields are {}",
        known.join(", ")
    ))
}

/// The fields a reader has asked for, to tell them from unknown ones.
#[derive(Default)]
pub struct Asked {
    names: [&'static str; 6],
    count: usize,
    /// How many of them were there.
    pub found: usize,
}

impl Asked {
    pub fn ask(&mut self, name: &'static str) {
        assert!(
            self.count < self.names.len(),
            "a request has more fields than `Asked` has room for: enlarge `Asked::names`"
        );
        self.names[self.count] = name;
        self.count += 1;
    }

    pub fn names(&self) -> &[&'static str] {
        &self.names[..self.count]
    }

    /// Fail unless `name` is one of the fields asked for.
    pub fn check(&self, name: &str) -> Result<()> {
        match self.names().contains(&name) {
            true => Ok(()),
            false => Err(unknown_field(name, self.names())),
        }
    }
}

/// A request spec that plugins can produce.
pub trait PluginSpec: ProtocolSpec + Sized + 'static {
    const PROTOCOL: Protocol;

    /// Test options that fill in what the plugin leaves out.
    type Config: Clone + Default + Send + Sync + 'static;

    /// The plugin's output before defaults are applied. `Send` shows that it
    /// keeps nothing of the runtime.
    type Output: Send;

    /// Per-core state for applying defaults.
    type Defaults;

    fn defaults(config: Self::Config, targets: TargetPicker) -> Self::Defaults;

    fn replace_targets(defaults: &mut Self::Defaults, targets: Vec<SocketAddr>);

    /// Read the output of a scripting runtime.
    fn read(fields: &mut impl OutputFields) -> Result<Self::Output>;

    /// Decode the output of a WASM guest.
    fn decode(fields: &mut PostcardFields<'_>) -> Result<Self::Output>;

    fn build(output: Self::Output, defaults: &mut Self::Defaults) -> Result<Self>;
}

/// Whether a script may define `update_targets`, also while it runs. If it does not
/// even mention that name, it does not.
pub fn mentions_update_targets(script: &str) -> bool {
    script.contains("update_targets")
}

/// Everything a plugin generator needs besides its code. Cheap to clone, one
/// clone per core.
pub struct PluginSetup<S: PluginSpec> {
    targets: Targets,
    config: S::Config,
    limits: PluginLimits,
    own_targets: Arc<OwnTargets>,
    /// So that not every core does it.
    has_warned: Arc<AtomicBool>,
}

impl<S: PluginSpec> Clone for PluginSetup<S> {
    fn clone(&self) -> Self {
        Self {
            targets: self.targets.clone(),
            config: self.config.clone(),
            limits: self.limits,
            own_targets: self.own_targets.clone(),
            has_warned: self.has_warned.clone(),
        }
    }
}

impl<S: PluginSpec> PluginSetup<S> {
    /// Resolves the targets, so this may block on DNS.
    pub fn new(targets: &[String], config: S::Config) -> Result<Self> {
        Ok(Self {
            targets: Targets::resolve(targets.to_vec(), S::PROTOCOL)
                .map_err(|e| PluginError::Init(e.to_string()))?,
            config,
            limits: PluginLimits::default(),
            own_targets: Arc::default(),
            has_warned: Arc::default(),
        })
    }

    pub fn with_limits(mut self, limits: PluginLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn limits(&self) -> PluginLimits {
        self.limits
    }

    /// The configured targets as the user wrote them, for `init()`.
    pub fn targets(&self) -> &[String] {
        self.targets.names()
    }
}

/// Converts the output of one generator's `generate()` calls.
///
/// Reading the output is separate from building the request, because reading
/// can run plugin code and has to be covered by its time limit, while building
/// may wait for a host name.
pub struct SpecBuilder<S: PluginSpec> {
    defaults: S::Defaults,
    request_bytes: usize,
    own_targets: Arc<OwnTargets>,
    has_warned: Arc<AtomicBool>,
}

impl<S: PluginSpec> SpecBuilder<S> {
    pub fn new(setup: PluginSetup<S>) -> Self {
        let limits = setup.limits;
        let targets = TargetPicker::new(
            S::PROTOCOL,
            setup.targets.addrs().to_vec(),
            limits.call_timeout,
            setup.own_targets.clone(),
        );
        Self {
            defaults: S::defaults(setup.config, targets),
            request_bytes: limits.request_bytes(),
            own_targets: setup.own_targets,
            has_warned: setup.has_warned,
        }
    }

    /// The budget for reading one request.
    pub fn budget(&self) -> Budget {
        Budget(self.request_bytes)
    }

    /// Read the output of a scripting runtime.
    pub fn read(&self, fields: &mut impl OutputFields) -> Result<S::Output> {
        let output = S::read(fields)?;
        fields.finish()?;
        Ok(output)
    }

    pub fn build(&mut self, output: S::Output) -> Result<S> {
        S::build(output, &mut self.defaults)
    }

    /// Decode the output of a WASM guest.
    pub fn decode(&self, bytes: &[u8]) -> Result<S::Output> {
        let mut budget = self.budget();
        budget.take(bytes.len())?;
        let mut fields = PostcardFields {
            rest: bytes,
            budget,
        };
        let output = S::decode(&mut fields)?;
        if !fields.rest.is_empty() {
            return Err(PluginError::InvalidResponse(format!(
                "{} unexpected trailing bytes",
                fields.rest.len()
            )));
        }
        Ok(output)
    }

    /// To be called after new targets were delivered to a script that mentions
    /// `update_targets`, with whether it had such a function. Whoever sent the
    /// targets was told that it takes them.
    pub fn note_delivery(&self, had_function: bool) {
        if !had_function && !self.has_warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "the plugin did not notice the new targets: it mentions update_targets, but \
                 has no global function of that name"
            );
        }
    }

    /// Whether new targets have an effect. `plugin_takes_them` is whether the
    /// plugin may learn about them.
    pub fn target_changes(&self, plugin_takes_them: bool) -> TargetChanges {
        if plugin_takes_them {
            return TargetChanges::Taken;
        }
        match S::PROTOCOL.facts().target_form {
            TargetForm::Url => TargetChanges::Refused(
                "new targets would have no effect: the plugin makes the URLs itself and has no \
                 update_targets(targets)",
            ),
            TargetForm::Address => TargetChanges::ForRequestsWithout(self.own_targets.clone()),
        }
    }

    /// Switch to new targets. An empty list changes nothing.
    pub fn update_targets(&mut self, targets: &[SocketAddr]) {
        if !targets.is_empty() {
            S::replace_targets(&mut self.defaults, targets.to_vec());
        }
    }
}

/// Picks the address of each request: the plugin's own target if it gave one,
/// otherwise the configured targets in turn.
pub struct TargetPicker {
    targets: Vec<SocketAddr>,
    next: usize,
    names: NameCache,
    own_targets: Arc<OwnTargets>,
}

impl TargetPicker {
    fn new(
        protocol: Protocol,
        targets: Vec<SocketAddr>,
        lookup_timeout: Duration,
        own_targets: Arc<OwnTargets>,
    ) -> Self {
        Self {
            targets,
            next: 0,
            names: NameCache::new(protocol, lookup_timeout, resolve_target),
            own_targets,
        }
    }

    fn replace(&mut self, targets: Vec<SocketAddr>) {
        self.targets = targets;
        self.next = 0;
    }

    fn pick(&mut self, own: Option<String>) -> Result<SocketAddr> {
        self.own_targets.note(own.is_some());
        if let Some(own) = own {
            return match SocketAddr::from_str(&own) {
                Ok(addr) if addr.port() != 0 => Ok(addr),
                _ => self.names.lookup(own),
            };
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
}

type Resolve = fn(&str, Protocol) -> netanvil_types::Result<SocketAddr>;

/// The addresses of the host names a plugin has used as targets.
///
/// Names are looked up on first use and remembered, failures included. The
/// system resolver can take many seconds and cannot be interrupted, so it runs
/// on a thread of its own and the worker waits only for a limited time.
struct NameCache {
    protocol: Protocol,
    timeout: Duration,
    resolve: Resolve,
    known: HashMap<String, std::result::Result<SocketAddr, String>>,
    waiting: HashSet<String>,
    /// Started when the first name is used.
    resolver: Option<Resolver>,
}

struct Resolver {
    names: mpsc::Sender<String>,
    results: mpsc::Receiver<(String, std::result::Result<SocketAddr, String>)>,
}

impl Resolver {
    /// The thread ends after the cache is dropped.
    fn start(protocol: Protocol, resolve: Resolve) -> Result<Self> {
        let (names, requested) = mpsc::channel::<String>();
        let (found, results) = mpsc::channel();
        std::thread::Builder::new()
            .name("netanvil-plugin-dns".into())
            .spawn(move || {
                for name in requested {
                    let result = resolve(&name, protocol).map_err(|e| e.to_string());
                    if found.send((name, result)).is_err() {
                        return;
                    }
                }
            })
            .map_err(|e| PluginError::InvalidResponse(format!("cannot look up names: {e}")))?;
        Ok(Self { names, results })
    }
}

impl NameCache {
    fn new(protocol: Protocol, timeout: Duration, resolve: Resolve) -> Self {
        Self {
            protocol,
            timeout,
            resolve,
            known: HashMap::new(),
            waiting: HashSet::new(),
            resolver: None,
        }
    }

    fn lookup(&mut self, target: String) -> Result<SocketAddr> {
        if let Some(result) = self.known.get(&target) {
            return result.clone().map_err(PluginError::InvalidResponse);
        }
        if target.len() > MAX_TARGET_BYTES {
            return Err(PluginError::InvalidResponse(
                "the target is too long".into(),
            ));
        }
        check_target(&target, self.protocol)
            .map_err(|e| PluginError::InvalidResponse(e.to_string()))?;
        while self.receive(Duration::ZERO) {}
        if !self.known.contains_key(&target) && !self.waiting.contains(&target) {
            self.request(&target)?;
            let deadline = Instant::now() + self.timeout;
            while !self.known.contains_key(&target)
                && self.receive(deadline.saturating_duration_since(Instant::now()))
            {}
        }
        match self.known.get(&target) {
            Some(result) => result.clone().map_err(PluginError::InvalidResponse),
            None => Err(PluginError::InvalidResponse(format!(
                "the address of target '{target}' is not known yet"
            ))),
        }
    }

    fn request(&mut self, target: &str) -> Result<()> {
        if self.waiting.len() >= MAX_WAITING_LOOKUPS {
            return Err(PluginError::InvalidResponse(format!(
                "cannot look up target '{target}': too many lookups are unfinished"
            )));
        }
        if self.resolver.is_none() {
            self.resolver = Some(Resolver::start(self.protocol, self.resolve)?);
        }
        let resolver = self.resolver.as_ref().expect("started above");
        resolver.names.send(target.into()).map_err(|_| {
            PluginError::InvalidResponse(format!("cannot look up target '{target}'"))
        })?;
        self.waiting.insert(target.into());
        Ok(())
    }

    /// Take one result if it arrives in time.
    fn receive(&mut self, timeout: Duration) -> bool {
        let Some(resolver) = &self.resolver else {
            return false;
        };
        let Ok((name, result)) = resolver.results.recv_timeout(timeout) else {
            return false;
        };
        self.waiting.remove(&name);
        if self.known.len() >= MAX_CACHED_NAMES {
            self.known.clear();
        }
        self.known.insert(name, result);
        true
    }
}

fn decode_error(e: postcard::Error) -> PluginError {
    PluginError::InvalidResponse(format!("postcard: {e}"))
}

/// Reads the output of a WASM guest: the fields of the protocol one after the
/// other, each in postcard encoding.
///
/// The encoding has no field names, so optional fields can only be left out at
/// the end. That is also how fields can be added without breaking guests.
pub struct PostcardFields<'a> {
    rest: &'a [u8],
    budget: Budget,
}

impl PostcardFields<'_> {
    fn next<T: DeserializeOwned>(&mut self) -> Result<Option<T>> {
        if self.rest.is_empty() {
            return Ok(None);
        }
        let (value, rest) = postcard::take_from_bytes(self.rest).map_err(decode_error)?;
        self.rest = rest;
        Ok(Some(value))
    }

    fn required<T: DeserializeOwned>(&mut self, key: &str) -> Result<T> {
        self.next()?.ok_or_else(|| missing(key))
    }

    /// A list, empty if it is left out.
    fn list<T: DeserializeOwned>(&mut self) -> Result<Vec<T>> {
        let len = self.next::<u64>()?.unwrap_or(0);
        let mut list = Vec::new();
        for _ in 0..len {
            self.budget.take(0)?;
            list.push(self.required("list element")?);
        }
        Ok(list)
    }
}

impl PluginSpec for HttpRequestSpec {
    const PROTOCOL: Protocol = Protocol::Http;
    type Config = ();
    type Output = PluginHttpRequestSpec;
    type Defaults = ();

    fn defaults(_: (), _: TargetPicker) {}

    fn replace_targets(_: &mut (), _: Vec<SocketAddr>) {}

    fn read(fields: &mut impl OutputFields) -> Result<Self::Output> {
        Ok(PluginHttpRequestSpec {
            method: fields.string("method")?.unwrap_or_else(|| "GET".into()),
            url: required(fields, "url")?,
            headers: fields.pairs("headers")?.unwrap_or_default(),
            body: fields.bytes("body")?,
        })
    }

    fn decode(fields: &mut PostcardFields<'_>) -> Result<Self::Output> {
        Ok(PluginHttpRequestSpec {
            method: fields.required("method")?,
            url: fields.required("url")?,
            headers: fields.list()?,
            body: fields.next()?.flatten(),
        })
    }

    fn build(output: Self::Output, _: &mut ()) -> Result<Self> {
        output.into_http_request_spec()
    }
}

/// TCP and UDP output: payload bytes and the plugin's own target.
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

    fn decode(fields: &mut PostcardFields<'_>) -> Result<Self> {
        let bytes: Vec<u8> = fields.required("payload")?;
        let text: Option<String> = fields.next()?.flatten();
        Ok(Self {
            payload: Some(text.map_or(bytes, String::into_bytes)),
            target: fields.next()?.flatten(),
        })
    }
}

/// Per-core state behind [`TcpRequestSpec`] defaults.
pub struct TcpDefaults {
    targets: TargetPicker,
    config: TcpProtocolConfig,
    /// `config.payload`, shared by the requests that use it.
    payload: Bytes,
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

    fn defaults(config: TcpProtocolConfig, targets: TargetPicker) -> TcpDefaults {
        let valid = "distribution was validated with the config";
        // Without `..`, as in the other protocols: a new option is for the requests,
        // and then plugins need it as well, or for the executor.
        let TcpProtocolConfig {
            payload,
            request_size,
            response_size,
            // `build` copies these.
            mode: _,
            framing: _,
            expect_response: _,
            max_response_bytes: _,
            latency_us: _,
            error_rate: _,
            // For the executor.
            connections: _,
        } = &config;
        TcpDefaults {
            targets,
            request_size: (*request_size != ValueDistribution::Fixed(0))
                .then(|| Sampler::new(request_size).expect(valid)),
            response_size: Sampler::new(response_size).expect(valid),
            payload: Bytes::from(payload.clone()),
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

    fn decode(fields: &mut PostcardFields<'_>) -> Result<PayloadOutput> {
        PayloadOutput::decode(fields)
    }

    fn build(output: PayloadOutput, defaults: &mut TcpDefaults) -> Result<Self> {
        let config = &defaults.config;
        let payload = output
            .payload
            .map_or_else(|| defaults.payload.clone(), Bytes::from);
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
            response_max_bytes: config.max_response_bytes,
            mode: config.mode,
            request_size,
            response_size: defaults.response_size.sample(&mut defaults.rng),
            latency_us: config.latency_us,
            error_rate: config.error_rate,
        })
    }
}

/// Per-core state behind [`UdpRequestSpec`] defaults.
pub struct UdpDefaults {
    targets: TargetPicker,
    expect_response: bool,
    payload: Bytes,
}

impl PluginSpec for UdpRequestSpec {
    const PROTOCOL: Protocol = Protocol::Udp;
    type Config = UdpProtocolConfig;
    type Output = PayloadOutput;
    type Defaults = UdpDefaults;

    fn defaults(config: UdpProtocolConfig, targets: TargetPicker) -> UdpDefaults {
        let UdpProtocolConfig {
            payload,
            expect_response,
            // For the executor.
            matching: _,
            max_sockets: _,
            loss_timeout: _,
        } = config;
        UdpDefaults {
            targets,
            expect_response,
            payload: payload.into(),
        }
    }

    fn replace_targets(defaults: &mut UdpDefaults, targets: Vec<SocketAddr>) {
        defaults.targets.replace(targets);
    }

    fn read(fields: &mut impl OutputFields) -> Result<PayloadOutput> {
        PayloadOutput::read(fields)
    }

    fn decode(fields: &mut PostcardFields<'_>) -> Result<PayloadOutput> {
        PayloadOutput::decode(fields)
    }

    fn build(output: PayloadOutput, defaults: &mut UdpDefaults) -> Result<Self> {
        Ok(UdpRequestSpec {
            target: defaults.targets.pick(output.target)?,
            payload: output
                .payload
                .map_or_else(|| defaults.payload.clone(), Bytes::from),
            expect_response: defaults.expect_response,
            response_max_bytes: UDP_RESPONSE_MAX_BYTES,
        })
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
    type Defaults = (TargetPicker, DnsQueryType, bool);

    fn defaults(config: DnsProtocolConfig, targets: TargetPicker) -> Self::Defaults {
        let DnsProtocolConfig {
            query_type,
            recursion,
            // A plugin always names the domain.
            domains: _,
        } = config;
        (targets, query_type, recursion)
    }

    fn replace_targets((picker, ..): &mut Self::Defaults, targets: Vec<SocketAddr>) {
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

    fn decode(fields: &mut PostcardFields<'_>) -> Result<DnsOutput> {
        Ok(DnsOutput {
            query_name: fields.required("query_name")?,
            query_type: fields.next()?,
            recursion: fields.next()?,
            dnssec: fields.next()?.unwrap_or(false),
            target: fields.next()?.flatten(),
        })
    }

    fn build(
        output: DnsOutput,
        (picker, query_type, recursion): &mut Self::Defaults,
    ) -> Result<Self> {
        let query_type = match output.query_type {
            Some(name) => DnsQueryType::from_str(&name)
                .map_err(|e| PluginError::InvalidResponse(e.to_string()))?,
            None => *query_type,
        };
        Ok(DnsRequestSpec {
            server: picker.pick(output.target)?,
            query_name: output.query_name,
            query_type,
            recursion: output.recursion.unwrap_or(*recursion),
            dnssec: output.dnssec,
            txid: 0,
        })
    }
}

/// Redis output before defaults.
pub struct RedisOutput {
    command: String,
    args: Vec<String>,
    target: Option<String>,
}

impl PluginSpec for RedisRequestSpec {
    const PROTOCOL: Protocol = Protocol::Redis;
    type Config = RedisProtocolConfig;
    type Output = RedisOutput;
    type Defaults = TargetPicker;

    fn defaults(config: RedisProtocolConfig, targets: TargetPicker) -> TargetPicker {
        let RedisProtocolConfig {
            // A plugin always names its command.
            command: _,
            args: _,
            // These belong to the connection, so the executor handles them.
            password: _,
            db: _,
            connections: _,
        } = config;
        targets
    }

    fn replace_targets(picker: &mut TargetPicker, targets: Vec<SocketAddr>) {
        picker.replace(targets);
    }

    fn read(fields: &mut impl OutputFields) -> Result<RedisOutput> {
        Ok(RedisOutput {
            command: required(fields, "command")?,
            args: fields.strings("args")?.unwrap_or_default(),
            target: fields.string("target")?,
        })
    }

    fn decode(fields: &mut PostcardFields<'_>) -> Result<RedisOutput> {
        Ok(RedisOutput {
            command: fields.required("command")?,
            args: fields.list()?,
            target: fields.next()?.flatten(),
        })
    }

    fn build(output: RedisOutput, picker: &mut TargetPicker) -> Result<Self> {
        Ok(RedisRequestSpec {
            target: picker.pick(output.target)?,
            command: output.command,
            args: output.args.into_iter().map(Bytes::from).collect(),
        })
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

    impl<S: PluginSpec> SpecBuilder<S> {
        fn postcard(&mut self, bytes: &[u8]) -> Result<S> {
            let output = self.decode(bytes)?;
            self.build(output)
        }
    }

    fn encode(value: &impl Serialize) -> Vec<u8> {
        postcard::to_allocvec(value).unwrap()
    }

    /// The wire form of a TCP or UDP request.
    fn udp(payload: &[u8], payload_str: Option<&str>) -> (Vec<u8>, Option<String>) {
        (payload.to_vec(), payload_str.map(Into::into))
    }

    #[test]
    fn invalid_postcard_is_an_error() {
        let bad = &[0xFF, 0xFF, 0xFF];
        let t = &["127.0.0.1:1"];
        assert!(builder::<HttpRequestSpec>(&[], ()).postcard(bad).is_err());
        assert!(builder::<TcpRequestSpec>(t, Default::default())
            .postcard(bad)
            .is_err());
        assert!(builder::<DnsRequestSpec>(t, Default::default())
            .postcard(bad)
            .is_err());
        assert!(builder::<UdpRequestSpec>(t, Default::default())
            .postcard(bad)
            .is_err());
        assert!(builder::<RedisRequestSpec>(t, Default::default())
            .postcard(bad)
            .is_err());
    }

    #[test]
    fn postcard_payload_as_string_or_bytes() {
        let mut b = builder::<UdpRequestSpec>(&["127.0.0.1:1"], Default::default());
        let spec = b.postcard(&encode(&udp(b"", Some("HELLO")))).unwrap();
        assert_eq!(spec.payload, &b"HELLO"[..]);
        assert!(spec.expect_response);
        let spec = b.postcard(&encode(&udp(&[0xCA, 0xFE], None))).unwrap();
        assert_eq!(spec.payload, vec![0xCA, 0xFE]);
    }

    #[test]
    fn configured_targets_are_used_in_turn() {
        let mut b =
            builder::<UdpRequestSpec>(&["udp://127.0.0.1:1", "127.0.0.2:2"], Default::default());
        let bytes = encode(&udp(b"x", None));
        let mut next = || b.postcard(&bytes).unwrap().target.to_string();
        assert_eq!(next(), "127.0.0.1:1");
        assert_eq!(next(), "127.0.0.2:2");
        assert_eq!(next(), "127.0.0.1:1");
    }

    #[test]
    fn new_targets_have_an_effect_if_a_request_had_none_of_its_own() {
        let check = |b: &SpecBuilder<UdpRequestSpec>| b.target_changes(false).check();
        let mut b = builder::<UdpRequestSpec>(&["127.0.0.1:1"], Default::default());
        assert!(check(&b).is_ok(), "nothing is known yet");
        let own = encode(&(udp(b"x", None), Some("127.0.0.9:9")));
        b.postcard(&own).unwrap();
        assert!(check(&b).unwrap_err().contains("a target of their own"));
        b.postcard(&encode(&udp(b"x", None))).unwrap();
        assert!(check(&b).is_ok());

        // It can change its own.
        let b = builder::<UdpRequestSpec>(&["127.0.0.1:1"], Default::default());
        assert!(b.target_changes(true).check().is_ok());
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
            let spec = b.postcard(&own(given)).unwrap();
            assert_eq!(spec.target.to_string(), expected);
        }
        let named = b.postcard(&own(Some("localhost:7"))).unwrap();
        assert!(named.target.ip().is_loopback());
        assert!(b.postcard(&own(Some("nonsense"))).is_err());
        assert!(b.postcard(&own(Some("127.0.0.1:0"))).is_err());

        let mut junk = own(None);
        junk.push(7);
        assert!(b.postcard(&junk).is_err());
    }

    #[test]
    fn no_target_at_all_is_an_error() {
        let mut b = builder::<UdpRequestSpec>(&[], Default::default());
        assert!(b.postcard(&encode(&udp(b"x", None))).is_err());
    }

    #[test]
    fn target_updates_take_effect() {
        let mut b = builder::<UdpRequestSpec>(&["127.0.0.1:1"], Default::default());
        let bytes = encode(&udp(b"x", None));
        b.update_targets(&[]);
        assert_eq!(b.postcard(&bytes).unwrap().target.port(), 1);
        b.update_targets(&["127.0.0.2:3".parse().unwrap()]);
        assert_eq!(b.postcard(&bytes).unwrap().target.port(), 3);
    }

    #[test]
    fn tcp_options_come_from_the_config() {
        let config = TcpProtocolConfig {
            mode: netanvil_types::TcpTestMode::RR,
            framing: netanvil_types::TcpFraming::LengthPrefixed { width: 2 },
            response_size: ValueDistribution::Fixed(77),
            expect_response: false,
            max_response_bytes: 78,
            latency_us: Some(5),
            error_rate: Some(6),
            ..Default::default()
        };
        let tcp = |len: usize| encode(&udp(&vec![1; len], None));
        let mut b = builder::<TcpRequestSpec>(&["127.0.0.1:1"], config.clone());
        let spec = b.postcard(&tcp(9)).unwrap();
        assert_eq!(spec.mode, config.mode);
        assert_eq!(spec.framing, config.framing);
        assert_eq!((spec.request_size, spec.response_size), (9, 77));
        assert!(!spec.expect_response);
        assert_eq!(spec.response_max_bytes, 78);
        assert_eq!((spec.latency_us, spec.error_rate), (Some(5), Some(6)));
        assert!(b.postcard(&tcp(70_000)).is_err());

        let sized = TcpProtocolConfig {
            request_size: ValueDistribution::Fixed(4),
            ..config
        };
        let mut b = builder::<TcpRequestSpec>(&["127.0.0.1:1"], sized);
        assert_eq!(b.postcard(&tcp(9)).unwrap().request_size, 4);

        let mut b = builder::<TcpRequestSpec>(&["127.0.0.1:1"], Default::default());
        assert_eq!(b.postcard(&tcp(70_000)).unwrap().payload.len(), 70_000);
    }

    #[test]
    fn unknown_query_type_and_method_are_errors() {
        let mut dns = builder::<DnsRequestSpec>(&["127.0.0.1:53"], Default::default());
        let query = |query_type: &str| encode(&("a.example", query_type, true, false));
        assert!(dns.postcard(&query("aaaa")).is_ok());
        assert!(dns.postcard(&query("BOGUS")).is_err());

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
            web.postcard(&request("post")).unwrap().method,
            http::Method::POST
        );
        assert!(web.postcard(&request("NOT A METHOD")).is_err());
    }

    #[test]
    fn trailing_postcard_fields_are_optional() {
        let t = &["127.0.0.1:1"];
        let mut web = builder::<HttpRequestSpec>(&[], ());
        let spec = web.postcard(&encode(&("PUT", "http://a/"))).unwrap();
        assert_eq!(
            (spec.method, spec.url.as_str()),
            (http::Method::PUT, "http://a/")
        );
        assert!(spec.headers.is_empty() && spec.body.is_none());
        let headers = vec![("a", "b"), ("c", "d")];
        let spec = web
            .postcard(&encode(&("PUT", "http://a/", headers)))
            .unwrap();
        assert_eq!(spec.headers[1], ("c".into(), "d".into()));
        assert!(web.postcard(&encode(&"PUT")).is_err());

        // What the guest leaves out comes from the configuration.
        let config = DnsProtocolConfig {
            query_type: DnsQueryType::MX,
            recursion: false,
            ..Default::default()
        };
        let mut dns = builder::<DnsRequestSpec>(t, config);
        let spec = dns.postcard(&encode(&"a.example")).unwrap();
        assert_eq!((spec.query_type, spec.recursion), (DnsQueryType::MX, false));
        let spec = dns.postcard(&encode(&("a.example", "TXT"))).unwrap();
        assert_eq!(
            (spec.query_type, spec.recursion),
            (DnsQueryType::TXT, false)
        );
        let spec = dns
            .postcard(&encode(&("a.example", "TXT", true, true)))
            .unwrap();
        assert!(spec.recursion && spec.dnssec);

        let mut udp = builder::<UdpRequestSpec>(t, Default::default());
        assert_eq!(
            udp.postcard(&encode(&b"xy".to_vec())).unwrap().payload,
            &b"xy"[..]
        );
        let mut redis = builder::<RedisRequestSpec>(t, Default::default());
        assert!(redis.postcard(&encode(&"PING")).unwrap().args.is_empty());

        // A field that has begun must be complete.
        let whole = encode(&("PUT", "http://a/", vec![("a", "b")], Some(b"body".to_vec())));
        for len in 0..whole.len() {
            let decoded = web.postcard(&whole[..len]);
            let ends_after_a_field = [14, 19].contains(&len);
            assert_eq!(decoded.is_ok(), ends_after_a_field, "{len}");
        }
    }

    #[test]
    fn requests_have_a_size_limit() {
        let limits = PluginLimits {
            memory_mb: 16,
            ..Default::default()
        };
        let setup = PluginSetup::new(&[], ()).unwrap().with_limits(limits);
        let mut web = SpecBuilder::<HttpRequestSpec>::new(setup);
        let request = |body: usize| encode(&("PUT", "http://a/", 0u8, Some(vec![1u8; body])));
        assert!(web.postcard(&request(1 << 20)).is_ok());
        assert!(web.postcard(&request(2 << 20)).is_err());

        // Two bytes per header here, but a hundred in memory.
        let headers = |n: usize| encode(&("PUT", "http://a/", vec![("", ""); n]));
        assert!(web.postcard(&headers(10_000)).is_ok());
        assert!(web.postcard(&headers(100_000)).is_err());
    }

    /// The cache is on the host's side, where the plugin's memory limit does
    /// not count.
    #[test]
    fn long_names_are_not_remembered() {
        fn resolve(_: &str, _: Protocol) -> netanvil_types::Result<SocketAddr> {
            Ok("127.0.0.1:1".parse().unwrap())
        }
        let mut names = NameCache::new(Protocol::Udp, Duration::from_secs(60), resolve);
        let longest = "x".repeat(MAX_TARGET_BYTES - 2) + ":1";
        assert!(names.lookup(longest.clone()).is_ok());
        for i in 0..10 {
            let error = names.lookup(format!("{i}{longest}")).unwrap_err();
            assert!(error.to_string().contains("too long"), "{error}");
        }
        assert_eq!((names.known.len(), names.waiting.len()), (1, 0));
    }

    #[test]
    fn slow_lookups_do_not_hold_up_the_worker() {
        fn slow(name: &str, _: Protocol) -> netanvil_types::Result<SocketAddr> {
            if name.starts_with("slow") {
                std::thread::sleep(Duration::from_millis(500));
            }
            Ok("127.0.0.1:1".parse().unwrap())
        }
        let timeout = Duration::from_millis(20);
        let mut names = NameCache::new(Protocol::Udp, timeout, slow);
        let patient = Duration::from_secs(60);
        names.timeout = patient;
        assert_eq!(names.lookup("fast:1".into()).unwrap().port(), 1);

        names.timeout = timeout;
        let start = Instant::now();
        assert!(names.lookup("slow:1".into()).is_err());
        // Known to be on its way, so these do not wait at all.
        names.timeout = patient;
        for _ in 0..100 {
            assert!(names.lookup("slow:1".into()).is_err());
        }
        assert!(start.elapsed() < Duration::from_millis(400), "waited");
        assert!(names.lookup("fast:1".into()).is_ok());

        while names.lookup("slow:1".into()).is_err() {
            assert!(start.elapsed() < patient);
            std::thread::sleep(Duration::from_millis(5));
        }

        names.timeout = Duration::ZERO;
        for i in 0..MAX_WAITING_LOOKUPS + 5 {
            assert!(names.lookup(format!("slow{i}:1")).is_err());
        }
        assert!(names.waiting.len() <= MAX_WAITING_LOOKUPS);
    }
}
