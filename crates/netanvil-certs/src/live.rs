//! Certificates while they are in use.
//!
//! Their files are read again and again. So a renewed certificate counts without a
//! restart, and so does a new list of revoked ones. What cannot be used changes nothing.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use netanvil_serve::{ClientTls, Kind, Serial, ServerTls};
use rustls::client::Resumption;
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::danger::ClientCertVerifier;
use rustls::server::NoServerSessionStorage;
use rustls::sign::SingleCertAndKey;
use rustls::time_provider::TimeProvider;
use rustls::{CertificateError, ClientConfig, ServerConfig};
use tracing::Level;

use crate::certificate::{how_to_renew, utc};
use crate::list::Number;
use crate::tls::{
    is_of_another_ca, provider, unix_time, Clients, Own, OwnContent, Servers, Trust, TrustContent,
    TrustedCa, Validity,
};
use crate::{Error, Files, Fingerprint, Lifetime};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Where the time comes from.
#[derive(Clone)]
pub struct Clock(Arc<dyn Fn() -> SystemTime + Send + Sync>);

impl Clock {
    /// That of this machine.
    pub fn system() -> Self {
        Self::new(SystemTime::now)
    }

    /// One that a test can turn, as it cannot wait until a certificate ends.
    pub fn new(now: impl Fn() -> SystemTime + Send + Sync + 'static) -> Self {
        Self(Arc::new(now))
    }

    pub fn now(&self) -> SystemTime {
        (self.0)()
    }
}

impl fmt::Debug for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Clock").field(&self.now()).finish()
    }
}

impl TimeProvider for Clock {
    fn current_time(&self) -> Option<UnixTime> {
        unix_time(self.now()).ok()
    }
}

/// Something that people have to know about certificates in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub level: Level,
    pub text: String,
}

/// What a notice is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Topic {
    /// Files that cannot be used.
    Unusable(&'static str),
    Revoked(Serial),
    Ends(Serial),
    Ended(Serial),
    OfAnotherCa(Serial),
    CaEnds(Fingerprint),
    CaEnded(Fingerprint),
    NoList(Fingerprint),
    /// The files have an older one than this.
    OldFile(Fingerprint),
    OldList(Fingerprint, Number),
}

/// Notices that are not said again and again.
struct Notices<'a> {
    /// When each of them was said last.
    said: &'a mut HashMap<Topic, SystemTime>,
    now: SystemTime,
    new: Vec<Notice>,
}

impl Notices<'_> {
    fn say(&mut self, level: Level, text: String) {
        self.new.push(Notice { level, text });
    }

    /// Say this now if it is so, and again every day as long as it is so.
    fn daily(&mut self, topic: Topic, level: Level, is_so: bool, text: impl FnOnce() -> String) {
        let since = |last: &SystemTime| self.now.duration_since(*last);
        let is_due = |last: &SystemTime| since(last).map_or(true, |since| since >= DAY);
        if !is_so {
            self.said.remove(&topic);
        } else if self.said.get(&topic).is_none_or(is_due) {
            self.said.insert(topic, self.now);
            self.say(level, text());
        }
    }

    /// Say this now if it is so, and never again unless it was not so for a while.
    fn once(&mut self, topic: Topic, level: Level, is_so: bool, text: impl FnOnce() -> String) {
        if !is_so {
            self.said.remove(&topic);
        } else if self.said.insert(topic, self.now).is_none() {
            self.say(level, text());
        }
    }
}

/// Files that only make sense together, and what was made from them.
struct Part<C, V> {
    content: C,
    value: V,
    /// Why the files cannot be used now, and how often in a row that was so.
    failure: Option<(Error, u32)>,
}

impl<C: PartialEq, V> Part<C, V> {
    fn new(content: C, value: V) -> Self {
        Self {
            content,
            value,
            failure: None,
        }
    }

    /// Look at the files again. Returns whether there is something new to use.
    fn refresh(
        &mut self,
        content: Result<C, Error>,
        make: impl FnOnce(&C, &V) -> Result<V, Error>,
    ) -> bool {
        let made = match content {
            Ok(content) if content == self.content => Ok(None),
            Ok(content) => make(&content, &self.value).map(|value| Some((content, value))),
            Err(e) => Err(e),
        };
        let new = match made {
            Ok(new) => {
                self.failure = None;
                new
            }
            Err(e) => {
                let before = self.failure.take().map_or(0, |(_, times)| times);
                self.failure = Some((e, before + 1));
                None
            }
        };
        let is_new = new.is_some();
        if let Some((content, value)) = new {
            (self.content, self.value) = (content, value);
        }
        is_new
    }

    fn report(&self, what: &'static str, notices: &mut Notices) {
        // Somebody may be replacing one file after the other. So the first time says
        // nothing.
        let failure = self.failure.as_ref().filter(|(_, times)| *times > 1);
        notices.daily(
            Topic::Unusable(what),
            Level::ERROR,
            failure.is_some(),
            || {
                let why = failure.map(|(e, _)| e.to_string()).unwrap_or_default();
                format!("cannot use {what}, so what was read before stays in use: {why}")
            },
        );
    }
}

/// Whom to believe, and with what this is checked.
struct Believed<V> {
    trust: Trust,
    verifier: Arc<V>,
    /// The CAs whose list is older in the files, or missing there.
    kept: Vec<Fingerprint>,
}

/// One side of connections: a service or a client.
trait Side: Sized + Send + Sync + 'static {
    /// Checks the other side.
    type Verifier: Send + Sync;

    /// `peer` is what the other side has to be.
    fn verifier(peer: Kind, trust: &Trust) -> Result<Self::Verifier, String>;

    fn new(verifier: Arc<Self::Verifier>, own: &Own, clock: &Clock) -> Self;
}

/// The files of one side.
struct Live<S: Side> {
    files: Files,
    kind: Kind,
    peer: Kind,
    clock: Clock,
    read: Mutex<Read<S::Verifier>>,
    /// What connections use. It is made from what was read.
    side: RwLock<Arc<S>>,
}

struct Read<V> {
    trust: Part<TrustContent, Believed<V>>,
    own: Part<OwnContent, Own>,
    /// Whether none of the CAs has signed the own certificate.
    is_of_another_ca: bool,
    said: HashMap<Topic, SystemTime>,
}

impl<S: Side> Live<S> {
    /// What cannot work is an error now, and not only a notice.
    fn start(files: &Files, kind: Kind, peer: Kind, clock: Clock) -> Result<Self, Error> {
        let now = clock.now();
        let content = files.read_trust()?;
        let trust = Self::believed(files, peer, files.trust(&content)?)?;
        files.check_cas(&trust.trust, now)?;
        let trust = Part::new(content, trust);
        let content = files.read_own()?;
        let own = files.own(&content, kind, files.dir(kind), now)?;
        if trust.value.trust.has_revoked(&own.serial) {
            let revoked = format!("it has been revoked. {}", another(files, kind));
            return Err(Error::file(&files.certificate)(revoked));
        }
        let side = S::new(trust.value.verifier.clone(), &own, &clock);
        Ok(Self {
            files: files.clone(),
            kind,
            peer,
            clock,
            read: Mutex::new(Read {
                is_of_another_ca: is_of_another_ca(&trust.value.trust, &own.certificate.cert, kind),
                trust,
                own: Part::new(content, own),
                said: HashMap::new(),
            }),
            side: RwLock::new(Arc::new(side)),
        })
    }

    fn believed(files: &Files, peer: Kind, trust: Trust) -> Result<Believed<S::Verifier>, Error> {
        let verifier = S::verifier(peer, &trust).map_err(Error::file(&files.trusted))?;
        Ok(Believed {
            verifier: Arc::new(verifier),
            trust,
            kept: Vec::new(),
        })
    }

    fn side(&self) -> Arc<S> {
        self.side.read().unwrap().clone()
    }

    /// Whether somebody still looks at the files. If an error in the program has ended that,
    /// nobody would notice any more what was revoked.
    fn is_kept_fresh(&self) -> Result<(), String> {
        match self.read.is_poisoned() {
            false => Ok(()),
            true => Err(
                "cannot look at its certificates any more because of an error in the program, \
                 and has to be started again"
                    .into(),
            ),
        }
    }

    /// Look at the files again, and take over what is new. Returns what people should
    /// know now.
    fn refresh(&self) -> Vec<Notice> {
        let files = &self.files;
        let mut read = self.read.lock().unwrap();
        let now = self.clock.now();
        let Read {
            trust,
            own,
            is_of_another_ca: is_foreign,
            said,
        } = &mut *read;
        let mut notices = Notices {
            said,
            now,
            new: Vec::new(),
        };

        // Each part on its own: a mistake in one of them must not keep the other from
        // being used.
        let new_trust = trust.refresh(files.read_trust(), |content, before| {
            let mut trust = files.trust(content)?;
            let kept = trust.keep(&before.trust);
            let kept = kept.map_err(Error::file(&files.lists()))?;
            let believed = Self::believed(files, self.peer, trust)?;
            Ok(Believed { kept, ..believed })
        });
        let new_own = own.refresh(files.read_own(), |content, _| {
            files.own(content, self.kind, files.dir(self.kind), now)
        });
        let (trust, own) = (&*trust, &*own);
        if new_trust || new_own {
            let side = S::new(trust.value.verifier.clone(), &own.value, &self.clock);
            *self.side.write().unwrap() = Arc::new(side);
            let certificate = &own.value.certificate.cert;
            *is_foreign = is_of_another_ca(&trust.value.trust, certificate, self.kind);
        }
        if new_trust {
            let cas: Vec<_> = trust.value.trust.cas.iter().map(describe).collect();
            let place = files.trusted.display();
            let text = format!("from now on, trusts what is in {place}: {}", cas.join("; "));
            notices.say(Level::INFO, text);
        }
        if new_own {
            let text = format!(
                "from now on, uses the new certificate in {}: number {}, valid until {}",
                files.certificate.display(),
                own.value.serial,
                utc(own.value.validity.until)
            );
            notices.say(Level::INFO, text);
        }
        trust.report("the files that say whom to trust", &mut notices);
        own.report("the new certificate", &mut notices);
        self.about_own(&own.value, &trust.value.trust, &mut notices);
        let topic = Topic::OfAnotherCa(own.value.serial.clone());
        notices.once(topic, Level::WARN, *is_foreign, || {
            let next = match files.dir(self.kind) {
                Some(dir) => format!(
                    ". To have one of these sign the next: {}",
                    how_to_renew(self.kind, Some(dir))
                ),
                None => String::new(),
            };
            format!(
                "no CA in {} has signed {}. That is only right if the other side trusts \
                 others{next}",
                files.trusted.display(),
                files.certificate.display()
            )
        });
        self.about_trust(&trust.value, &mut notices);
        notices.new
    }

    fn about_own(&self, own: &Own, trust: &Trust, notices: &mut Notices) {
        let (now, until) = (notices.now, own.validity.until);
        let place = self.files.certificate.display();
        let another = another(&self.files, self.kind);
        let revoked = trust.has_revoked(&own.serial);
        notices.daily(
            Topic::Revoked(own.serial.clone()),
            Level::ERROR,
            revoked,
            || format!("the certificate in {place} has been revoked. {another}"),
        );
        let ended = now >= until;
        notices.daily(
            Topic::Ended(own.serial.clone()),
            Level::ERROR,
            ended,
            || {
                format!(
                    "the certificate in {place} was valid until {}, and nobody accepts it any \
                     more. {another}",
                    utc(until)
                )
            },
        );
        let ends_soon = !ended && own.validity.ends_soon(now);
        notices.daily(
            Topic::Ends(own.serial.clone()),
            Level::WARN,
            ends_soon,
            || {
                format!(
                    "the certificate in {place} is only valid until {}. {another}",
                    utc(until)
                )
            },
        );
    }

    fn about_trust<V>(&self, believed: &Believed<V>, notices: &mut Notices) {
        let now = notices.now;
        let (place, lists) = (&self.files.trusted, self.files.lists());
        let (place, lists) = (place.display(), lists.display());
        for ca in &believed.trust.cas {
            let id = Fingerprint::of(&ca.der);
            let until = ca.validity.until;
            let renew = "Where the CA is: netanvil-cli certs renew ca";
            let ended = now >= until;
            notices.daily(Topic::CaEnded(id), Level::ERROR, ended, || {
                format!(
                    "the CA {id} in {place} was valid until {}, and with it all that it has \
                     signed. {renew}",
                    utc(until)
                )
            });
            let ends_soon = !ended && ca.validity.ends_soon(now);
            notices.daily(Topic::CaEnds(id), Level::WARN, ends_soon, || {
                format!(
                    "the CA {id} in {place} is only valid until {}, and with it all that it has \
                     signed. {renew}",
                    utc(until)
                )
            });

            notices.once(Topic::NoList(id), Level::WARN, ca.list.is_none(), || {
                format!(
                    "there is no list of the CA {id} in {lists}. So whatever it has revoked is \
                     still accepted here"
                )
            });
            let is_kept = believed.kept.contains(&id);
            notices.daily(Topic::OldFile(id), Level::ERROR, is_kept, || {
                format!(
                    "the list of the CA {id} in {lists} is older than the one in use, or missing. \
                     Put the newest one there, as only that knows all revoked certificates after \
                     a restart"
                )
            });
            if let Some(list) = &ca.list {
                let is_old = list.until().is_some_and(|until| now >= until);
                let topic = Topic::OldList(id, list.number().clone());
                notices.daily(topic, Level::WARN, is_old, || {
                    format!(
                        "the list of the CA {id} in {lists} was to be replaced by {}. There is a \
                         new one where the CA is, after each certificate that it signs",
                        list.until().map(utc).unwrap_or_default()
                    )
                });
            }
        }
    }
}

/// How to get another certificate for these files.
fn another(files: &Files, kind: Kind) -> String {
    match files.dir(kind) {
        Some(dir) => format!("For another one: {}", how_to_renew(kind, Some(dir))),
        None => "Replace it by another one".into(),
    }
}

/// A CA for people, with what it has revoked.
fn describe(ca: &TrustedCa) -> String {
    let id = Fingerprint::of(&ca.der);
    match &ca.list {
        Some(list) => format!("CA {id}, whose list is {list}"),
        None => format!("CA {id}, which has no list"),
    }
}

impl Validity {
    /// Whether it is time for the next certificate.
    fn ends_soon(&self, now: SystemTime) -> bool {
        let life = self.until.duration_since(self.from).unwrap_or_default();
        let last = Lifetime::LAST_DAYS.as_duration().min(life / 3);
        self.until
            .checked_sub(last)
            .is_none_or(|start| now >= start)
    }
}

impl Files {
    /// How often those that are in use are read again. The documentation gives this, and is
    /// tested with it.
    pub const READ_AGAIN: Duration = Duration::from_secs(10);

    /// For a service of this kind. Nobody can talk to it without a certificate of a
    /// CA that it trusts. What such a client may do is not decided here.
    pub fn server(&self, kind: Kind, clock: Clock) -> Result<Arc<ServerFiles>, Error> {
        // What a client has to be depends on what it wants.
        let live = Live::start(self, kind, kind, clock)?;
        Ok(Arc::new(ServerFiles(live)))
    }

    /// For a client of this kind. It only talks to services of the kind `server` with a
    /// certificate of a CA that it trusts.
    pub fn client(
        &self,
        kind: Kind,
        server: Kind,
        clock: Clock,
    ) -> Result<Arc<ClientFiles>, Error> {
        let live = Live::start(self, kind, server, clock)?;
        Ok(Arc::new(ClientFiles(live)))
    }
}

/// Both sides use the same versions and ciphers.
const HAS_CIPHERS: &str = "the provider has ciphers for the usual versions of TLS";

/// The files of a service while it runs.
pub struct ServerFiles(Live<ServerSide>);

struct ServerSide {
    config: Arc<ServerConfig>,
    clients: Arc<Clients>,
    until: SystemTime,
}

impl Side for ServerSide {
    type Verifier = Clients;

    fn verifier(_: Kind, trust: &Trust) -> Result<Clients, String> {
        Clients::new(trust)
    }

    fn new(clients: Arc<Clients>, own: &Own, clock: &Clock) -> Self {
        let mut config = ServerConfig::builder_with_details(provider(), Arc::new(clock.clone()))
            .with_safe_default_protocol_versions()
            .expect(HAS_CIPHERS)
            .with_client_cert_verifier(clients.clone())
            .with_cert_resolver(Arc::new(SingleCertAndKey::from(own.certificate.clone())));
        // A client that comes back would keep the certificate of its last visit,
        // without another look at it.
        config.session_storage = Arc::new(NoServerSessionStorage {});
        Self {
            config: Arc::new(config),
            clients,
            until: own.validity.until,
        }
    }
}

impl ServerFiles {
    /// See [`ClientFiles::refresh`].
    pub fn refresh(&self) -> Vec<Notice> {
        self.0.refresh()
    }

    /// See [`ClientFiles::keep_fresh`].
    pub fn keep_fresh(self: &Arc<Self>) -> std::io::Result<()> {
        keep_fresh(self, Self::refresh)
    }
}

impl ServerTls for ServerFiles {
    fn kind(&self) -> Kind {
        self.0.kind
    }

    fn config(&self) -> Arc<ServerConfig> {
        self.0.side().config.clone()
    }

    fn check(&self, certificates: &[CertificateDer<'static>]) -> Result<(), String> {
        let (certificate, others) = certificates
            .split_first()
            .ok_or("a client certificate is required")?;
        let is_fresh = self.0.is_kept_fresh();
        is_fresh.map_err(|why| format!("this {} {why}", self.kind()))?;
        let now = unix_time(self.0.clock.now())?;
        let clients = self.0.side().clients.clone();
        let checked = clients.verify_client_cert(certificate, others, now);
        checked.map(drop).map_err(|e| what_has_changed(&e))
    }

    fn until(&self) -> SystemTime {
        self.0.side().until
    }
}

/// What to tell a client whose certificate was good when it connected.
fn what_has_changed(error: &rustls::Error) -> String {
    let time = |time: &UnixTime| utc(SystemTime::UNIX_EPOCH + Duration::from_secs(time.as_secs()));
    match error {
        rustls::Error::InvalidCertificate(CertificateError::Revoked) => {
            "your certificate has been revoked".into()
        }
        rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer) => {
            "this service does not trust the CA of your certificate any more".into()
        }
        rustls::Error::InvalidCertificate(CertificateError::ExpiredContext {
            time: now,
            not_after,
        }) => format!(
            "your certificate was valid until {}, and here it is {}",
            time(not_after),
            time(now)
        ),
        e => format!("your certificate is not good any more: {e}"),
    }
}

/// The files of a client while it runs.
pub struct ClientFiles(Live<ClientSide>);

struct ClientSide {
    config: Arc<ClientConfig>,
    servers: Arc<Servers>,
    own: Own,
}

impl Side for ClientSide {
    type Verifier = Servers;

    fn verifier(peer: Kind, trust: &Trust) -> Result<Servers, String> {
        Servers::new(peer, trust)
    }

    fn new(servers: Arc<Servers>, own: &Own, clock: &Clock) -> Self {
        // Whom it accepts from now on has nothing to do with earlier connections.
        let servers = Arc::new(servers.afresh());
        let mut config = ClientConfig::builder_with_details(provider(), Arc::new(clock.clone()))
            .with_safe_default_protocol_versions()
            .expect(HAS_CIPHERS)
            .dangerous()
            .with_custom_certificate_verifier(servers.clone())
            .with_client_cert_resolver(Arc::new(SingleCertAndKey::from(own.certificate.clone())));
        config.resumption = Resumption::disabled();
        Self {
            config: Arc::new(config),
            servers,
            own: own.clone(),
        }
    }
}

impl ClientFiles {
    /// Look at the files again, and take over what is new. Returns what people should
    /// know now.
    pub fn refresh(&self) -> Vec<Notice> {
        self.0.refresh()
    }

    /// Do this again and again for as long as somebody uses the files, and write the result
    /// to the log. See [`Files::READ_AGAIN`].
    pub fn keep_fresh(self: &Arc<Self>) -> std::io::Result<()> {
        keep_fresh(self, Self::refresh)
    }
}

impl ClientTls for ClientFiles {
    fn config(&self) -> Arc<ClientConfig> {
        let Live { side, clock, .. } = &self.0;
        let now = clock.now();
        let present = self.0.side();
        if present.servers.still_accepts_all(now) {
            return present.config.clone();
        }
        // The certificate of a server has ended, for example. So all of them have to
        // show theirs again.
        let mut side = side.write().unwrap();
        // Somebody else may have been faster.
        if !side.servers.still_accepts_all(now) {
            *side = Arc::new(ClientSide::new(side.servers.clone(), &side.own, clock));
        }
        side.config.clone()
    }

    fn until(&self) -> SystemTime {
        self.0.side().own.validity.until
    }

    fn now(&self) -> SystemTime {
        self.0.clock.now()
    }

    fn lasts(&self, time: Duration) -> Result<Option<String>, String> {
        self.0.is_kept_fresh()?;
        let validity = self.0.side().own.validity;
        let remedy = another(&self.0.files, self.0.kind);
        lasts(self.0.kind, validity, self.0.clock.now(), time, &remedy)
    }

    fn server_lasts(&self, certificate: &[u8], time: Duration) -> Result<Option<String>, String> {
        let validity = Validity::of(&certificate.into())?;
        let (now, peer) = (self.0.clock.now(), self.0.peer);
        let next = how_to_renew(peer, None);
        let remedy = format!("For the next one, on its machine: {next}");
        let known = lasts(peer, validity, now, time, &remedy)?;
        let ends_soon = validity.ends_soon(now);
        Ok(known.or_else(|| ends_soon.then(|| only_until(validity, &remedy))))
    }

    fn server_until(&self, certificate: &[u8]) -> Result<SystemTime, String> {
        Validity::of(&certificate.into()).map(|validity| validity.until)
    }
}

fn only_until(validity: Validity, remedy: &str) -> String {
    let until = utc(validity.until);
    format!("its certificate is only valid until {until}. {remedy}")
}

/// Whether a certificate is good for as long as this takes from now on. The `remedy`
/// says how to get another one.
fn lasts(
    kind: Kind,
    validity: Validity,
    now: SystemTime,
    time: Duration,
    remedy: &str,
) -> Result<Option<String>, String> {
    if now
        .checked_add(time)
        .is_some_and(|end| end <= validity.until)
    {
        return Ok(None);
    }
    let only_until = only_until(validity, remedy);
    match time > Lifetime::longest(kind).as_duration() {
        // It can be replaced in the meantime. It has to be.
        true => Ok(Some(format!(
            "{only_until}. No certificate lasts as long as this test, so replace it while the \
             test runs"
        ))),
        false => Err(format!("{only_until}. The test would take longer")),
    }
}

fn keep_fresh<T: Send + Sync + 'static>(
    files: &Arc<T>,
    refresh: fn(&T) -> Vec<Notice>,
) -> std::io::Result<()> {
    let files = Arc::downgrade(files);
    let look = move || {
        while let Some(files) = files.upgrade() {
            for Notice { level, text } in refresh(&files) {
                match level {
                    Level::ERROR => tracing::error!("{text}"),
                    Level::WARN => tracing::warn!("{text}"),
                    _ => tracing::info!("{text}"),
                }
            }
            drop(files);
            std::thread::sleep(Files::READ_AGAIN);
        }
    };
    let thread = std::thread::Builder::new().name("certificates".into());
    thread.spawn(look).map(drop)
}
