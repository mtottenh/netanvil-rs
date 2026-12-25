//! Lists of the certificates that a CA has revoked.

use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

use netanvil_serve::Serial;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateRevocationListDer;
use webpki::{CertRevocationList, OwnedCertRevocationList};
use x509_parser::extensions::ParsedExtension;
use x509_parser::num_bigint::BigUint;
use x509_parser::oid_registry::OID_PKCS1_SHA1WITHRSA;
use x509_parser::prelude::{FromDer, X509Certificate, X509Error};
use x509_parser::revocation_list::CertificateRevocationList;

use crate::certificate::point_in_time;
use crate::keys::to_pem;

/// The certificates that a CA has revoked. The CA has signed the list, so it does not
/// matter from whom somebody has got it, but only how old it is.
#[derive(Clone)]
pub struct List {
    der: CertificateRevocationListDer<'static>,
    /// The same as `webpki` uses it.
    parsed: Arc<CertRevocationList<'static>>,
    /// The name of the CA, as it is written in its certificate.
    ca: Vec<u8>,
    /// The same for people.
    name: String,
    /// What the list says about the key of the CA. That tells two of the same name apart,
    /// but only the signature proves it.
    key_id: Option<Vec<u8>>,
    number: Number,
    from: SystemTime,
    until: Option<SystemTime>,
    revoked: Vec<Revoked>,
}

impl PartialEq for List {
    fn eq(&self, other: &Self) -> bool {
        self.der == other.der
    }
}

impl Eq for List {}

/// Each list of a CA has a higher one than the list before.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Number(BigUint);

impl Number {
    pub(crate) fn next(&self) -> Self {
        Self(&self.0 + 1u32)
    }

    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        self.0.to_bytes_be()
    }
}

impl From<u32> for Number {
    fn from(number: u32) -> Self {
        Self(number.into())
    }
}

impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// How new it is, and how much there is in it.
impl fmt::Display for List {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let revoked = self.revoked.len();
        let certificates = match revoked {
            1 => "certificate",
            _ => "certificates",
        };
        write!(
            f,
            "number {}, with {revoked} revoked {certificates}",
            self.number
        )
    }
}

/// One of the certificates in a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revoked {
    pub serial: Serial,
    pub since: SystemTime,
}

impl List {
    /// All lists in a text in PEM form, which are at least one.
    pub(crate) fn all(pem: &[u8]) -> Result<Vec<Self>, String> {
        let all = Self::all_in(pem)?;
        match all.is_empty() {
            true => Err("there is no list of revoked certificates in it".into()),
            false => Ok(all),
        }
    }

    /// The same if there may be none.
    pub(crate) fn all_in(pem: &[u8]) -> Result<Vec<Self>, String> {
        let all = CertificateRevocationListDer::pem_slice_iter(pem).map(|list| {
            let list = list.map_err(|e| format!("a list of revoked certificates is damaged: {e}"));
            list.and_then(Self::read)
        });
        all.collect()
    }

    /// Several of them in one text.
    pub(crate) fn to_pem<'a>(lists: impl IntoIterator<Item = &'a Self>) -> String {
        lists.into_iter().map(Self::pem).collect()
    }

    pub(crate) fn read(der: CertificateRevocationListDer<'static>) -> Result<Self, String> {
        let damaged = || "a list of revoked certificates is damaged".to_string();
        let (rest, list) = CertificateRevocationList::from_der(&der).map_err(|_| damaged())?;
        if !rest.is_empty() {
            return Err(damaged());
        }
        let parsed = OwnedCertRevocationList::from_der(&der)
            .map_err(|e| format!("a list of revoked certificates cannot be used: {e}"))?;
        let mut extensions = list.extensions().iter().map(|e| e.parsed_extension());
        let key_id = extensions.find_map(|extension| match extension {
            ParsedExtension::AuthorityKeyIdentifier(id) => Some(id.key_identifier.as_ref()?.0),
            _ => None,
        });
        let revoked = list.iter_revoked_certificates().map(|one| {
            Ok(Revoked {
                serial: Serial::from_bytes(one.raw_serial()),
                since: point_in_time(one.revocation_date)?,
            })
        });
        Ok(Self {
            parsed: Arc::new(parsed.into()),
            ca: list.issuer().as_raw().into(),
            name: list.issuer().to_string(),
            key_id: key_id.map(Vec::from),
            // Other programs may leave it out if they never make a second one.
            number: Number(list.crl_number().cloned().unwrap_or_default()),
            from: point_in_time(list.last_update())?,
            until: list.next_update().map(point_in_time).transpose()?,
            revoked: revoked.collect::<Result<_, String>>()?,
            der,
        })
    }

    pub(crate) fn parsed(&self) -> &CertRevocationList<'static> {
        &self.parsed
    }

    pub(crate) fn pem(&self) -> String {
        to_pem("X509 CRL", &self.der)
    }

    pub fn number(&self) -> &Number {
        &self.number
    }

    /// When the CA has signed it.
    pub(crate) fn issued(&self) -> SystemTime {
        self.from
    }

    /// By when the CA should have made a new one, if it says so.
    pub fn until(&self) -> Option<SystemTime> {
        self.until
    }

    pub fn revoked(&self) -> &[Revoked] {
        &self.revoked
    }

    pub fn has(&self, serial: &Serial) -> bool {
        self.revoked.iter().any(|one| one.serial == *serial)
    }

    /// Whether this certificate is in it. Another CA can use the same numbers.
    pub(crate) fn has_revoked(&self, certificate: &X509Certificate) -> bool {
        self.ca == certificate.issuer().as_raw()
            && self.has(&Serial::from_bytes(certificate.raw_serial()))
    }

    /// The name of the CA, for people. Whoever makes a certificate chooses the names in it.
    pub(crate) fn name_of_ca(&self) -> String {
        format!("{:?}", self.name)
    }

    /// Whether it is from a CA of this name. That says nothing about the key.
    pub(crate) fn names(&self, ca: &X509Certificate) -> bool {
        self.ca == ca.subject().as_raw()
    }

    /// Whether both say that they are from the same CA.
    pub(crate) fn has_same_ca(&self, other: &Self) -> bool {
        (&self.ca, &self.key_id) == (&other.ca, &other.key_id)
    }

    /// For which certificates of its CA it is if not for all of them, as `webpki` has
    /// read it. It has no answer about others, and nobody would accept them then.
    pub(crate) fn scope(&self) -> Option<&[u8]> {
        self.parsed.issuing_distribution_point()
    }

    /// Whether this CA has signed it.
    pub(crate) fn is_signed_by(&self, ca: &X509Certificate) -> Result<bool, String> {
        if !self.names(ca) {
            return Ok(false);
        }
        let damaged = |_| "a list of revoked certificates is damaged";
        let (_, list) = CertificateRevocationList::from_der(&self.der).map_err(damaged)?;
        // Nobody else accepts this one any more.
        let is_too_old = list.signature_algorithm.algorithm == OID_PKCS1_SHA1WITHRSA;
        match list.verify_signature(ca.public_key()) {
            Ok(()) if !is_too_old => Ok(true),
            Err(X509Error::SignatureVerificationError) => Ok(false),
            _ => Err(
                "nobody can check the signature of a list of revoked certificates, \
                           because it is of an unknown kind"
                    .into(),
            ),
        }
    }

    /// Whether it replaces another one of the same CA.
    pub(crate) fn is_newer_than(&self, other: &Self) -> bool {
        (&self.number, self.from) > (&other.number, other.from)
    }

    /// Whether it is better than the `present` one of the same CA, or than none.
    pub(crate) fn replaces(&self, present: Option<&Self>) -> bool {
        present.is_none_or(|present| self.is_newer_than(present))
    }

    /// The same if nobody has chosen it for this machine. With a list that is only for some
    /// certificates, all others of the CA would count no more. So one of these has to be
    /// there already.
    pub(crate) fn may_replace(&self, present: Option<&Self>) -> bool {
        let scope = present.and_then(Self::scope);
        (self.scope().is_none() || self.scope() == scope) && self.replaces(present)
    }

    /// The newest one of each CA.
    pub(crate) fn newest(lists: impl IntoIterator<Item = Self>) -> Vec<Self> {
        let mut newest: Vec<Self> = Vec::new();
        for list in lists {
            match newest.iter_mut().find(|other| other.has_same_ca(&list)) {
                Some(other) if list.is_newer_than(other) => *other = list,
                Some(_) => {}
                None => newest.push(list),
            }
        }
        newest
    }
}
