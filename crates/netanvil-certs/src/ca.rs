//! A certificate authority and what it signs.

use std::collections::HashSet;
use std::net::Ipv6Addr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use netanvil_serve::{Kind, Mark, Usage};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateRevocationListParams, CidrSubnet,
    DistinguishedName, DnType, DnValue, ExtendedKeyUsagePurpose, GeneralSubtree, IsCa,
    KeyUsagePurpose, NameConstraints, SanType, SerialNumber,
};
use rustls::client::danger::ServerCertVerifier;
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::RootCertStore;
use time::OffsetDateTime;
use x509_parser::der_parser::oid;
use x509_parser::prelude::{AlgorithmIdentifier, FromDer, X509Certificate, X509Error};

use crate::certificate::{check_addresses, utc, Details, Draft};
use crate::keys::{one, random, to_pem, PrivateKey, PublicKey};
use crate::{Address, Error, Lifetime, Login, UserCa};

/// Certificates are valid from a little earlier on, for machines whose clock is
/// slow.
const EARLIER: Duration = Duration::from_secs(5 * 60);

/// By when there should be a new list of revoked certificates.
const LIST_LIFETIME: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// Which servers a CA can vouch for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Those on this machine only: `localhost` and names below it,
    /// `127.0.0.0/8` and `::1`. The certificate of the CA says so, and whoever
    /// trusts the CA goes by that.
    ThisMachine,
    /// Those on all machines.
    Cluster,
}

impl Scope {
    fn limits(self) -> Option<NameConstraints> {
        match self {
            Self::Cluster => None,
            Self::ThisMachine => Some(NameConstraints {
                permitted_subtrees: vec![
                    GeneralSubtree::DnsName("localhost".into()),
                    GeneralSubtree::IpAddress(CidrSubnet::from_v4_prefix([127, 0, 0, 0], 8)),
                    GeneralSubtree::IpAddress(CidrSubnet::from_v6_prefix(
                        Ipv6Addr::LOCALHOST.octets(),
                        128,
                    )),
                ],
                excluded_subtrees: Vec::new(),
            }),
        }
    }
}

/// A CA with its key. Whoever has this key controls every machine that trusts
/// the CA.
pub struct Ca {
    certificate: CertificateDer<'static>,
    /// The same CA in the form in which `rcgen` needs it for signing.
    issuer: rcgen::Certificate,
    key: PrivateKey,
}

impl Ca {
    /// Make a new one.
    pub fn new(scope: Scope, now: SystemTime) -> Result<Self, Error> {
        let what = match scope {
            Scope::ThisMachine => "netanvil try-out CA",
            Scope::Cluster => "netanvil CA",
        };
        let until = now + Lifetime::CA.as_duration();
        Self::self_signed(what, scope.limits(), now, until)
    }

    pub(crate) fn self_signed(
        what: &str,
        limits: Option<NameConstraints>,
        now: SystemTime,
        until: SystemTime,
    ) -> Result<Self, Error> {
        // Lists of revoked certificates are found by the name of their CA.
        let id = u32::from_be_bytes(random()?);
        let mut params = params(&format!("{what} {id:08x}"), now, until)?;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        params.name_constraints = limits;
        let key = PrivateKey::new()?;
        let issuer = params.self_signed(&key.0).map_err(cannot_sign)?;
        Ok(Self {
            certificate: issuer.der().clone(),
            issuer,
            key,
        })
    }

    /// From its certificate and key, both in PEM form.
    pub(crate) fn from_pem(certificate: &[u8], key: &[u8]) -> Result<Self, String> {
        let certificate: CertificateDer = one(certificate, "certificate")?;
        let key = PrivateKey::from_pem(key)?;
        check_ca(&certificate, &key)?;
        let issuer = CertificateParams::from_ca_cert_der(&certificate)
            .and_then(|params| params.self_signed(&key.0))
            .map_err(|e| format!("the CA cannot be used here: {e}"))?;
        Ok(Self {
            certificate,
            issuer,
            key,
        })
    }

    pub(crate) fn certificate(&self) -> &CertificateDer<'static> {
        &self.certificate
    }

    pub(crate) fn certificate_pem(&self) -> String {
        to_pem("CERTIFICATE", &self.certificate)
    }

    pub(crate) fn key_pem(&self) -> String {
        self.key.pem()
    }

    /// Whether it can only vouch for servers on this machine.
    pub fn is_for_this_machine(&self) -> bool {
        self.issuer.params().name_constraints == Scope::ThisMachine.limits()
    }

    /// Whether it is a [`UserCa`].
    pub(crate) fn is_for_users(&self) -> bool {
        let name = &self.issuer.params().distinguished_name;
        let name = name.get(&DnType::CommonName);
        matches!(name, Some(DnValue::Utf8String(name)) if name.starts_with(UserCa::NAME))
    }

    /// When its certificate ends, and with it all that it has signed.
    pub fn until(&self) -> SystemTime {
        self.issuer.params().not_after.into()
    }

    /// Sign a certificate for whoever has this key. Without a lifetime it is
    /// valid for as long as possible.
    pub fn sign(
        &self,
        mark: Mark,
        addresses: &[Address],
        key: &PublicKey,
        lifetime: Option<Lifetime>,
        now: SystemTime,
    ) -> Result<Draft, Error> {
        check_addresses(mark.kind, addresses)?;
        let elsewhere = addresses.iter().find(|a| !a.is_this_machine());
        if let Some(elsewhere) = elsewhere.filter(|_| self.is_for_this_machine()) {
            return Err(Error::Refused(format!(
                "{elsewhere} can be another machine, and this CA is only for servers on this one. \
                 Make a CA for a cluster in another directory: \
                 netanvil-cli certs init --cluster --certs DIR"
            )));
        }
        let lifetime = Lifetime::of(mark.kind, lifetime)?;
        let wanted = Wanted {
            mark,
            login: None,
            addresses,
            key,
            until: now + lifetime.as_duration(),
        };
        self.issue(wanted, now)
    }

    /// Sign a certificate that has been checked: whether this CA is there for
    /// such an owner, and how long it can be valid.
    pub(crate) fn issue(&self, wanted: Wanted, now: SystemTime) -> Result<Draft, Error> {
        let Wanted {
            mark,
            login,
            addresses,
            key,
            until,
        } = wanted;
        // `webpki` does not look at the dates of a CA that it trusts.
        let from: SystemTime = self.issuer.params().not_before.into();
        if now < from || self.until() <= now {
            return Err(Error::Refused(format!(
                "the CA is valid from {} until {}, but here it is {}",
                utc(from),
                utc(self.until()),
                utc(now)
            )));
        }
        // It would be of no use afterwards.
        let until = self.until().min(until);

        // The form is always the same. Some programs take a common name for a
        // host name if it looks like one, which this never does.
        let name = format!("netanvil {} {}", mark.kind, mark.name);
        let mut params = params(&name, now, until)?;
        let uris = [Some(mark.to_string()), login.as_ref().map(Login::to_string)];
        for uri in uris.into_iter().flatten() {
            let uri = uri.try_into().map_err(cannot_sign)?;
            params.subject_alt_names.push(SanType::URI(uri));
        }
        let addresses_in_it = addresses.iter().map(Address::san);
        params.subject_alt_names.extend(addresses_in_it);
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![match mark.kind.usage() {
            Usage::Server => ExtendedKeyUsagePurpose::ServerAuth,
            Usage::Client => ExtendedKeyUsagePurpose::ClientAuth,
        }];
        params.use_authority_key_identifier_extension = true;
        let certificate = params
            .signed_by(key, &self.issuer, &self.key.0)
            .map_err(cannot_sign)?;

        let details = Details::read(certificate.der())?;
        let says = (&details.mark, &details.login, &details.addresses[..]);
        if says != (&mark, &login, addresses) {
            return Err(Error::Refused("the certificate says something else".into()));
        }
        self.verify(certificate.der(), &details, now)?;
        Ok(Draft {
            pem: certificate.pem(),
            details,
        })
    }

    /// Whether those who trust this CA accept a certificate, as they will do it.
    fn verify(
        &self,
        certificate: &CertificateDer,
        details: &Details,
        now: SystemTime,
    ) -> Result<(), String> {
        let refused = |e: rustls::Error| format!("the CA cannot sign this certificate: {e}");
        let now = now
            .duration_since(UNIX_EPOCH)
            .map(UnixTime::since_unix_epoch)
            .map_err(|_| "the clock of this machine is wrong")?;
        let mut roots = RootCertStore::empty();
        roots.add(self.certificate.clone()).map_err(refused)?;
        let roots = Arc::new(roots);
        #[allow(
            deprecated,
            reason = "it lacks a way to exchange keys, which is not done here"
        )]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        match details.mark.kind.usage() {
            Usage::Server => {
                let verifier = WebPkiServerVerifier::builder_with_provider(roots, provider)
                    .build()
                    .map_err(|e| e.to_string())?;
                for address in &details.addresses {
                    let name = address.as_server_name();
                    verifier
                        .verify_server_cert(certificate, &[], &name, &[], now)
                        .map_err(refused)?;
                }
            }
            Usage::Client => {
                WebPkiClientVerifier::builder_with_provider(roots, provider)
                    .build()
                    .map_err(|e| e.to_string())?
                    .verify_client_cert(certificate, &[], now)
                    .map_err(refused)?;
            }
        }
        Ok(())
    }

    /// The first list of revoked certificates, in PEM form. It is empty.
    pub(crate) fn empty_list(&self, now: SystemTime) -> Result<String, Error> {
        let list = CertificateRevocationListParams {
            this_update: date(now - EARLIER),
            next_update: date(now + LIST_LIFETIME),
            crl_number: SerialNumber::from(1),
            issuing_distribution_point: None,
            revoked_certs: Vec::new(),
            // The CA may have had another way to number its key.
            key_identifier_method: self.issuer.params().key_identifier_method.clone(),
        };
        let list = list
            .signed_by(&self.issuer, &self.key.0)
            .map_err(cannot_sign)?;
        Ok(to_pem("X509 CRL", list.der()))
    }

    /// Whether what it signs is accepted. That of somebody else may have a name
    /// that is written in another way.
    pub(crate) fn try_out(&self, now: SystemTime) -> Result<(), Error> {
        // It has the least power, and nobody gets it.
        let mark = Mark {
            kind: Kind::Metrics,
            name: "trial".parse()?,
        };
        let key = PrivateKey::new()?.public()?;
        self.sign(mark, &[], &key, Some("1m".parse()?), now)?;
        Ok(())
    }
}

/// What a certificate has to say.
pub(crate) struct Wanted<'a> {
    pub mark: Mark,
    /// Only if it is for somebody who has logged in.
    pub login: Option<Login>,
    pub addresses: &'a [Address],
    pub key: &'a PublicKey,
    pub until: SystemTime,
}

/// Whether this is a CA, and one that `rcgen` can sign for.
fn check_ca(certificate: &CertificateDer, key: &PrivateKey) -> Result<(), String> {
    let damaged = || "the certificate of the CA is damaged".to_string();
    let (_, ca) = X509Certificate::from_der(certificate).map_err(|_| damaged())?;
    let is_ca = ca.basic_constraints().map_err(|_| damaged())?;
    let is_ca = is_ca.is_some_and(|constraints| constraints.value.ca);
    let usage = ca.key_usage().map_err(|_| damaged())?;
    // Without this part, everything is allowed.
    let may_sign = usage.is_none_or(|u| u.value.key_cert_sign() && u.value.crl_sign());
    if !is_ca || !may_sign {
        return Err("this is not a CA that may sign certificates and lists of revoked ones".into());
    }
    if ca.public_key().raw != key.0.public_key_der() {
        return Err("the certificate and the key of the CA do not belong together".into());
    }
    // With a new key, a CA can keep its name and sign this with the old one.
    let by_another_key = match ca.verify_signature(None) {
        Ok(()) => false,
        Err(X509Error::SignatureVerificationError) => true,
        // It cannot be checked here. But a key only makes signatures of its type.
        Err(_) => {
            let used = type_of_key(&ca.signature_algorithm);
            let own = type_of_key(&ca.public_key().algorithm);
            used.zip(own).is_some_and(|(used, own)| used != own)
        }
    };
    if ca.issuer().as_raw() != ca.subject().as_raw() || by_another_key {
        return Err(
            "another CA has signed this one. OpenSSL, and with it curl, only trusts the first CA \
             of such a chain, so make a new one: netanvil-cli certs init --cluster"
                .into(),
        );
    }
    // `rcgen` only keeps the last part of each type. What it signs would then
    // name somebody else.
    let mut types = HashSet::new();
    let mut parts = ca.subject().iter_attributes();
    if ca.subject().iter_rdn().count() != ca.subject().iter_attributes().count()
        || !parts.all(|part| types.insert(part.attr_type().clone()))
        || types.is_empty()
    {
        return Err(
            "a CA with such a name cannot be used here: it needs a name in which no \
                    part occurs twice"
                .into(),
        );
    }
    Ok(())
}

/// RSA, an elliptic curve or Ed25519, whatever is done with such a key. The numbers
/// of the algorithms begin with that of the type.
fn type_of_key(algorithm: &AlgorithmIdentifier) -> Option<usize> {
    let types = [
        oid!(1.2.840 .113549 .1 .1),
        oid!(1.2.840 .10045),
        oid!(1.3.101 .112),
    ];
    types
        .iter()
        .position(|t| algorithm.algorithm.starts_with(t))
}

/// What all certificates have in common.
fn params(name: &str, from: SystemTime, until: SystemTime) -> Result<CertificateParams, String> {
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, name);
    // Otherwise it would be made from the key, and be the same in the next
    // certificate for that key.
    params.serial_number = Some(random::<16>()?.to_vec().into());
    params.not_before = date(from - EARLIER);
    params.not_after = date(until);
    Ok(params)
}

fn date(time: SystemTime) -> OffsetDateTime {
    OffsetDateTime::from(time)
}

fn cannot_sign(error: rcgen::Error) -> String {
    format!("cannot sign: {error}")
}
