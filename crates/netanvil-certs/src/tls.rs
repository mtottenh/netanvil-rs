//! Connections on which both sides prove who they are.

use std::collections::HashSet;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use netanvil_serve::{Credentials, Kind, Mark, Usage};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{Resumption, WebPkiServerVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{NoServerSessionStorage, WebPkiClientVerifier};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, OtherError,
    RootCertStore, ServerConfig, SignatureScheme,
};
use x509_parser::prelude::{FromDer, X509Certificate};

use crate::certificate::{
    addresses, check_addresses, how_to_renew, how_to_request, point_in_time, utc,
};
use crate::files::{self, Rule};
use crate::keys::has_passphrase;
use crate::{Address, Details, Error};

/// What one side of a connection needs, in PEM form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    /// The CAs that it trusts.
    pub trusted: PathBuf,
    /// Its own certificate, with those between it and the CA if there are any.
    pub certificate: PathBuf,
    pub key: PathBuf,
}

impl Files {
    /// For a service of this kind. Nobody can talk to it without a certificate of a
    /// CA that it trusts. What such a client may do is not decided here.
    pub fn server(&self, kind: Kind, now: SystemTime) -> Result<Arc<ServerConfig>, Error> {
        let own = self.load(kind, now)?;
        let provider = provider();
        let clients = Clients::new(&own.cas, &provider).map_err(Error::file(&self.trusted))?;
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_client_cert_verifier(Arc::new(clients))
            .with_cert_resolver(Arc::new(SingleCertAndKey::from(own.certificate)));
        // A client that comes back would keep the certificate of its last visit,
        // without another look at it.
        config.session_storage = Arc::new(NoServerSessionStorage {});
        config.send_tls13_tickets = 0;
        Ok(Arc::new(config))
    }

    /// For a client of this kind. It only talks to services of the kind `server`
    /// with a certificate of a CA that it trusts.
    pub fn client(&self, kind: Kind, server: Kind, now: SystemTime) -> Result<Credentials, Error> {
        let own = self.load(kind, now)?;
        let provider = provider();
        let servers = Servers::new(server, &own.cas, &provider);
        let servers = servers.map_err(Error::file(&self.trusted))?;
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(servers))
            .with_client_cert_resolver(Arc::new(SingleCertAndKey::from(own.certificate)));
        config.resumption = Resumption::disabled();
        Ok(Credentials {
            tls: Arc::new(config),
            until: own.until,
        })
    }

    fn load(&self, kind: Kind, now: SystemTime) -> Result<Identity, Error> {
        let dir = self.dir(kind);
        let own = self.check(self.read()?, kind, dir, now)?;
        if is_of_another_ca(&own.cas, &own.certificate.cert, kind) {
            let remedy = match dir {
                Some(_) => format!(
                    ". To have one of these sign the next: {}",
                    how_to_renew(kind, dir)
                ),
                None => String::new(),
            };
            tracing::warn!(
                "no CA in {} has signed {}. That is only right if the other side trusts \
                 others{remedy}",
                self.trusted.display(),
                self.certificate.display()
            );
        }
        Ok(own)
    }

    /// The directory of these files if they have the names that they have in a
    /// [`Dir`](crate::Dir). Otherwise no command replaces them.
    fn dir(&self, kind: Kind) -> Option<&Path> {
        let dir = files::above(&self.key);
        let names = [self.key.clone(), self.certificate.clone()];
        let usual = ["key", "crt"].map(|ending| dir.join(format!("{kind}.{ending}")));
        (names == usual).then_some(dir)
    }

    fn read(&self) -> Result<Content, Error> {
        for path in [&self.trusted, &self.certificate, &self.key] {
            files::check_dir(files::above(path))?;
        }
        Ok(Content {
            trusted: files::read(&self.trusted, Rule::Trusted)?,
            certificate: files::read(&self.certificate, Rule::Trusted)?,
            key: files::read(&self.key, Rule::Secret)?,
        })
    }

    /// Whether this can be used. The paths are for errors, and so is `dir`, where a
    /// command can replace the certificate.
    pub(crate) fn check(
        &self,
        content: Content,
        kind: Kind,
        dir: Option<&Path>,
        now: SystemTime,
    ) -> Result<Identity, Error> {
        let cas = certificates(&content.trusted)
            .and_then(|all| {
                all.into_iter()
                    .map(TrustedCa::read)
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(Error::file(&self.trusted))?;
        // Others may be there for later, or still.
        let checked = cas.iter().map(|ca| {
            let remedy = "everybody needs a certificate of a new CA (netanvil-cli certs init)";
            ca.validity.check("the CA", now, remedy)
        });
        checked
            .reduce(|one, other| one.or(other))
            .unwrap_or(Ok(()))
            .map_err(Error::file(&self.trusted))?;

        let certificate = Error::file(&self.certificate);
        let chain = certificates(&content.certificate).map_err(&certificate)?;
        let until = check_own(&chain[0], kind, dir, now).map_err(&certificate)?;
        let key = PrivateKeyDer::from_pem_slice(&content.key).map_err(|_| {
            Error::file(&self.key)(match has_passphrase(&content.key) {
                true => "it has a passphrase, but nobody can be asked for it".into(),
                false => "there is no private key in it".into(),
            })
        })?;
        let certificate = CertifiedKey::from_der(chain, key, &provider()).map_err(|e| {
            Error::file(&self.key)(match e {
                rustls::Error::InconsistentKeys(_) => {
                    let remedy = match self.dir(kind) {
                        Some(_) => {
                            ". If 'netanvil-cli certs install' or 'certs renew' was interrupted, \
                             do that again"
                        }
                        None => "",
                    };
                    format!(
                        "this is not the key of {}, which was signed for another request{remedy}",
                        self.certificate.display()
                    )
                }
                _ => format!("cannot use this key: {e}"),
            })
        })?;
        Ok(Identity {
            cas,
            certificate,
            until,
        })
    }
}

/// What is in [`Files`]. It has no `Debug`, because of the key.
pub(crate) struct Content {
    pub trusted: Vec<u8>,
    pub certificate: Vec<u8>,
    pub key: Vec<u8>,
}

/// One side of a connection.
pub(crate) struct Identity {
    /// Whom it trusts. At least one.
    pub cas: Vec<TrustedCa>,
    /// Its own certificate, with the key.
    pub certificate: CertifiedKey,
    /// When that ends.
    pub until: SystemTime,
}

pub(crate) struct TrustedCa {
    pub der: CertificateDer<'static>,
    validity: Validity,
}

impl TrustedCa {
    /// With the key of anything else, its owner could sign for others.
    pub fn read(der: CertificateDer<'static>) -> Result<Self, String> {
        if !is_ca(&der)? {
            return Err("there is a certificate in it that is not that of a CA".into());
        }
        let validity = Validity::of(&der)?;
        Ok(Self { der, validity })
    }

    pub fn until(&self) -> SystemTime {
        self.validity.until
    }
}

/// Whether a certificate says that its owner may sign others.
pub(crate) fn is_ca(certificate: &CertificateDer) -> Result<bool, String> {
    Ok(parse(certificate)?.is_ca())
}

pub(crate) fn parse<'a>(certificate: &'a CertificateDer) -> Result<X509Certificate<'a>, String> {
    let (_, certificate) =
        X509Certificate::from_der(certificate).map_err(|_| "a certificate is damaged")?;
    Ok(certificate)
}

/// Whether everybody who trusts these CAs believes a certificate: that of a client,
/// or of a server at each of its addresses. In the `chain`, those between it and the
/// CA come after it, if there are any.
pub(crate) fn believe(
    cas: &[TrustedCa],
    chain: &[CertificateDer],
    details: &Details,
    now: SystemTime,
) -> Result<(), String> {
    let kind = details.mark.kind;
    // Without an address, there would be nothing to ask for.
    check_addresses(kind, &details.addresses)?;
    let (certificate, others) = chain.split_first().ok_or("there is no certificate")?;
    let now = now
        .duration_since(UNIX_EPOCH)
        .map(UnixTime::since_unix_epoch)
        .map_err(|_| "the clock of this machine is wrong")?;
    let provider = provider();
    let verified = match kind.usage() {
        Usage::Client => {
            let clients = Clients::new(cas, &provider)?;
            clients
                .verify_client_cert(certificate, others, now)
                .map(drop)
        }
        Usage::Server => {
            let servers = Servers::new(kind, cas, &provider)?;
            details.addresses.iter().try_for_each(|address| {
                let name = address.as_server_name();
                let verified = servers.verify_server_cert(certificate, others, &name, &[], now);
                verified.map(drop)
            })
        }
    };
    verified.map_err(|e| match is_about_the_ca(&e) {
        true => "another CA has signed it, or the one between them is missing in the file".into(),
        false => e.to_string(),
    })
}

/// Whether none of these CAs has signed a certificate for somebody of this kind,
/// whatever else may be wrong with it.
pub(crate) fn is_of_another_ca(cas: &[TrustedCa], chain: &[CertificateDer], kind: Kind) -> bool {
    let is_unknown = || -> Result<bool, String> {
        let (certificate, others) = chain.split_first().ok_or("there is no certificate")?;
        // It may have ended, which would be said first.
        let then = Validity::of(certificate)?.from;
        let then = then.duration_since(UNIX_EPOCH).unwrap_or_default();
        let then = UnixTime::since_unix_epoch(then);
        let provider = provider();
        let verified = match kind.usage() {
            Usage::Client => Clients::new(cas, &provider)?
                .verify_client_cert(certificate, others, then)
                .map(drop),
            Usage::Server => {
                let servers = Servers::new(kind, cas, &provider)?.trusted;
                // The address comes after the CA.
                let nowhere = ServerName::from(IpAddr::from([0, 0, 0, 0]));
                servers.verify(then, |ca| {
                    ca.verify_server_cert(certificate, others, &nowhere, &[], then)
                        .map(drop)
                })
            }
        };
        Ok(verified.is_err_and(|e| is_about_the_ca(&e)))
    };
    is_unknown().unwrap_or(false)
}

/// The names of two CAs can be the same.
fn is_about_the_ca(error: &rustls::Error) -> bool {
    use CertificateError::{BadSignature, UnknownIssuer};
    matches!(
        error,
        rustls::Error::InvalidCertificate(UnknownIssuer | BadSignature)
    )
}

/// All certificates in a text, which are at least one.
pub(crate) fn certificates(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let all: Result<Vec<_>, _> = CertificateDer::pem_slice_iter(pem).collect();
    match all {
        Ok(all) if !all.is_empty() => Ok(all),
        Ok(_) => Err("there is no certificate in it".into()),
        Err(e) => Err(format!("a certificate is damaged: {e}")),
    }
}

/// Whether the other side accepts the own certificate, and until when.
fn check_own(
    certificate: &CertificateDer,
    kind: Kind,
    dir: Option<&Path>,
    now: SystemTime,
) -> Result<SystemTime, String> {
    let ask = |wrong| format!("{wrong}. To ask for one: {}", how_to_request(kind, dir));
    if let Some(mark) = Mark::read(certificate)? {
        check_kind(&mark, kind).map_err(ask)?;
    }
    match kind.usage() {
        Usage::Client => drop(Mark::of_client(certificate).map_err(ask)?),
        Usage::Server => {
            mark_of_server(certificate, kind, dir)?;
            if !is_for_servers(certificate)? {
                return Err(ask(format!("this certificate {NOT_FOR_SERVERS}")));
            }
        }
    }
    let validity = Validity::of(certificate)?;
    let remedy = match dir {
        Some(_) => format!("for the next one: {}", how_to_renew(kind, dir)),
        None => "replace it by the next one".into(),
    };
    validity.check("this certificate", now, &remedy)?;
    Ok(validity.until)
}

/// Who a server is that should be one of this kind. `None` is an agent whose
/// certificate is from before there were marks.
fn mark_of_server(
    certificate: &CertificateDer,
    kind: Kind,
    dir: Option<&Path>,
) -> Result<Option<Mark>, String> {
    match Mark::read(certificate)? {
        None if kind != Kind::Agent => Err(without_mark(certificate, kind, dir)),
        mark => Ok(mark),
    }
}

const NOT_FOR_SERVERS: &str =
    "is not for a server: serverAuth is missing in its extended key usage";

/// As `webpki` sees it: a certificate that does not say anything about its usage is
/// for everything.
fn is_for_servers(certificate: &CertificateDer) -> Result<bool, String> {
    let certificate = parse(certificate)?;
    let usage = certificate.extended_key_usage();
    let usage = usage.map_err(|e| format!("the extended key usage of the certificate: {e}"))?;
    Ok(usage.is_none_or(|usage| usage.value.server_auth))
}

/// What to say about a server with a certificate for something else.
fn not_a_server(certificate: &CertificateDer, kind: Kind) -> String {
    // That it is the one of a leader, for example, says more.
    let mark = Mark::read(certificate).ok().flatten();
    let of_another_kind = mark.and_then(|mark| check_kind(&mark, kind).err());
    of_another_kind.unwrap_or_else(|| {
        format!(
            "its certificate {NOT_FOR_SERVERS}. To ask for another one, on its machine: {}",
            how_to_request(kind, None)
        )
    })
}

/// What to say about a certificate for something of this kind that has no mark.
pub(crate) fn without_mark(certificate: &CertificateDer, kind: Kind, dir: Option<&Path>) -> String {
    match Validity::of(certificate) {
        // Nothing has to be done.
        Ok(validity) if kind == Kind::Agent => format!(
            "this certificate does not say whose it is, like those of netanvil-rs 0.1.36 and \
             before. Leaders accept it for an agent, with a warning, until {}",
            utc(validity.until)
        ),
        Ok(_) => format!(
            "this certificate does not say that it is of kind {kind}, so nobody accepts it. For \
             one that does: {}",
            how_to_request(kind, dir)
        ),
        Err(damaged) => damaged,
    }
}

/// What to say about a server that somebody has reached by an address which is not
/// in its certificate.
fn not_at(name: &str, certificate: &CertificateDer, kind: Kind) -> String {
    let own = parse(certificate).and_then(|c| addresses(&c));
    let mut all = own.unwrap_or_default();
    let is_for = match all.is_empty() {
        true => "is not".into(),
        false => format!("is for {}, and not", crate::list(&all)),
    };
    all.extend(name.parse());
    let remedy = match check_addresses(kind, &all) {
        Ok(()) => format!(
            ", or get one that has this address as well, on its machine: netanvil-cli certs \
             request {} --as {kind}",
            all.iter()
                .map(Address::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        ),
        // There is none, for example for 0.0.0.0.
        Err(_) => String::new(),
    };
    format!(
        "its certificate {is_for} for {name}. Reach it by an address in its certificate{remedy}"
    )
}

/// With the key of an agent, nobody can pose as something else at the same address.
pub(crate) fn check_kind(mark: &Mark, kind: Kind) -> Result<(), String> {
    if mark.kind == kind {
        return Ok(());
    }
    Err(format!(
        "this certificate is of kind {} ({}), but has to be one of kind {kind}",
        mark.kind, mark.name
    ))
}

/// When a certificate is valid.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Validity {
    from: SystemTime,
    until: SystemTime,
}

impl Validity {
    pub(crate) fn of(certificate: &CertificateDer) -> Result<Self, String> {
        let certificate = parse(certificate)?;
        Ok(Self {
            from: point_in_time(certificate.validity().not_before)?,
            until: point_in_time(certificate.validity().not_after)?,
        })
    }

    /// Say what is wrong. The `remedy` is for one that has ended.
    pub(crate) fn check(&self, what: &str, now: SystemTime, remedy: &str) -> Result<(), String> {
        let advice = match now {
            now if now < self.from => "check the clock of this machine",
            now if now >= self.until => remedy,
            _ => return Ok(()),
        };
        Err(format!(
            "{what} is valid from {} until {}, but here it is {}: {advice}",
            utc(self.from),
            utc(self.until),
            utc(now)
        ))
    }

    /// The same for the other side of a connection.
    fn verify(&self, time: UnixTime) -> Result<(), CertificateError> {
        let [not_before, not_after] = [self.from, self.until].map(|limit| {
            let since = limit.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
            UnixTime::since_unix_epoch(since)
        });
        if time < not_before {
            return Err(CertificateError::NotValidYetContext { time, not_before });
        }
        if time >= not_after {
            return Err(CertificateError::ExpiredContext { time, not_after });
        }
        Ok(())
    }
}

fn provider() -> Arc<CryptoProvider> {
    #[allow(
        deprecated,
        reason = "it lacks a way to exchange keys that is not needed among our own programs"
    )]
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The CAs that somebody trusts. Each has a `webpki` of its own, as that does not
/// say which one has vouched for a certificate.
struct Trusted<V: ?Sized>(Vec<(Validity, Arc<V>)>);

impl<V: ?Sized> Trusted<V> {
    fn new<E: fmt::Display>(
        cas: &[TrustedCa],
        verifier: impl Fn(Arc<RootCertStore>) -> Result<Arc<V>, E>,
    ) -> Result<Self, String> {
        let each = cas.iter().map(|ca| {
            let mut roots = RootCertStore::empty();
            roots
                .add(ca.der.clone())
                .map_err(|e| format!("this CA cannot be used: {e}"))?;
            let verifier = verifier(Arc::new(roots));
            let verifier = verifier.map_err(|e| format!("this CA cannot be used: {e}"))?;
            Ok((ca.validity, verifier))
        });
        each.collect::<Result<_, String>>().map(Self)
    }

    /// One of them, for what does not depend on the CA.
    fn any(&self) -> &V {
        &self.0.first().expect("there is no file without a CA").1
    }

    /// Whether one of the CAs vouches for a certificate, and is still allowed to:
    /// `webpki` does not look at the dates of a CA.
    fn verify<T>(
        &self,
        now: UnixTime,
        verify: impl Fn(&V) -> Result<T, rustls::Error>,
    ) -> Result<T, rustls::Error> {
        let unknown = rustls::Error::from(CertificateError::UnknownIssuer);
        let mut refused = unknown.clone();
        for (ca, verifier) in &self.0 {
            let verified = verify(verifier).and_then(|verified| {
                ca.verify(now)?;
                Ok(verified)
            });
            match verified {
                Err(e) if e == unknown => {}
                Err(e) => refused = e,
                verified => return verified,
            }
        }
        Err(refused)
    }
}

/// Lets clients in that have a certificate of a trusted CA.
struct Clients {
    trusted: Trusted<dyn ClientCertVerifier>,
    names: Vec<DistinguishedName>,
}

impl Clients {
    fn new(cas: &[TrustedCa], provider: &Arc<CryptoProvider>) -> Result<Self, String> {
        let trusted: Trusted<dyn ClientCertVerifier> = Trusted::new(cas, |roots| {
            WebPkiClientVerifier::builder_with_provider(roots, provider.clone()).build()
        })?;
        let verifiers = trusted.0.iter().map(|(_, verifier)| verifier);
        let names = verifiers.flat_map(|verifier| verifier.root_hint_subjects().to_vec());
        Ok(Self {
            names: names.collect(),
            trusted,
        })
    }
}

impl fmt::Debug for Clients {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Clients").finish_non_exhaustive()
    }
}

impl ClientCertVerifier for Clients {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &self.names
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.trusted.verify(now, |ca| {
            ca.verify_client_cert(end_entity, intermediates, now)
        })
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.trusted
            .any()
            .verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.trusted
            .any()
            .verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.trusted.any().supported_verify_schemes()
    }
}

/// Talks to servers of one kind that have a certificate of a trusted CA for their
/// address.
struct Servers {
    kind: Kind,
    trusted: Trusted<WebPkiServerVerifier>,
    /// Agents that do not say what they are, for one warning about each.
    unmarked: Mutex<HashSet<String>>,
}

impl Servers {
    fn new(kind: Kind, cas: &[TrustedCa], provider: &Arc<CryptoProvider>) -> Result<Self, String> {
        Ok(Self {
            kind,
            trusted: Trusted::new(cas, |roots| {
                WebPkiServerVerifier::builder_with_provider(roots, provider.clone()).build()
            })?,
            unmarked: Mutex::default(),
        })
    }

    fn check_mark(&self, certificate: &CertificateDer, name: &str) -> Result<(), String> {
        let Some(mark) = mark_of_server(certificate, self.kind, None)? else {
            if self.unmarked.lock().unwrap().insert(name.into()) {
                tracing::warn!(
                    "the certificate of {name} only says that it is for this address, and not \
                     that it is for an agent. One from 'netanvil-cli certs' says both"
                );
            }
            return Ok(());
        };
        check_kind(&mark, self.kind)
    }
}

impl fmt::Debug for Servers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Servers").finish_non_exhaustive()
    }
}

/// For what `rustls` has no error, or none that helps.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct WrongServer(String);

impl From<WrongServer> for rustls::Error {
    fn from(why: WrongServer) -> Self {
        OtherError(Arc::new(why)).into()
    }
}

impl ServerCertVerifier for Servers {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let name = server_name.to_str();
        let verified = self.trusted.verify(now, |ca| {
            ca.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        });
        let verified = verified.map_err(|e| match e {
            rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            ) => WrongServer(not_at(&name, end_entity, self.kind)).into(),
            rustls::Error::InvalidCertificate(
                CertificateError::InvalidPurpose | CertificateError::InvalidPurposeContext { .. },
            ) => WrongServer(not_a_server(end_entity, self.kind)).into(),
            e => e,
        })?;
        self.check_mark(end_entity, &name).map_err(WrongServer)?;
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.trusted
            .any()
            .verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.trusted
            .any()
            .verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.trusted.any().supported_verify_schemes()
    }
}
