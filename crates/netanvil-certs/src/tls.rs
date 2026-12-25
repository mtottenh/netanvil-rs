//! Connections on which both sides prove who they are.

use std::collections::HashSet;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use netanvil_serve::{timestamp, Kind, Mark, RevocationList, Serial, Usage};
use rcgen::CertificateParams;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{
    CertificateDer, CertificateRevocationListDer, PrivateKeyDer, ServerName, UnixTime,
};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::WebPkiClientVerifier;
use rustls::sign::CertifiedKey;
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, OtherError, RootCertStore,
    SignatureScheme,
};
use x509_parser::prelude::{FromDer, X509Certificate};

use crate::certificate::{
    addresses, check_addresses, how_to_renew, how_to_request, point_in_time, utc,
};
use crate::files::{self, Rule};
use crate::keys::{has_passphrase, to_pem};
use crate::{Address, Details, Error, Fingerprint, List, Scope};

/// The name of the file with the lists of revoked certificates.
pub(crate) const LISTS: &str = "crl.pem";

/// Whoever changes something in a directory locks this name in it.
pub(crate) const LOCK: &str = "certs";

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
    /// Where the lists of revoked certificates are: beside the CAs that have signed
    /// them.
    pub fn lists(&self) -> PathBuf {
        files::above(&self.trusted).join(LISTS)
    }

    /// The directory of these files if they have the names that they have in a
    /// [`Dir`](crate::Dir). Otherwise no command replaces them.
    pub(crate) fn dir(&self, kind: Kind) -> Option<&Path> {
        let dir = files::above(&self.key);
        let names = [self.key.clone(), self.certificate.clone()];
        let usual = ["key", "crt"].map(|ending| dir.join(format!("{kind}.{ending}")));
        (names == usual).then_some(dir)
    }

    pub(crate) fn read_trust(&self) -> Result<TrustContent, Error> {
        files::check_dir(files::above(&self.trusted))?;
        let lists = self.lists();
        Ok(TrustContent {
            cas: files::read(&self.trusted, Rule::Trusted)?,
            lists: match files::exists(&lists)? {
                true => Some(files::read(&lists, Rule::Trusted)?),
                false => None,
            },
        })
    }

    pub(crate) fn read_own(&self) -> Result<OwnContent, Error> {
        for path in [&self.certificate, &self.key] {
            files::check_dir(files::above(path))?;
        }
        Ok(OwnContent {
            certificate: files::read(&self.certificate, Rule::Trusted)?,
            key: files::read(&self.key, Rule::Secret)?,
        })
    }

    /// Whom to believe, if this is in the files. The paths are for errors.
    pub(crate) fn trust(&self, content: &TrustContent) -> Result<Trust, Error> {
        let cas = certificates(&content.cas)
            .and_then(|all| {
                all.into_iter()
                    .map(TrustedCa::read)
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(Error::file(&self.trusted))?;
        let lists = match &content.lists {
            Some(pem) => List::all(pem),
            None => Ok(Vec::new()),
        };
        lists
            .and_then(|lists| Trust::new(cas, lists))
            .map_err(Error::file(&self.lists()))
    }

    /// Whether anybody could be believed now.
    pub(crate) fn check_cas(&self, trust: &Trust, now: SystemTime) -> Result<(), Error> {
        // Others may be there for later, or still.
        let checked = trust.cas.iter().map(|ca| {
            let remedy = "give it another life where it is (netanvil-cli certs renew ca), and \
                          install its new ca.crt here";
            ca.validity.check("the CA", now, remedy)
        });
        checked
            .reduce(|one, other| one.or(other))
            .unwrap_or(Ok(()))
            .map_err(Error::file(&self.trusted))
    }

    /// Who somebody of this kind is, if this is in the files. The paths are for errors,
    /// and so is `dir`, where a command can replace the certificate.
    pub(crate) fn own(
        &self,
        content: &OwnContent,
        kind: Kind,
        dir: Option<&Path>,
        now: SystemTime,
    ) -> Result<Own, Error> {
        let certificate = Error::file(&self.certificate);
        let chain = certificates(&content.certificate).map_err(&certificate)?;
        let validity = check_own(&chain[0], kind, dir, now).map_err(&certificate)?;
        let mark = Mark::read(&chain[0]).map_err(&certificate)?;
        let serial = Serial::read(&chain[0]).map_err(&certificate)?;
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
        Ok(Own {
            certificate: Arc::new(certificate),
            mark,
            validity,
            serial,
        })
    }
}

/// What is in the files that say whom to believe.
#[derive(PartialEq, Eq)]
pub(crate) struct TrustContent {
    pub cas: Vec<u8>,
    pub lists: Option<Vec<u8>>,
}

/// What is in the other [`Files`]. It has no `Debug`, because of the key.
#[derive(PartialEq, Eq)]
pub(crate) struct OwnContent {
    pub certificate: Vec<u8>,
    pub key: Vec<u8>,
}

/// Who one side of a connection is.
#[derive(Clone)]
pub(crate) struct Own {
    /// The certificate, with the key.
    pub certificate: Arc<CertifiedKey>,
    /// Only an agent can be there without one.
    pub mark: Option<Mark>,
    pub validity: Validity,
    pub serial: Serial,
}

/// Whom one side of a connection believes.
#[derive(Clone, Default)]
pub(crate) struct Trust {
    /// None of them means nobody.
    pub cas: Vec<TrustedCa>,
    /// The lists of those between one of these and a certificate. Nobody can say in
    /// advance whether they are genuine: that shows in a connection.
    pub others: Vec<List>,
}

impl Trust {
    pub fn new(mut cas: Vec<TrustedCa>, lists: Vec<List>) -> Result<Self, String> {
        let mut others = Vec::new();
        for list in lists {
            let (mut is_named, mut is_genuine) = (false, false);
            for ca in &mut cas {
                is_named |= list.names(&parse(&ca.der)?);
                is_genuine |= ca.take(&list)?;
            }
            match (is_named, is_genuine) {
                (true, false) => {
                    return Err(
                        "there is a list of revoked certificates in it that a CA with the \
                                same name has signed, but with another key"
                            .into(),
                    )
                }
                (true, true) => {}
                (false, _) => others.push(list),
            }
        }
        Ok(Self {
            cas,
            others: List::newest(others),
        })
    }

    /// All lists, each of them once.
    pub fn lists(&self) -> impl Iterator<Item = &List> {
        let of_cas = self.cas.iter().enumerate().filter_map(|(n, ca)| {
            let list = ca.list.as_ref()?;
            // One CA can be there with two certificates.
            let is_first = self.cas[..n]
                .iter()
                .all(|ca| ca.list.as_ref() != Some(list));
            is_first.then_some(list)
        });
        of_cas.chain(&self.others)
    }

    /// Go by this list if it is newer than the present one. Returns whether one of these
    /// CAs has signed it.
    pub fn take(&mut self, list: &List) -> Result<bool, String> {
        let mut is_genuine = false;
        for ca in &mut self.cas {
            is_genuine |= ca.take(list)?;
        }
        Ok(is_genuine)
    }

    /// The newest list of each of these CAs, for others to compare.
    pub fn newest_lists(&self) -> Vec<RevocationList> {
        let mut newest = Vec::new();
        for ca in &self.cas {
            let list = ca.list.as_ref();
            let one = RevocationList {
                ca: ca.name.clone(),
                number: list.map(|list| list.number().to_string()),
                issued: list.map(|list| timestamp(list.issued())),
            };
            // One CA can be there with two certificates.
            if !newest.contains(&one) {
                newest.push(one);
            }
        }
        newest
    }

    /// These lists in PEM form. Without those between a CA and a certificate: nobody else
    /// could say whether they are genuine.
    pub fn lists_of_cas(&self) -> String {
        let of_a_ca = |list: &&List| !self.others.contains(list);
        List::to_pem(self.lists().filter(of_a_ca))
    }

    /// The same for one that somebody has brought, where anything else is a mistake.
    pub fn take_new(&mut self, list: &List) -> Result<(), String> {
        let mut is_genuine = false;
        for ca in &mut self.cas {
            if !ca.take(list)? {
                continue;
            }
            is_genuine = true;
            if let Some(present) = ca.list.as_ref().filter(|p| p.is_newer_than(list)) {
                return Err(format!(
                    "this list of revoked certificates has the number {}, but this machine has a \
                     newer one with the number {}",
                    list.number(),
                    present.number()
                ));
            }
        }
        match is_genuine {
            true => Ok(()),
            false => Err("no CA that this machine trusts has signed this list".into()),
        }
    }

    /// Go on with the lists of before where these are older or missing. Returns the CAs
    /// for which that is so: whoever starts with these files does not know what was
    /// revoked since.
    pub fn keep(&mut self, before: &Self) -> Result<Vec<Fingerprint>, String> {
        let mut kept = Vec::new();
        for ca in &mut self.cas {
            let lists = before.cas.iter().filter_map(|ca| ca.list.as_ref());
            for list in lists {
                let is_same = ca.list.as_ref() == Some(list);
                if !is_same && ca.take(list)? && ca.list.as_ref() == Some(list) {
                    kept.push(ca.fingerprint());
                }
            }
        }
        Ok(kept)
    }

    /// Whether one of these CAs has revoked this certificate.
    pub fn has_revoked(&self, serial: &Serial) -> bool {
        self.lists().any(|list| list.has(serial))
    }
}

/// A CA that somebody trusts.
#[derive(Clone)]
pub struct TrustedCa {
    pub(crate) der: CertificateDer<'static>,
    /// It keeps that if it is renewed, and all that it signs has it.
    name: String,
    pub(crate) validity: Validity,
    pub(crate) list: Option<List>,
}

impl TrustedCa {
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(&self.der)
    }

    /// When its certificate ends, and with it all that it has signed.
    pub fn until(&self) -> SystemTime {
        self.validity.until
    }

    /// Whether it can only vouch for servers on this machine.
    pub(crate) fn is_for_this_machine(&self) -> bool {
        // Whatever cannot be read does not say so.
        let params = CertificateParams::from_ca_cert_der(&self.der);
        params.is_ok_and(|params| params.name_constraints == Scope::ThisMachine.limits())
    }

    /// The newest list that it has signed. Without one, nobody knows whether it has
    /// revoked anything.
    pub fn list(&self) -> Option<&List> {
        self.list.as_ref()
    }

    pub(crate) fn pem(&self) -> String {
        to_pem("CERTIFICATE", &self.der)
    }

    /// With the key of anything else, its owner could sign for others.
    pub(crate) fn read(der: CertificateDer<'static>) -> Result<Self, String> {
        if !is_ca(&der)? {
            return Err("there is a certificate in it that is not that of a CA".into());
        }
        let validity = Validity::of(&der)?;
        Ok(Self {
            name: parse(&der)?.subject().to_string(),
            der,
            validity,
            list: None,
        })
    }

    /// Go by this list if it is newer than the present one. Returns whether this CA has
    /// signed it.
    pub(crate) fn take(&mut self, list: &List) -> Result<bool, String> {
        if !list.is_signed_by(&parse(&self.der)?)? {
            return Ok(false);
        }
        if self.list.as_ref().is_none_or(|old| list.is_newer_than(old)) {
            self.list = Some(list.clone());
        }
        Ok(true)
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

/// Whether everybody who trusts the same believes a certificate: that of a client, or
/// of a server at each of its addresses. In the `chain`, those between it and the CA
/// come after it, if there are any.
pub(crate) fn believe(
    trust: &Trust,
    chain: &[CertificateDer],
    details: &Details,
    now: SystemTime,
) -> Result<(), String> {
    let kind = details.mark.kind;
    // Without an address, there would be nothing to ask for.
    check_addresses(kind, &details.addresses)?;
    let (certificate, others) = chain.split_first().ok_or("there is no certificate")?;
    let now = unix_time(now)?;
    let verified = match kind.usage() {
        Usage::Client => {
            let clients = Clients::new(trust)?;
            clients
                .verify_client_cert(certificate, others, now)
                .map(drop)
        }
        Usage::Server => {
            let servers = Servers::new(kind, trust)?;
            details.addresses.iter().try_for_each(|address| {
                let name = address.as_server_name();
                let verified = servers.verify_server_cert(certificate, others, &name, &[], now);
                verified.map(drop)
            })
        }
    };
    verified.map_err(|e| match e {
        e if is_about_the_ca(&e) => {
            "another CA has signed it, or the one between them is missing in the file".into()
        }
        rustls::Error::InvalidCertificate(CertificateError::Revoked) => {
            "it has been revoked".into()
        }
        e => e.to_string(),
    })
}

/// Whether none of these CAs has signed a certificate for somebody of this kind,
/// whatever else may be wrong with it.
pub(crate) fn is_of_another_ca(trust: &Trust, chain: &[CertificateDer], kind: Kind) -> bool {
    let is_unknown = || -> Result<bool, String> {
        let (certificate, others) = chain.split_first().ok_or("there is no certificate")?;
        // It may have ended, which would be said first.
        let then = unix_time(Validity::of(certificate)?.from)?;
        let verified = match kind.usage() {
            Usage::Client => Clients::new(trust)?
                .verify_client_cert(certificate, others, then)
                .map(drop),
            Usage::Server => {
                let servers = Servers::new(kind, trust)?.trusted;
                // The address comes after the CA.
                let nowhere = ServerName::from(IpAddr::from([0, 0, 0, 0]));
                let verified = servers.verify(then, |ca| {
                    ca.verify_server_cert(certificate, others, &nowhere, &[], then)
                });
                verified.map(drop)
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

/// The time as `rustls` counts it.
pub(crate) fn unix_time(time: SystemTime) -> Result<UnixTime, String> {
    let since = time.duration_since(UNIX_EPOCH);
    since
        .map(UnixTime::since_unix_epoch)
        .map_err(|_| "the clock of this machine is wrong".into())
}

/// All certificates in a text, which are at least one.
pub(crate) fn certificates(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let all = certificates_in(pem)?;
    match all.is_empty() {
        true => Err("there is no certificate in it".into()),
        false => Ok(all),
    }
}

/// The same if there may be none.
pub(crate) fn certificates_in(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let all: Result<_, _> = CertificateDer::pem_slice_iter(pem).collect();
    all.map_err(|e| format!("a certificate is damaged: {e}"))
}

/// Whether the other side accepts the own certificate, and how long it does.
fn check_own(
    certificate: &CertificateDer,
    kind: Kind,
    dir: Option<&Path>,
    now: SystemTime,
) -> Result<Validity, String> {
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
    Ok(validity)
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
    pub from: SystemTime,
    pub until: SystemTime,
}

impl Validity {
    pub fn of(certificate: &CertificateDer) -> Result<Self, String> {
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

pub(crate) fn provider() -> Arc<CryptoProvider> {
    #[allow(
        deprecated,
        reason = "it lacks a way to exchange keys that is not needed among our own programs"
    )]
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The CAs that somebody trusts. Each has a `webpki` of its own, as that does not
/// say which one has vouched for a certificate.
struct Trusted<V: ?Sized>(Vec<(Validity, Arc<V>)>);

// `derive` would want `V` to be `Clone`.
impl<V: ?Sized> Clone for Trusted<V> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

/// What a `webpki` for one CA needs.
struct ForOneCa {
    roots: Arc<RootCertStore>,
    lists: Vec<CertificateRevocationListDer<'static>>,
    /// Whether the CA has a list. Then every certificate has to be in the scope of one.
    has_list: bool,
}

impl<V: ?Sized> Trusted<V> {
    fn new<E: fmt::Display>(
        trust: &Trust,
        verifier: impl Fn(ForOneCa) -> Result<Arc<V>, E>,
    ) -> Result<Self, String> {
        let each = trust.cas.iter().map(|ca| {
            let mut roots = RootCertStore::empty();
            roots
                .add(ca.der.clone())
                .map_err(|e| format!("this CA cannot be used: {e}"))?;
            let lists = ca.list.iter().chain(&trust.others);
            let verifier = verifier(ForOneCa {
                roots: Arc::new(roots),
                lists: lists.map(|list| list.der().clone()).collect(),
                has_list: ca.list.is_some(),
            });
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
    /// `webpki` does not look at the dates of a CA. Also returns these dates.
    fn verify<T>(
        &self,
        now: UnixTime,
        verify: impl Fn(&V) -> Result<T, rustls::Error>,
    ) -> Result<(T, Validity), rustls::Error> {
        let unknown = rustls::Error::from(CertificateError::UnknownIssuer);
        let mut refused = unknown.clone();
        for (ca, verifier) in &self.0 {
            let verified = verify(verifier).and_then(|verified| {
                ca.verify(now)?;
                Ok((verified, *ca))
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
pub(crate) struct Clients {
    trusted: Trusted<dyn ClientCertVerifier>,
    names: Vec<DistinguishedName>,
}

impl Clients {
    pub fn new(trust: &Trust) -> Result<Self, String> {
        let provider = provider();
        let trusted: Trusted<dyn ClientCertVerifier> = Trusted::new(trust, |ca| {
            let clients = WebPkiClientVerifier::builder_with_provider(ca.roots, provider.clone())
                .with_crls(ca.lists);
            match ca.has_list {
                true => clients.build(),
                false => clients.allow_unknown_revocation_status().build(),
            }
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
        let verified = self.trusted.verify(now, |ca| {
            ca.verify_client_cert(end_entity, intermediates, now)
        });
        verified.map(|(verified, _)| verified)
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
pub(crate) struct Servers {
    pub kind: Kind,
    trusted: Trusted<WebPkiServerVerifier>,
    /// Agents that do not say what they are, for one warning about each.
    unmarked: Arc<Mutex<HashSet<String>>>,
    accepted: Mutex<Unchanged>,
}

/// A time in which no certificate begins or ends, so far as somebody has looked at
/// them.
#[derive(Debug, Clone, Copy, Default)]
struct Unchanged {
    from: Option<SystemTime>,
    until: Option<SystemTime>,
}

impl Unchanged {
    fn note(&mut self, date: SystemTime, now: SystemTime) {
        match date <= now {
            true => self.from = self.from.max(Some(date)),
            false => self.until = Some(self.until.map_or(date, |until| until.min(date))),
        }
    }

    fn has(&self, now: SystemTime) -> bool {
        self.from.is_none_or(|from| from <= now) && self.until.is_none_or(|until| now < until)
    }
}

impl Servers {
    pub fn new(kind: Kind, trust: &Trust) -> Result<Self, String> {
        let provider = provider();
        Ok(Self {
            kind,
            trusted: Trusted::new(trust, |ca| {
                let servers =
                    WebPkiServerVerifier::builder_with_provider(ca.roots, provider.clone())
                        .with_crls(ca.lists);
                match ca.has_list {
                    true => servers.build(),
                    false => servers.allow_unknown_revocation_status().build(),
                }
            })?,
            unmarked: Arc::default(),
            accepted: Mutex::default(),
        })
    }

    /// The same without what it has seen so far.
    pub fn afresh(&self) -> Self {
        Self {
            kind: self.kind,
            trusted: self.trusted.clone(),
            unmarked: self.unmarked.clone(),
            accepted: Mutex::default(),
        }
    }

    /// Whether each server that it has accepted would still be accepted now.
    pub fn still_accepts_all(&self, now: SystemTime) -> bool {
        self.accepted.lock().unwrap().has(now)
    }

    /// Remember the dates of what was accepted.
    fn accept<'a>(
        &self,
        certificates: impl Iterator<Item = &'a CertificateDer<'a>>,
        ca: Validity,
        now: UnixTime,
    ) {
        let now = UNIX_EPOCH + Duration::from_secs(now.as_secs());
        // One that nobody can read was of no use to anybody.
        let all = certificates.filter_map(|certificate| Validity::of(certificate).ok());
        let mut accepted = self.accepted.lock().unwrap();
        for one in all.chain([ca]) {
            accepted.note(one.from, now);
            accepted.note(one.until, now);
        }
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
        });
        let (verified, ca) = verified?;
        self.check_mark(end_entity, &name).map_err(WrongServer)?;
        self.accept([end_entity].into_iter().chain(intermediates), ca, now);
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
