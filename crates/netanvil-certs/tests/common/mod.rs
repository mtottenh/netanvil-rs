//! A CA for tests, and those who trust it.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use netanvil_certs::{
    Address, Ca, Details, Dir, Error, Lifetime, Places, PublicKey, Request, Scope,
};
use netanvil_serve::{Kind, Mark};
use rcgen::{BasicConstraints, Certificate, CertificateParams, DnType, IsCa, KeyPair};
use rustls::client::danger::ServerCertVerifier;
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{
    CertificateDer, CertificateRevocationListDer, PrivatePkcs8KeyDer, ServerName, UnixTime,
};
use rustls::server::WebPkiClientVerifier;
use rustls::{
    ClientConfig, ClientConnection, ConnectionCommon, RootCertStore, ServerConfig,
    ServerConnection, SideData,
};

pub const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// The time of all tests. It does not move, and is a whole second like the dates
/// in certificates. It is a little ahead, because what `openssl` makes is valid
/// from the real time on.
pub fn now() -> SystemTime {
    static NOW: LazyLock<SystemTime> = LazyLock::new(|| {
        let real = UNIX_EPOCH.elapsed().unwrap();
        UNIX_EPOCH + Duration::from_secs(real.as_secs() + 60 * 60)
    });
    *NOW
}

/// A machine with a CA, in a directory of its own.
pub struct Machine {
    pub tmp: tempfile::TempDir,
    pub dir: Dir,
}

impl Machine {
    pub fn new(scope: Scope, kinds: &[Kind]) -> Self {
        let machine = Self::empty();
        let ca = Ca::new(scope, now()).unwrap();
        machine.dir.init(&ca, kinds, now()).unwrap();
        machine
    }

    pub fn empty() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = dir(&tmp.path().join("certs"));
        Self { tmp, dir }
    }

    /// The certificate of the CA.
    pub fn trusted(&self) -> CertificateDer<'static> {
        certificate(&self.dir.trusted())
    }

    pub fn own(&self, kind: Kind) -> CertificateDer<'static> {
        certificate(&self.dir.certificate(kind))
    }

    /// The CA in the hands of somebody who does not use this program.
    pub fn stolen(&self) -> (Certificate, KeyPair) {
        stolen(&self.dir.of_ca())
    }

    /// A new directory with nothing but the certificate and the key of the CA, as
    /// somebody could have it who does not use this program.
    pub fn bare_ca(&self) -> PathBuf {
        let bare = self.tmp.path().join("bare");
        std::fs::create_dir(&bare).unwrap();
        for name in ["ca.crt", "ca.key"] {
            std::fs::copy(self.dir.of_ca().join(name), bare.join(name)).unwrap();
        }
        bare
    }

    /// Have a request signed. Returns where the certificate is.
    pub fn sign(
        &self,
        request: &str,
        mark: &str,
        lifetime: Option<Lifetime>,
    ) -> Result<PathBuf, Error> {
        let from = self.tmp.path().join("request.csr");
        std::fs::write(&from, request).unwrap();
        let request = Request::read(&from)?;
        let mark: Mark = mark.parse().unwrap();
        let name = format!("{}-{}.crt", mark.kind, mark.name);
        let ca = self.dir.ca()?;
        let certificate = ca.sign(mark, &request.addresses, &request.key, lifetime, now())?;
        let to = self.tmp.path().join(name);
        self.dir.issue(&ca, certificate, &to, now())?;
        Ok(to)
    }

    pub fn issued(&self) -> Vec<Details> {
        self.dir.issued().unwrap()
    }
}

/// The CA in this directory.
pub fn stolen(ca: &Path) -> (Certificate, KeyPair) {
    let key = std::fs::read(ca.join("ca.key")).unwrap();
    let key = PrivatePkcs8KeyDer::from_pem_slice(&key).unwrap();
    let key = KeyPair::try_from(&key).unwrap();
    let params = CertificateParams::from_ca_cert_der(&certificate(&ca.join("ca.crt"))).unwrap();
    (params.self_signed(&key).unwrap(), key)
}

/// Another CA that this one has signed.
pub fn ca_below(
    (ca, ca_key): &(Certificate, KeyPair),
    name: &str,
    change: impl FnOnce(&mut CertificateParams),
) -> (Certificate, KeyPair) {
    let mut below = CertificateParams::default();
    below.distinguished_name.push(DnType::CommonName, name);
    below.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    change(&mut below);
    let key = KeyPair::generate().unwrap();
    (below.signed_by(&key, ca, ca_key).unwrap(), key)
}

pub fn dir(path: &Path) -> Dir {
    let places = Places::new(Some(path.into())).unwrap();
    places.for_new_files().unwrap()
}

pub fn certificate(path: &Path) -> CertificateDer<'static> {
    CertificateDer::from_pem_file(path).unwrap()
}

/// A request for these addresses, in PEM form.
pub fn request(addresses: &[&str]) -> String {
    let machine = Machine::empty();
    let kind = match addresses.is_empty() {
        true => Kind::Leader,
        false => Kind::Agent,
    };
    let addresses: Vec<Address> = addresses.iter().map(|a| a.parse().unwrap()).collect();
    machine.dir.new_request(kind, &addresses).unwrap();
    std::fs::read_to_string(machine.dir.request(kind)).unwrap()
}

/// The key of somebody who has made a request.
pub fn some_key() -> PublicKey {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(&file, request(&[])).unwrap();
    Request::read(file.path()).unwrap().key
}

/// What a client that trusts this CA thinks of a server at this address.
pub fn server(
    ca: &CertificateDer<'static>,
    certificate: &CertificateDer,
    chain: &[CertificateDer],
    address: &str,
) -> Result<(), rustls::Error> {
    let name = ServerName::try_from(address.to_string()).unwrap();
    WebPkiServerVerifier::builder_with_provider(roots(ca), provider())
        .build()
        .unwrap()
        .verify_server_cert(certificate, chain, &name, &[], verified_at())
        .map(drop)
}

/// What a server that trusts this CA thinks of a client.
pub fn client(
    ca: &CertificateDer<'static>,
    certificate: &CertificateDer,
    chain: &[CertificateDer],
) -> Result<(), rustls::Error> {
    client_with_list(ca, certificate, chain, None)
}

pub fn client_with_list(
    ca: &CertificateDer<'static>,
    certificate: &CertificateDer,
    chain: &[CertificateDer],
    list: Option<CertificateRevocationListDer<'static>>,
) -> Result<(), rustls::Error> {
    WebPkiClientVerifier::builder_with_provider(roots(ca), provider())
        .with_crls(list)
        .build()
        .unwrap()
        .verify_client_cert(certificate, chain, verified_at())
        .map(drop)
}

fn verified_at() -> UnixTime {
    UnixTime::since_unix_epoch(now().duration_since(UNIX_EPOCH).unwrap())
}

pub fn roots(ca: &CertificateDer<'static>) -> Arc<RootCertStore> {
    let mut roots = RootCertStore::empty();
    roots.add(ca.clone()).unwrap();
    Arc::new(roots)
}

#[allow(deprecated)]
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Both ends of a connection without a network.
pub struct Connected {
    pub client: ClientConnection,
    pub server: ServerConnection,
}

/// Connect to a server that should be at this address. The error is that of the
/// side that has refused the other one.
pub fn connect(
    client: &Arc<ClientConfig>,
    server: &Arc<ServerConfig>,
    address: &str,
) -> Result<Connected, String> {
    let address = ServerName::try_from(address.to_string()).unwrap();
    let mut client = ClientConnection::new(client.clone(), address).unwrap();
    let mut server = ServerConnection::new(server.clone()).unwrap();
    while client.wants_write() || server.wants_write() {
        transfer(&mut client, &mut server).map_err(|e| format!("server: {e}"))?;
        transfer(&mut server, &mut client).map_err(|e| format!("client: {e}"))?;
    }
    assert!(!client.is_handshaking() && !server.is_handshaking());
    // It is really possible to talk.
    client.writer().write_all(b"hello").unwrap();
    transfer(&mut client, &mut server).unwrap();
    let mut heard = [0; 5];
    server.reader().read_exact(&mut heard).unwrap();
    assert_eq!(&heard, b"hello");
    Ok(Connected { client, server })
}

/// Give what one side has to say to the other one.
pub fn transfer<A: SideData, B: SideData>(
    from: &mut ConnectionCommon<A>,
    to: &mut ConnectionCommon<B>,
) -> Result<(), rustls::Error> {
    let mut sent = Vec::new();
    while from.wants_write() {
        from.write_tls(&mut sent).unwrap();
    }
    let mut sent = &sent[..];
    while !sent.is_empty() {
        to.read_tls(&mut sent).unwrap();
        to.process_new_packets()?;
    }
    Ok(())
}

pub fn openssl(args: &[&str]) -> Output {
    Command::new("openssl").args(args).output().unwrap()
}

/// All that is in a directory: content of the files, and the mode of each.
pub fn contents(dir: &Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    let mut all = BTreeMap::new();
    let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o7777;
    let mut open = vec![dir.to_path_buf()];
    while let Some(dir) = open.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                open.push(path.clone());
            }
            let content = std::fs::read(&path).unwrap_or_default();
            all.insert(path.clone(), (mode(&path), content));
        }
        all.insert(dir.clone(), (mode(&dir), Vec::new()));
    }
    all
}

/// What `openssl` thinks of a certificate, at the time of the tests.
pub fn openssl_verify(ca: &Path, certificate: &Path, more: &[&str]) -> Result<(), String> {
    openssl_verify_loosely(ca, certificate, &[&["-x509_strict"], more].concat())
}

/// The same for a CA that does not say what its key is for.
pub fn openssl_verify_loosely(ca: &Path, certificate: &Path, more: &[&str]) -> Result<(), String> {
    let time = verified_at().as_secs().to_string();
    let (ca, certificate) = (ca.to_str().unwrap(), certificate.to_str().unwrap());
    let args = ["verify", "-attime", &time, "-CAfile", ca];
    let output = openssl(&[&args, more, &[certificate]].concat());
    match output.status.success() {
        true => Ok(()),
        false => Err(String::from_utf8_lossy(&output.stderr).into_owned()),
    }
}
