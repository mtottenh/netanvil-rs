//! What is in a certificate.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use netanvil_serve::{Kind, Mark, Serial, Usage};
use rustls::pki_types::CertificateDer;
use time::OffsetDateTime;
use x509_parser::extensions::GeneralName;
use x509_parser::prelude::{ASN1Time, FromDer, X509Certificate};

use crate::files::quoted;
use crate::keys::one;
use crate::{Address, Fingerprint, Login};

/// What a certificate says about its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Details {
    pub mark: Mark,
    /// If it comes from a login.
    pub login: Option<Login>,
    /// Where a server is. Clients have none.
    pub addresses: Vec<Address>,
    pub serial: Serial,
    pub from: SystemTime,
    pub until: SystemTime,
    /// Of the key of the owner.
    pub key: Fingerprint,
}

impl Details {
    /// Of the only certificate in a text in PEM form.
    pub fn from_pem(pem: &[u8]) -> Result<Self, String> {
        Self::read(&one::<CertificateDer>(pem, "certificate")?)
    }

    pub(crate) fn read(der: &[u8]) -> Result<Self, String> {
        let mark =
            Mark::read(der)?.ok_or("the certificate has no mark, so it is not of netanvil")?;
        let (_, certificate) = X509Certificate::from_der(der).map_err(|_| DAMAGED)?;
        let names = certificate.subject_alternative_name();
        let names = names.map_err(|_| DAMAGED)?;
        let names = names.iter().flat_map(|names| &names.value.general_names);
        let uris = names.filter_map(|name| match name {
            GeneralName::URI(uri) => Some(*uri),
            _ => None,
        });
        Ok(Self {
            mark,
            login: Login::find(uris)?,
            addresses: addresses(&certificate)?,
            serial: Serial::read(der)?,
            from: point_in_time(certificate.validity().not_before)?,
            until: point_in_time(certificate.validity().not_after)?,
            key: Fingerprint::of(certificate.public_key().raw),
        })
    }
}

const DAMAGED: &str = "the certificate is damaged";

/// Where the owner of a certificate is, if that is a server.
pub(crate) fn addresses(certificate: &X509Certificate) -> Result<Vec<Address>, String> {
    let names = certificate.subject_alternative_name();
    let names = names.map_err(|_| DAMAGED)?;
    let names = names.iter().flat_map(|names| &names.value.general_names);
    let addresses = names.filter_map(|name| match name {
        GeneralName::DNSName(name) => Some(Address::from_name(name)),
        GeneralName::IPAddress(bytes) => Some(Address::from_ip(bytes)),
        _ => None,
    });
    addresses.collect()
}

pub(crate) fn point_in_time(time: ASN1Time) -> Result<SystemTime, String> {
    let seconds = u64::try_from(time.timestamp()).ok();
    seconds
        .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds)))
        .ok_or_else(|| "a date in the certificate is before 1970".into())
}

/// A date for people: `2027-03-24 14:03 UTC`.
pub fn utc(time: SystemTime) -> String {
    let time = OffsetDateTime::from(time);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02} UTC",
        time.year(),
        u8::from(time.month()),
        time.day(),
        time.hour(),
        time.minute()
    )
}

/// A signed certificate that is not recorded yet. So nobody can have it.
pub struct Draft {
    pub(crate) pem: String,
    pub(crate) details: Details,
}

impl Draft {
    pub fn details(&self) -> &Details {
        &self.details
    }

    /// Get the certificate, in PEM form, after `record` has written down whose it
    /// is. If that fails, nobody gets it.
    pub fn record<E>(self, record: impl FnOnce(&Details) -> Result<(), E>) -> Result<String, E> {
        record(&self.details)?;
        Ok(self.pem)
    }
}

/// The command that asks for a certificate of this kind, for the usual directory or
/// this one.
pub(crate) fn how_to_request(kind: Kind, dir: Option<&Path>) -> String {
    let addresses = match kind.usage() {
        Usage::Server => " ADDRESS...",
        Usage::Client => "",
    };
    format!(
        "netanvil-cli certs request{addresses} --as {kind}{}",
        option(dir)
    )
}

/// The command that gets the next certificate of this kind.
pub(crate) fn how_to_renew(kind: Kind, dir: Option<&Path>) -> String {
    format!("netanvil-cli certs renew {kind}{}", option(dir))
}

fn option(dir: Option<&Path>) -> String {
    dir.map_or_else(String::new, |dir| format!(" --certs {}", quoted(dir)))
}

/// More of them could not be checked by the person who signs them.
pub(crate) const MAX_ADDRESSES: usize = 100;

pub(crate) fn too_many_addresses() -> String {
    format!("these are more than {MAX_ADDRESSES} addresses, which nobody could check")
}

/// Servers are at an address, clients are not.
pub(crate) fn check_addresses(kind: Kind, addresses: &[Address]) -> Result<(), String> {
    match (kind.usage(), addresses.is_empty()) {
        (Usage::Server, true) => {
            return Err(format!(
                "a certificate of kind {kind} needs the names or IP addresses by which clients \
                 reach that machine: {}",
                how_to_request(kind, None)
            ))
        }
        (Usage::Client, false) => {
            return Err(format!(
                "a certificate of kind {kind} has no address, but this would be for {}",
                crate::list(addresses)
            ))
        }
        _ => {}
    }
    if addresses.len() > MAX_ADDRESSES {
        return Err(too_many_addresses());
    }
    match addresses.iter().find(|one| one.is_only_for_listening()) {
        Some(every) => Err(format!(
            "{every} stands for all addresses of a machine, which is only good for listening. \
             Name those by which clients reach that machine"
        )),
        None => Ok(()),
    }
}
