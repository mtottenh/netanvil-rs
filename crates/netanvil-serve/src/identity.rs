//! Names in client certificates.

use std::net::IpAddr;

use x509_parser::prelude::*;

/// A subject alternative name. A host name that looks like an address is not
/// the same as the address. Other kinds of names are not for machines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum San {
    Dns(String),
    Ip(IpAddr),
}

impl San {
    /// What an operator means by this name.
    pub fn parse(name: &str) -> Self {
        match name.parse() {
            Ok(ip) => Self::Ip(ip),
            Err(_) => Self::Dns(name.to_ascii_lowercase()),
        }
    }
}

/// The names of the client of a finished TLS handshake.
pub(crate) fn sans(connection: &rustls::ServerConnection) -> Vec<San> {
    let certs = connection.peer_certificates();
    let leaf = certs.and_then(|certs| certs.first());
    leaf.map(|cert| extract_sans(cert)).unwrap_or_default()
}

fn extract_sans(der: &[u8]) -> Vec<San> {
    let Ok((_, cert)) = X509Certificate::from_der(der) else {
        return Vec::new();
    };
    let Ok(Some(san)) = cert.subject_alternative_name() else {
        return Vec::new();
    };
    let names = san.value.general_names.iter();
    names
        .filter_map(|name| match name {
            GeneralName::DNSName(name) => Some(San::Dns(name.to_ascii_lowercase())),
            GeneralName::IPAddress(bytes) => {
                let ip = <[u8; 4]>::try_from(*bytes).map(IpAddr::from);
                let ip = ip.or_else(|_| <[u8; 16]>::try_from(*bytes).map(IpAddr::from));
                ip.ok().map(San::Ip)
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_names_of_machines_count() {
        let mut params = rcgen::CertificateParams::new(vec![
            "Leader.Example".to_string(),
            "192.0.2.1".to_string(),
            "2001:db8::1".to_string(),
        ])
        .unwrap();
        let other = |name: &str| rcgen::Ia5String::try_from(name).unwrap();
        params.subject_alt_names.extend([
            rcgen::SanType::Rfc822Name(other("mail@elsewhere.example")),
            rcgen::SanType::URI(other("trusted.example")),
            rcgen::SanType::DnsName(other("192.0.2.9")),
        ]);
        let key = rcgen::KeyPair::generate().unwrap();
        let sans = extract_sans(params.self_signed(&key).unwrap().der());
        for name in [
            "leader.example",
            "LEADER.example",
            "192.0.2.1",
            "2001:DB8::1",
        ] {
            assert!(sans.contains(&San::parse(name)), "{name}");
        }
        for name in [
            "mail@elsewhere.example",
            "trusted.example",
            "192.0.2.9",
            "example",
        ] {
            assert!(!sans.contains(&San::parse(name)), "{name}");
        }
    }
}
