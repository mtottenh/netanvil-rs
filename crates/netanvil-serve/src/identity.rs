//! Names in client certificates.

use x509_parser::prelude::*;

/// The subject alternative names of the client of a finished TLS handshake.
pub(crate) fn sans(connection: &rustls::ServerConnection) -> Vec<String> {
    let certs = connection.peer_certificates();
    let leaf = certs.and_then(|certs| certs.first());
    leaf.map(|cert| extract_sans(cert)).unwrap_or_default()
}

fn extract_sans(der: &[u8]) -> Vec<String> {
    let Ok((_, cert)) = X509Certificate::from_der(der) else {
        return Vec::new();
    };
    let Ok(Some(san)) = cert.subject_alternative_name() else {
        return Vec::new();
    };
    let names = san.value.general_names.iter();
    names
        .filter_map(|name| match name {
            GeneralName::DNSName(name) | GeneralName::RFC822Name(name) | GeneralName::URI(name) => {
                Some(name.to_string())
            }
            _ => None,
        })
        .collect()
}
