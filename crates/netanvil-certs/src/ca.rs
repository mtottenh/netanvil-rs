//! A certificate authority and what it signs.

use std::collections::HashSet;
use std::net::Ipv6Addr;
use std::time::{Duration, SystemTime};

use netanvil_serve::{Kind, Mark, Usage};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateRevocationListParams, CidrSubnet,
    DistinguishedName, DnType, DnValue, ExtendedKeyUsagePurpose, GeneralSubtree, IsCa,
    KeyUsagePurpose, NameConstraints, RevokedCertParams, SanType, SerialNumber,
};
use rustls::pki_types::CertificateDer;
use time::OffsetDateTime;
use x509_parser::der_parser::oid;
use x509_parser::oid_registry::OID_X509_EXT_NAME_CONSTRAINTS;
use x509_parser::prelude::{
    AlgorithmIdentifier, FromDer, ParsedExtension, X509Certificate, X509Error,
};

use crate::certificate::{check_addresses, Details, Draft};
use crate::keys::{one, random, to_pem, PrivateKey, PublicKey};
use crate::tls::{believe, parse, Trust, TrustedCa, Validity};
use crate::{Address, Error, Fingerprint, Lifetime, List, Login, Number, Revoked, UserCa};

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
    pub(crate) fn limits(self) -> Option<NameConstraints> {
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

    /// The same CA for another life. What it has signed before is good with the new
    /// certificate as well, and what it signs from now on with the old one until that
    /// ends.
    pub fn renewed(self, now: SystemTime) -> Result<Self, Error> {
        let mut params = self.issuer.params().clone();
        params.serial_number = Some(random::<16>()?.to_vec().into());
        params.not_before = date(now - Lifetime::HEAD_START.as_duration());
        params.not_after = date(now + Lifetime::CA.as_duration());
        let issuer = params.self_signed(&self.key.0).map_err(cannot_sign)?;
        // Another program may have put more into it than can be written here.
        if !is_same_ca(&self.certificate, issuer.der())? {
            return Err(Error::Refused(
                "this CA cannot be renewed here. Use the program that has made it, with the same \
                 key and the same name"
                    .into(),
            ));
        }
        Ok(Self {
            certificate: issuer.der().clone(),
            issuer,
            key: self.key,
        })
    }

    pub(crate) fn certificate(&self) -> &CertificateDer<'static> {
        &self.certificate
    }

    /// Of its certificate. Whoever is to trust the CA can compare it.
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(&self.certificate)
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
        let remedy = "give it another life, and then everybody another certificate: \
                      netanvil-cli certs renew ca";
        Validity::of(&self.certificate)?.check("the CA", now, remedy)?;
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
        // As those who trust this CA will do it.
        let trust = Trust::new(vec![TrustedCa::read(self.certificate.clone())?], Vec::new())?;
        believe(&trust, &[certificate.der().clone()], &details, now)
            .map_err(|e| format!("the CA cannot sign this certificate: {e}"))?;
        Ok(Draft {
            pem: certificate.pem(),
            details,
        })
    }

    /// A list of revoked certificates. It replaces the one with the number before.
    pub(crate) fn list(
        &self,
        number: &Number,
        revoked: &[Revoked],
        now: SystemTime,
    ) -> Result<List, Error> {
        let list = CertificateRevocationListParams {
            this_update: date(now - Lifetime::HEAD_START.as_duration()),
            next_update: date(now + LIST_LIFETIME),
            crl_number: SerialNumber::from_slice(&number.to_bytes()),
            issuing_distribution_point: None,
            revoked_certs: revoked
                .iter()
                .map(|one| RevokedCertParams {
                    serial_number: SerialNumber::from_slice(one.serial.as_bytes()),
                    revocation_time: date(one.since),
                    reason_code: None,
                    invalidity_date: None,
                })
                .collect(),
            // The CA may have had another way to number its key.
            key_identifier_method: self.issuer.params().key_identifier_method.clone(),
        };
        let list = list
            .signed_by(&self.issuer, &self.key.0)
            .map_err(cannot_sign)?;
        Ok(List::read(list.der().clone())?)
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
        // It cannot be checked here. But a key only makes signatures of its type, and
        // the certificate can say which key it was.
        Err(_) => {
            let used = type_of_key(&ca.signature_algorithm);
            let own = type_of_key(&ca.public_key().algorithm);
            used.zip(own).is_some_and(|(used, own)| used != own) || names_another_key(&ca)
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

/// Whether two certificates are of one CA, which has only got another life. This CA
/// itself says so: nobody else could sign the new one.
pub(crate) fn is_same_ca(old: &CertificateDer, new: &CertificateDer) -> Result<bool, String> {
    let (old, new) = (parse(old)?, parse(new)?);
    let limits = |ca: &X509Certificate| {
        let mut all = ca.extensions().iter();
        let limits = all.find(|e| e.oid == OID_X509_EXT_NAME_CONSTRAINTS);
        limits.map(|limits| limits.value.to_vec())
    };
    Ok(old.subject().as_raw() == new.subject().as_raw()
        && old.public_key().raw == new.public_key().raw
        && limits(&old) == limits(&new)
        && new.verify_signature(None).is_ok())
}

/// Whether a certificate says that it was signed with another key than its own.
fn names_another_key(ca: &X509Certificate) -> bool {
    let (mut own, mut used) = (None, None);
    for extension in ca.extensions() {
        match extension.parsed_extension() {
            ParsedExtension::SubjectKeyIdentifier(id) => own = Some(id),
            ParsedExtension::AuthorityKeyIdentifier(id) => used = id.key_identifier.as_ref(),
            _ => {}
        }
    }
    used.is_some() && used != own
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
    params.not_before = date(from - Lifetime::HEAD_START.as_duration());
    params.not_after = date(until);
    Ok(params)
}

fn date(time: SystemTime) -> OffsetDateTime {
    OffsetDateTime::from(time)
}

fn cannot_sign(error: rcgen::Error) -> String {
    format!("cannot sign: {error}")
}
