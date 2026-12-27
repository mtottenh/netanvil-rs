//! TLS client settings: from [`TlsClientConfig`] to rustls.

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::ring::kx_group;
use rustls::crypto::SupportedKxGroup;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme};

use netanvil_types::config::{HttpVersion, TlsClientConfig};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The key exchange groups for targets, in the order in which they are
/// preferred. The client sends its key for the first one right away, and a
/// server that wants another one has to ask for it, which takes a round trip.
///
/// This is the order of common clients, without their post-quantum hybrid. The
/// library's own order begins with P-384, which costs the target and us more.
static KX_GROUPS: &[&dyn SupportedKxGroup] =
    &[kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1];

/// Everything about TLS that can be set up before connecting: trusted roots,
/// client certificate, cipher suites and the protocols offered through ALPN.
///
/// This reads files and parses every trusted certificate, which takes many
/// milliseconds. Do it once per test and not on an I/O worker.
///
/// ALPN offers what `http_version` allows: `h2` for either HTTP/2 setting,
/// `h2` and `http/1.1` for `Auto`, else `http/1.1`.
pub fn build_tls_config(
    config: &TlsClientConfig,
    http_version: HttpVersion,
) -> Result<ClientConfig, BoxError> {
    // --- Crypto provider (with optional cipher filtering) ---
    #[allow(
        deprecated,
        reason = "it lacks post-quantum key exchange, which targets are not offered"
    )]
    let mut provider = rustls::crypto::ring::default_provider();
    provider.kx_groups = KX_GROUPS.to_vec();
    if let Some(ref cipher_str) = config.cipher_list {
        provider.cipher_suites = filter_cipher_suites(&provider.cipher_suites, cipher_str)?;
    }
    let provider = Arc::new(provider);

    // --- ClientConfig with verification ---
    let builder =
        ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions()?;

    let builder_with_roots = if config.verify_server {
        let root_store = build_root_store(config)?;
        builder.with_root_certificates(root_store)
    } else {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerifier))
    };

    // --- Client authentication ---
    let mut client_config = match (&config.client_cert, &config.client_key) {
        (Some(cert), Some(key)) => {
            let cert_pem = read_pem("client certificate", cert.reveal())?;
            let key_pem = read_pem("client key", key.reveal())?;

            let certs = parse_certs("client certificate", &cert_pem)?;
            // The parser's error can quote the key.
            let key = rustls_pemfile::private_key(&mut &key_pem[..])
                .map_err(|_| "client key: malformed PEM data")?
                .ok_or("client key: no private key in the PEM data")?;

            builder_with_roots.with_client_auth_cert(certs, key)?
        }
        (None, None) => builder_with_roots.with_no_client_auth(),
        _ => return Err("client cert and client key must be given together".into()),
    };

    // --- Session resumption ---
    if config.disable_session_resumption {
        client_config.resumption = rustls::client::Resumption::disabled();
    }

    if let Some(name) = &config.sni_override {
        ServerName::try_from(name.as_str()).map_err(|_| "server name (SNI): not a valid name")?;
    }

    // --- ALPN ---
    client_config.alpn_protocols = match http_version {
        HttpVersion::Http1 => vec![b"http/1.1".to_vec()],
        HttpVersion::Http2 | HttpVersion::Http2c => vec![b"h2".to_vec()],
        HttpVersion::Auto => vec![b"h2".to_vec(), b"http/1.1".to_vec()],
    };

    Ok(client_config)
}

fn parse_certs(what: &str, pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, BoxError> {
    // The file may contain a key as well, which the parser's error can quote.
    let certs = rustls_pemfile::certs(&mut &pem[..])
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| format!("{what}: malformed PEM data"))?;
    if certs.is_empty() {
        return Err(format!("{what}: no certificates in the PEM data").into());
    }
    Ok(certs)
}

/// PEM data given either as a path or as the text itself. What is neither may
/// be a key in the wrong format, so the error does not repeat it.
fn read_pem<'a>(what: &str, source: &'a str) -> Result<Cow<'a, [u8]>, BoxError> {
    if TlsClientConfig::is_inline_pem(source) {
        Ok(source.as_bytes().into())
    } else {
        std::fs::read(source)
            .map(Cow::from)
            .map_err(|e| format!("{what}: neither PEM text nor a readable file: {e}").into())
    }
}

/// Build a root certificate store from config or system roots.
fn build_root_store(config: &TlsClientConfig) -> Result<rustls::RootCertStore, BoxError> {
    let mut root_store = rustls::RootCertStore::empty();

    if let Some(ca_path) = &config.ca_cert {
        let ca_pem = read_pem("CA certificate", ca_path.reveal())?;
        let certs = parse_certs("CA certificate", &ca_pem)?;
        let (added, _ignored) = root_store.add_parsable_certificates(certs);
        if added == 0 {
            return Err("no valid certificates in the CA PEM data".into());
        }
    } else {
        // Load system root certificates
        let native = rustls_native_certs::load_native_certs();
        let (added, _ignored) = root_store.add_parsable_certificates(native.certs);
        if added == 0 {
            return Err("no system root certificates found".into());
        }
    }

    Ok(root_store)
}

// ---------------------------------------------------------------------------
// Cipher suite filtering
// ---------------------------------------------------------------------------

use rustls::CipherSuite;

/// OpenSSL cipher name → rustls `CipherSuite` enum variant.
///
/// Only covers the suites available in rustls's ring provider (modern
/// AEAD suites). Legacy ciphers (RC4, DES, CBC, non-ECDHE) are not
/// supported and will produce an error.
const CIPHER_MAP: &[(&str, CipherSuite)] = &[
    // TLS 1.2 ECDHE suites
    (
        "ECDHE-RSA-AES128-GCM-SHA256",
        CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
    ),
    (
        "ECDHE-RSA-AES256-GCM-SHA384",
        CipherSuite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
    ),
    (
        "ECDHE-RSA-CHACHA20-POLY1305",
        CipherSuite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
    ),
    (
        "ECDHE-ECDSA-AES128-GCM-SHA256",
        CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
    ),
    (
        "ECDHE-ECDSA-AES256-GCM-SHA384",
        CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
    ),
    (
        "ECDHE-ECDSA-CHACHA20-POLY1305",
        CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
    ),
    // TLS 1.3 suites
    (
        "TLS_AES_128_GCM_SHA256",
        CipherSuite::TLS13_AES_128_GCM_SHA256,
    ),
    (
        "TLS_AES_256_GCM_SHA384",
        CipherSuite::TLS13_AES_256_GCM_SHA384,
    ),
    (
        "TLS_CHACHA20_POLY1305_SHA256",
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
    ),
];

/// Filter cipher suites based on an OpenSSL-style cipher string.
///
/// The cipher string is colon-separated (e.g. `"ECDHE-RSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384"`).
/// Returns an error if none of the requested ciphers map to a supported suite.
fn filter_cipher_suites(
    available: &[rustls::SupportedCipherSuite],
    cipher_str: &str,
) -> Result<Vec<rustls::SupportedCipherSuite>, BoxError> {
    let requested: Vec<&str> = cipher_str.split(':').map(|s| s.trim()).collect();

    // Map OpenSSL names to rustls CipherSuite variants
    let mut matched_suites: Vec<CipherSuite> = Vec::new();
    let mut unknown = 0;

    for req in &requested {
        if let Some((_, suite)) = CIPHER_MAP.iter().find(|(openssl, _)| openssl == req) {
            matched_suites.push(*suite);
        } else {
            unknown += 1;
        }
    }

    // Filter available suites to those requested
    let filtered: Vec<rustls::SupportedCipherSuite> = available
        .iter()
        .filter(|suite| matched_suites.contains(&suite.suite()))
        .copied()
        .collect();

    if filtered.is_empty() {
        let available_names: Vec<String> = CIPHER_MAP.iter().map(|(o, _)| o.to_string()).collect();
        return Err(format!(
            "cipher list: no supported cipher suites match. Available ciphers: {}",
            available_names.join(", ")
        )
        .into());
    }

    if unknown > 0 {
        tracing::warn!(
            "ignoring {unknown} unsupported cipher(s) in the cipher list. Only modern AEAD \
             suites are available."
        );
    }

    Ok(filtered)
}

// ---------------------------------------------------------------------------
// NoVerifier — skip server certificate verification
// ---------------------------------------------------------------------------

/// A `ServerCertVerifier` that accepts any certificate.
///
/// Used when `TlsClientConfig::verify_server` is false. This is required
/// for testing against servers with self-signed or expired certificates.
#[derive(Debug)]
struct NoVerifier;

impl ServerCertVerifier for NoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ECDSA_NISTP521_SHA512,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
            SignatureScheme::ED448,
            SignatureScheme::RSA_PKCS1_SHA1,
            SignatureScheme::ECDSA_SHA1_Legacy,
        ]
    }
}

impl fmt::Display for NoVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NoVerifier")
    }
}
