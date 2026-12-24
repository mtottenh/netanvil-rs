//! Connections on which both sides prove who they are.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use netanvil_serve::{Kind, Mark, Usage};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{Resumption, WebPkiServerVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{NoServerSessionStorage, WebPkiClientVerifier};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, OtherError,
    RootCertStore, ServerConfig, SignatureScheme,
};
use x509_parser::prelude::{FromDer, X509Certificate};

use crate::certificate::{point_in_time, utc};
use crate::files::{self, Rule};
use crate::keys::has_passphrase;
use crate::Error;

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
        let Identity { cas, chain, key } = self.read(kind, now)?;
        let provider = provider();
        let clients = Clients::new(cas, &provider).map_err(Error::file(&self.trusted))?;
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_client_cert_verifier(Arc::new(clients))
            .with_single_cert(chain, key)
            .map_err(|e| self.unusable(e))?;
        // A client that comes back would keep the certificate of its last visit,
        // without another look at it.
        config.session_storage = Arc::new(NoServerSessionStorage {});
        config.send_tls13_tickets = 0;
        Ok(Arc::new(config))
    }

    /// For a client of this kind. It only talks to services of the kind `server`
    /// with a certificate of a CA that it trusts.
    pub fn client(
        &self,
        kind: Kind,
        server: Kind,
        now: SystemTime,
    ) -> Result<Arc<ClientConfig>, Error> {
        let Identity { cas, chain, key } = self.read(kind, now)?;
        let provider = provider();
        let servers = Servers::new(server, cas, &provider).map_err(Error::file(&self.trusted))?;
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(servers))
            .with_client_auth_cert(chain, key)
            .map_err(|e| self.unusable(e))?;
        config.resumption = Resumption::disabled();
        Ok(Arc::new(config))
    }

    fn unusable(&self, error: rustls::Error) -> Error {
        Error::file(&self.key)(match error {
            rustls::Error::InconsistentKeys(_) => {
                format!("this is not the key of {}", self.certificate.display())
            }
            _ => format!("cannot use this key: {error}"),
        })
    }

    /// Read everything. What the other side would not accept is an error that says
    /// why.
    fn read(&self, kind: Kind, now: SystemTime) -> Result<Identity, Error> {
        for path in [&self.trusted, &self.certificate, &self.key] {
            files::check_dir(files::above(path))?;
        }
        let read_ca = |der| {
            let validity = Validity::of(&der)?;
            Ok(TrustedCa { der, validity })
        };
        let cas = certificates(&self.trusted)?.into_iter().map(read_ca);
        let cas: Vec<_> = cas
            .collect::<Result<_, String>>()
            .map_err(Error::file(&self.trusted))?;
        // Others may be there for later, or still.
        let checked = cas.iter().map(|ca| ca.validity.check("the CA", now));
        checked
            .reduce(|one, other| one.or(other))
            .unwrap_or(Ok(()))
            .map_err(Error::file(&self.trusted))?;

        let chain = certificates(&self.certificate)?;
        check_own(&chain[0], kind, now).map_err(Error::file(&self.certificate))?;
        let key = files::read(&self.key, Rule::Secret)?;
        let key = PrivateKeyDer::from_pem_slice(&key).map_err(|_| {
            Error::file(&self.key)(match has_passphrase(&key) {
                true => "it has a passphrase, but nobody can be asked for it".into(),
                false => "there is no private key in it".into(),
            })
        })?;
        Ok(Identity { cas, chain, key })
    }
}

/// What is in [`Files`]. It has no `Debug`, because of the key.
struct Identity {
    /// At least one.
    cas: Vec<TrustedCa>,
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}

struct TrustedCa {
    der: CertificateDer<'static>,
    validity: Validity,
}

/// All certificates in a file, which are at least one.
fn certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>, Error> {
    let pem = files::read(path, Rule::Trusted)?;
    let all: Result<Vec<_>, _> = CertificateDer::pem_slice_iter(&pem).collect();
    match all {
        Ok(all) if !all.is_empty() => Ok(all),
        Ok(_) => Err(Error::file(path)("there is no certificate in it".into())),
        Err(e) => Err(Error::file(path)(format!("a certificate is damaged: {e}"))),
    }
}

/// Whether the own certificate is one that the other side accepts.
fn check_own(certificate: &CertificateDer, kind: Kind, now: SystemTime) -> Result<(), String> {
    match kind.usage() {
        Usage::Client => check_kind(&Mark::of_client(certificate)?, kind)?,
        Usage::Server => drop(mark_of_server(certificate, kind)?),
    }
    Validity::of(certificate)?.check("this certificate", now)
}

/// Who a server of this kind is. With the key of an agent, nobody can pose as
/// something else at the same address. `None` is an agent whose certificate is from
/// before there were marks.
fn mark_of_server(certificate: &CertificateDer, kind: Kind) -> Result<Option<Mark>, String> {
    match Mark::read(certificate)? {
        Some(mark) => check_kind(&mark, kind).map(|()| Some(mark)),
        None if kind == Kind::Agent => Ok(None),
        None => Err(format!(
            "it does not say that it is of kind {kind}. One from 'netanvil-cli certs' does"
        )),
    }
}

fn check_kind(mark: &Mark, kind: Kind) -> Result<(), String> {
    if mark.kind == kind {
        return Ok(());
    }
    Err(format!(
        "it is of kind {} ({}), but has to be one of kind {kind}",
        mark.kind, mark.name
    ))
}

/// When a certificate is valid.
#[derive(Debug, Clone, Copy)]
struct Validity {
    from: SystemTime,
    until: SystemTime,
}

impl Validity {
    fn of(certificate: &CertificateDer) -> Result<Self, String> {
        let (_, certificate) =
            X509Certificate::from_der(certificate).map_err(|_| "a certificate is damaged")?;
        Ok(Self {
            from: point_in_time(certificate.validity().not_before)?,
            until: point_in_time(certificate.validity().not_after)?,
        })
    }

    fn check(&self, what: &str, now: SystemTime) -> Result<(), String> {
        if (self.from..self.until).contains(&now) {
            return Ok(());
        }
        Err(format!(
            "{what} is valid from {} until {}, but here it is {}",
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
        cas: Vec<TrustedCa>,
        verifier: impl Fn(Arc<RootCertStore>) -> Result<Arc<V>, E>,
    ) -> Result<Self, String> {
        let each = cas.into_iter().map(|ca| {
            let mut roots = RootCertStore::empty();
            roots
                .add(ca.der)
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
    fn new(cas: Vec<TrustedCa>, provider: &Arc<CryptoProvider>) -> Result<Self, String> {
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
    fn new(
        kind: Kind,
        cas: Vec<TrustedCa>,
        provider: &Arc<CryptoProvider>,
    ) -> Result<Self, String> {
        Ok(Self {
            kind,
            trusted: Trusted::new(cas, |roots| {
                WebPkiServerVerifier::builder_with_provider(roots, provider.clone()).build()
            })?,
            unmarked: Mutex::default(),
        })
    }

    fn check_mark(&self, certificate: &CertificateDer, name: &str) -> Result<(), String> {
        let mark = mark_of_server(certificate, self.kind)
            .map_err(|e| format!("the certificate of {name}: {e}"))?;
        if mark.is_none() && self.unmarked.lock().unwrap().insert(name.into()) {
            tracing::warn!(
                "the certificate of {name} only says that it is for this address, and not that it \
                 is for an agent. One from 'netanvil-cli certs' says both"
            );
        }
        Ok(())
    }
}

impl fmt::Debug for Servers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Servers").finish_non_exhaustive()
    }
}

/// For `rustls`, which has no error for this.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct WrongKind(String);

impl ServerCertVerifier for Servers {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let verified = self.trusted.verify(now, |ca| {
            ca.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        })?;
        self.check_mark(end_entity, &server_name.to_str())
            .map_err(|e| OtherError(Arc::new(WrongKind(e))))?;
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
