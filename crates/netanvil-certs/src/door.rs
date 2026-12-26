//! Connections of those who log in at a leader, and of those who have done that.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use netanvil_serve::{timestamp, Kind, Mark, LOGIN_PROTOCOL};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::Resumption;
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::version::TLS13;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme,
};
use tracing::Level;

use crate::ca::is_same_ca;
use crate::certificate::how_to_renew;
use crate::files::{self, Rule};
use crate::keys::{one, to_pem};
use crate::live::{
    forget_everybody, still_looks, Live, Notices, Part, ServerSide, Side, Topic, HAS_CIPHERS,
};
use crate::tls::{
    certificates, check_number, provider, CaWithoutList, Clients, Own, Servers, Trust, TrustedCa,
    Validity, WrongServer,
};
use crate::user_ca::NOT_FOR_USERS;
use crate::{Clock, Details, Error, Files, Fingerprint, Notice, UserCa};

/// The files of a leader at which people log in, while it runs.
///
/// Its own certificate is one of the cluster, like that of every other service. But it only
/// believes those who have logged in at it: a certificate of the cluster is worth nothing
/// here, and one from here nothing at any other service.
pub struct LeaderFiles {
    door: Live<Door>,
    /// The directory of the CA for users.
    users: PathBuf,
    clock: Clock,
    read: Mutex<Read>,
    present: RwLock<Arc<Present>>,
}

/// The CA for users, as it was read last.
struct Read {
    ca: Part<Vec<u8>, Believed>,
    said: HashMap<Topic, SystemTime>,
}

#[derive(Clone)]
struct Believed {
    trust: Arc<Trust>,
    clients: Arc<Clients>,
}

/// What connections use. It is made from all that was read.
struct Present {
    /// For those who have no certificate yet.
    door: Arc<Door>,
    /// For all others.
    api: ServerSide,
}

impl Files {
    /// For the API of a leader at which people log in. The certificate and the CAs are those
    /// of the cluster. `users` is the directory of the [`UserCa`].
    pub fn leader(&self, users: &Path, clock: Clock) -> Result<Arc<LeaderFiles>, Error> {
        let door = Live::start(self, Kind::Server, Kind::Server, clock.clone())?;
        let content = UserCa::read_certificate(users)?;
        let ca = Part::new(content.clone(), believe(users, &content)?);
        let present = RwLock::new(Present::new(door.side(), &ca.value, &clock));
        Ok(Arc::new(LeaderFiles {
            door,
            users: users.into(),
            clock,
            read: Mutex::new(Read {
                ca,
                said: HashMap::new(),
            }),
            present,
        }))
    }

    /// The CA of the cluster that has signed the certificate of a service, so that somebody
    /// can recognise it. `None` if that is not in the file with the CAs.
    pub fn signer(&self, kind: Kind) -> Result<Option<Fingerprint>, Error> {
        let trust = self.trust(&self.read_trust()?)?;
        let chain = files::read(&self.certificate, Rule::Trusted)?;
        let chain = certificates(&chain).map_err(Error::file(&self.certificate))?;
        Ok(trust.signer(&chain, kind).map(TrustedCa::fingerprint))
    }
}

/// Whom a leader believes, if this is in the file with the CA for users.
fn believe(users: &Path, content: &[u8]) -> Result<Believed, Error> {
    let trust = || {
        let ca: CertificateDer = one(content, "certificate")?;
        // Whoever has a certificate of the cluster would need no login.
        if !UserCa::is(&ca) {
            return Err(NOT_FOR_USERS.into());
        }
        let trust = Trust::new(vec![TrustedCa::read(ca)?], Vec::new())?;
        Ok(Believed {
            clients: Arc::new(Clients::new(&trust)?),
            trust: Arc::new(trust),
        })
    };
    trust().map_err(Error::file(users))
}

impl Present {
    fn new(door: Arc<Door>, users: &Believed, clock: &Clock) -> Arc<Self> {
        let Believed { trust, clients } = users.clone();
        let api = ServerSide::new(trust, clients, &door.own, clock);
        Arc::new(Self { door, api })
    }
}

impl LeaderFiles {
    fn present(&self) -> Arc<Present> {
        self.present.read().unwrap().clone()
    }

    /// For those who have logged in.
    pub fn config(&self) -> Arc<ServerConfig> {
        self.present().api.config.clone()
    }

    /// For those who want to do that. Nobody asks them for a certificate.
    pub fn door(&self) -> Arc<ServerConfig> {
        self.present().door.config.clone()
    }

    /// What a client says about itself, if its certificates are still good. The error is for
    /// the client. Only the list of users can say whether it still counts.
    pub fn check(&self, certificates: &[CertificateDer<'static>]) -> Result<Details, String> {
        self.present().api.between(certificates, self.now())?;
        Details::read(&certificates[0])
    }

    /// Whether somebody still [looks at the files](Self::refresh). If an error in the program
    /// has ended that, nobody may use this leader any more.
    pub fn still_looks(&self) -> Result<(), String> {
        still_looks(&self.read)
    }

    /// When the own certificate ends.
    pub fn until(&self) -> SystemTime {
        self.present().api.until
    }

    pub fn now(&self) -> SystemTime {
        self.clock.now()
    }

    /// Look at the files again, and take over what is new. Returns what people should know
    /// now.
    pub fn refresh(&self) -> Vec<Notice> {
        let mut read = self.read.lock().unwrap();
        let Read { ca, said } = &mut *read;
        let mut notices = Notices::new(said, self.now());
        let about_door = self.door.refresh();
        let has_new_ca = ca.refresh(UserCa::read_certificate(&self.users), |content, _| {
            believe(&self.users, content)
        });
        if has_new_ca {
            let users = self.users.display();
            let text =
                format!("there is a new CA for users in {users}, so everybody has to log in");
            notices.say(Level::WARN, text);
        }
        ca.report("the CA for users", &mut notices);
        let door = self.door.side();
        if has_new_ca || !Arc::ptr_eq(&door, &self.present().door) {
            *self.present.write().unwrap() = Present::new(door, &ca.value, &self.clock);
        }
        [about_door, notices.new].concat()
    }
}

/// The side of a leader where people log in.
struct Door {
    config: Arc<ServerConfig>,
    own: Own,
}

impl Side for Door {
    /// Whoever comes here has no certificate.
    const BELIEVES_THEM: bool = false;

    type Verifier = ();

    fn verifier(_: Kind, _: &Trust) -> Result<(), String> {
        Ok(())
    }

    fn cas_without_list(_: &()) -> Vec<CaWithoutList> {
        Vec::new()
    }

    fn new(trust: Arc<Trust>, _: Arc<()>, own: &Own, clock: &Clock) -> Self {
        let mut shown = CertifiedKey::clone(&own.certificate);
        // The client may only know the fingerprint of the CA.
        if let Some(TrustedCa { der: ca, .. }) = trust.signer(&shown.cert, Kind::Server) {
            // It can be in the file of the certificate as well, maybe as it was before.
            shown.cert.retain(|shown| !is_life_of(ca, shown));
            shown.cert.push(ca.clone());
        }
        let mut config = ServerConfig::builder_with_details(provider(), Arc::new(clock.clone()))
            // Nothing older has a value that only one connection has.
            .with_protocol_versions(&[&TLS13])
            .expect(HAS_CIPHERS)
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(SingleCertAndKey::from(shown)));
        config.alpn_protocols = vec![LOGIN_PROTOCOL.to_vec()];
        forget_everybody(&mut config);
        Self {
            config: Arc::new(config),
            own: own.clone(),
        }
    }
}

/// How somebody knows the CA that has signed the certificate of a leader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaderCa {
    /// The administrator has told him. The leader shows the CA itself.
    Fingerprint(Fingerprint),
    /// He has it. There can be several.
    Certificates(Vec<CertificateDer<'static>>),
}

impl LeaderCa {
    /// Those in a file, which nobody else may be able to change.
    pub fn read(path: &Path) -> Result<Self, Error> {
        let cas = certificates(&files::read(path, Rule::Trusted)?).and_then(|cas| {
            // Anything else in it would be a mistake.
            for ca in &cas {
                TrustedCa::read(ca.clone())?;
            }
            Ok(cas)
        });
        cas.map(Self::Certificates).map_err(Error::file(path))
    }
}

/// Connections of somebody who wants to log in at a leader. He has no certificate, but
/// knows the CA of the leader.
pub struct Visitor {
    config: Arc<ClientConfig>,
    leader: Arc<Leader>,
}

/// Checks whether that is the leader.
#[derive(Debug)]
struct Leader {
    ca: LeaderCa,
    /// The CAs that he can believe from now on, once there was a connection.
    known: Mutex<Vec<CertificateDer<'static>>>,
}

impl Visitor {
    pub fn new(ca: LeaderCa, clock: Clock) -> Self {
        let leader = Arc::new(Leader {
            ca,
            known: Mutex::default(),
        });
        let mut config = ClientConfig::builder_with_details(provider(), Arc::new(clock))
            .with_protocol_versions(&[&TLS13])
            .expect(HAS_CIPHERS)
            .dangerous()
            .with_custom_certificate_verifier(leader.clone())
            .with_no_client_auth();
        config.alpn_protocols = vec![LOGIN_PROTOCOL.to_vec()];
        config.resumption = Resumption::disabled();
        Self {
            config: Arc::new(config),
            leader,
        }
    }

    pub fn config(&self) -> Arc<ClientConfig> {
        self.config.clone()
    }

    /// The CA of the leader in PEM form, after a connection to it.
    pub fn ca(&self) -> String {
        let known = self.leader.known.lock().unwrap();
        known.iter().map(|ca| to_pem("CERTIFICATE", ca)).collect()
    }
}

impl Leader {
    /// The CAs that can vouch for it.
    fn cas(&self, shown: &[CertificateDer]) -> Result<Vec<CertificateDer<'static>>, String> {
        match &self.ca {
            LeaderCa::Certificates(cas) => Ok(cas.clone()),
            LeaderCa::Fingerprint(known) => {
                let ca = shown.iter().find(|ca| Fingerprint::of(ca) == *known);
                let ca = ca.ok_or_else(|| {
                    format!(
                        "it shows no CA with the fingerprint {known}. Either this is something \
                         else than a leader daemon, or its CA is another one: ask its \
                         administrator for the fingerprint, or for the file of the CA"
                    )
                })?;
                Ok(vec![ca.clone().into_owned()])
            }
        }
    }

    fn verify(
        &self,
        end_entity: &CertificateDer,
        others: &[CertificateDer],
        name: &ServerName,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, String> {
        // Before anything else. One more is the CA, which the leader shows as well for those
        // who only know the fingerprint.
        check_number(others.get(1..).unwrap_or_default())?;
        // Whether that is true or not, nobody logs in there.
        if let Ok(Some(Mark { kind, name })) = Mark::read(end_entity) {
            if kind != Kind::Server {
                return Err(format!(
                    "its certificate is of kind {kind} ({name}), but people log in at the API of \
                     a leader daemon, which has one of kind {}",
                    Kind::Server
                ));
            }
        }
        let cas = self.cas(others)?;
        check_life(
            &cas,
            SystemTime::UNIX_EPOCH + Duration::from_secs(now.as_secs()),
        )?;
        let trusted = cas.iter().cloned().map(TrustedCa::read);
        let trust = Trust::new(trusted.collect::<Result<_, _>>()?, Vec::new())?;
        let is_between = |shown: &&CertificateDer| !cas.iter().any(|ca| is_life_of(ca, shown));
        let between: Vec<_> = others.iter().filter(is_between).cloned().collect();
        let verified = Servers::new(Kind::Server, &trust)?
            .verify_server_cert(end_entity, &between, name, ocsp, now)
            .map_err(|e| what_is_wrong(&e))?;
        let known = cas.into_iter().map(|ca| newest(ca, others)).collect();
        *self.known.lock().unwrap() = known;
        Ok(verified)
    }
}

/// An error if all CAs that somebody knows have ended. The leader can have a new life of the
/// same one by now, but whoever has its old key could show one as well.
fn check_life(cas: &[CertificateDer], now: SystemTime) -> Result<(), String> {
    let ends = cas.iter().filter_map(|ca| Validity::of(ca).ok());
    match ends.map(|validity| validity.until).max() {
        Some(until) if until <= now => Err(format!(
            "the CA by which you would recognise it was valid until {}, and here it is {}. If \
             this clock is right, ask its administrator for the fingerprint of the renewed CA",
            timestamp(until),
            timestamp(now)
        )),
        _ => Ok(()),
    }
}

/// This CA, or the same one with another life if the leader shows that. Nobody but the CA
/// itself can have signed it.
fn newest(ca: CertificateDer<'static>, shown: &[CertificateDer]) -> CertificateDer<'static> {
    let until = |ca: &CertificateDer| Validity::of(ca).map(|validity| validity.until).ok();
    let renewed = shown
        .iter()
        .filter(|new| is_life_of(&ca, new) && until(new) > until(&ca))
        .max_by_key(|new| until(new));
    renewed.map_or(ca, |new| new.clone().into_owned())
}

/// Whether this is the same CA, now or as it was at another time.
fn is_life_of(ca: &CertificateDer, shown: &CertificateDer) -> bool {
    is_same_ca(ca, shown).unwrap_or(false)
}

/// What to tell somebody who wanted to log in.
fn what_is_wrong(error: &rustls::Error) -> String {
    let time =
        |time: &UnixTime| timestamp(SystemTime::UNIX_EPOCH + Duration::from_secs(time.as_secs()));
    let error = match error {
        rustls::Error::InvalidCertificate(error) => error,
        // It says so itself, for example if the address is not in the certificate.
        rustls::Error::Other(why) => return why.to_string(),
        e => return e.to_string(),
    };
    match error {
        CertificateError::UnknownIssuer | CertificateError::BadSignature => {
            "another CA has signed its certificate. If this is the right leader, it has a new one: \
             ask its administrator for the fingerprint"
                .into()
        }
        CertificateError::ExpiredContext {
            time: now,
            not_after,
        } => format!(
            "its certificate was valid until {}, and here it is {}. If this clock is right, its \
             administrator has to get the next one: {}",
            time(not_after),
            time(now),
            how_to_renew(Kind::Server, None)
        ),
        CertificateError::NotValidYetContext {
            time: now,
            not_before,
        } => format!(
            "its certificate is not valid before {}, but here it is {}. Check the clock of this \
             machine",
            time(not_before),
            time(now)
        ),
        e => format!("its certificate cannot be used: {e:?}"),
    }
}

impl ServerCertVerifier for Leader {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.verify(end_entity, intermediates, server_name, ocsp_response, now)
            .map_err(|why| WrongServer(why).into())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &provider().signature_verification_algorithms;
        verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &provider().signature_verification_algorithms;
        verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        let algorithms = provider().signature_verification_algorithms;
        algorithms.supported_schemes()
    }
}

impl fmt::Debug for Visitor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Visitor").field(&self.leader).finish()
    }
}
