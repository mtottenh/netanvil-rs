//! Lists of the certificates that a CA has revoked.

use std::fmt;
use std::time::SystemTime;

use netanvil_serve::Serial;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateRevocationListDer;
use x509_parser::num_bigint::BigUint;
use x509_parser::prelude::{FromDer, X509Certificate, X509Error};
use x509_parser::revocation_list::CertificateRevocationList;

use crate::certificate::point_in_time;
use crate::keys::to_pem;

/// The certificates that a CA has revoked. The CA has signed the list, so it does not
/// matter from whom somebody has got it, but only how old it is.
#[derive(Clone, PartialEq, Eq)]
pub struct List {
    der: CertificateRevocationListDer<'static>,
    /// The name of the CA, as it is written in its certificate.
    ca: Vec<u8>,
    number: Number,
    from: SystemTime,
    until: Option<SystemTime>,
    revoked: Vec<Revoked>,
}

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
        let revoked = list.iter_revoked_certificates().map(|one| {
            Ok(Revoked {
                serial: Serial::from_bytes(one.raw_serial()),
                since: point_in_time(one.revocation_date)?,
            })
        });
        Ok(Self {
            ca: list.issuer().as_raw().into(),
            // Other programs may leave it out if they never make a second one.
            number: Number(list.crl_number().cloned().unwrap_or_default()),
            from: point_in_time(list.last_update())?,
            until: list.next_update().map(point_in_time).transpose()?,
            revoked: revoked.collect::<Result<_, String>>()?,
            der,
        })
    }

    pub(crate) fn der(&self) -> &CertificateRevocationListDer<'static> {
        &self.der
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

    /// Whether it is from a CA of this name. That says nothing about the key.
    pub(crate) fn names(&self, ca: &X509Certificate) -> bool {
        self.ca == ca.subject().as_raw()
    }

    /// Whether this CA has signed it.
    pub(crate) fn is_signed_by(&self, ca: &X509Certificate) -> Result<bool, String> {
        if !self.names(ca) {
            return Ok(false);
        }
        let damaged = |_| "a list of revoked certificates is damaged";
        let (_, list) = CertificateRevocationList::from_der(&self.der).map_err(damaged)?;
        match list.verify_signature(ca.public_key()) {
            Ok(()) => Ok(true),
            Err(X509Error::SignatureVerificationError) => Ok(false),
            Err(_) => Err(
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

    /// The newest one for each name of a CA.
    pub(crate) fn newest(lists: impl IntoIterator<Item = Self>) -> Vec<Self> {
        let mut newest: Vec<Self> = Vec::new();
        for list in lists {
            match newest.iter_mut().find(|other| other.ca == list.ca) {
                Some(other) if list.is_newer_than(other) => *other = list,
                Some(_) => {}
                None => newest.push(list),
            }
        }
        newest
    }
}
