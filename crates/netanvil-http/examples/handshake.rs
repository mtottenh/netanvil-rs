//! PROTOTYPE: CPU time that a client needs for a TLS handshake, in memory, without sockets.
//! usage: handshake <seconds for each kind>
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Hands over everything that one side has to say. Returns the time that the reading side took.
fn carry(from: &mut impl std::ops::DerefMut<Target = impl Side>, to: &mut impl std::ops::DerefMut<Target = impl Side>) -> (Duration, Duration) {
    let mut wire = Vec::with_capacity(8192);
    let t = Instant::now();
    while from.wants_out() { from.out(&mut wire); }
    let wrote = t.elapsed();
    let t = Instant::now();
    let mut rest = &wire[..];
    while !rest.is_empty() { to.take(&mut rest); }
    (wrote, t.elapsed())
}
trait Side { fn wants_out(&self) -> bool; fn out(&mut self, w: &mut Vec<u8>); fn take(&mut self, r: &mut &[u8]); }
impl Side for ClientConnection {
    fn wants_out(&self) -> bool { self.wants_write() }
    fn out(&mut self, w: &mut Vec<u8>) { self.write_tls(w).unwrap(); }
    fn take(&mut self, r: &mut &[u8]) { self.read_tls(r).unwrap(); self.process_new_packets().unwrap(); }
}
impl Side for ServerConnection {
    fn wants_out(&self) -> bool { self.wants_write() }
    fn out(&mut self, w: &mut Vec<u8>) { self.write_tls(w).unwrap(); }
    fn take(&mut self, r: &mut &[u8]) { self.read_tls(r).unwrap(); self.process_new_packets().unwrap(); }
}

fn main() {
    let secs: f64 = std::env::args().nth(1).map_or(2.0, |s| s.parse().unwrap());
    // A chain as on the public web: root, intermediate, server.
    let mut ca = rcgen::CertificateParams::default();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let (root_key, mid_key, key) = (rcgen::KeyPair::generate().unwrap(), rcgen::KeyPair::generate().unwrap(), rcgen::KeyPair::generate().unwrap());
    let mut root_params = ca.clone();
    root_params.distinguished_name.push(rcgen::DnType::CommonName, "root");
    let root = root_params.self_signed(&root_key).unwrap();
    let mut mid_params = ca;
    mid_params.distinguished_name.push(rcgen::DnType::CommonName, "intermediate");
    let mid = mid_params.signed_by(&mid_key, &root, &root_key).unwrap();
    let leaf = rcgen::CertificateParams::new(vec!["shop.test".to_string()]).unwrap().signed_by(&key, &mid, &mid_key).unwrap();
    let chain: Vec<CertificateDer> = vec![leaf.der().clone(), mid.der().clone()];
    let mut roots = RootCertStore::empty();
    roots.add(root.der().clone()).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    // A server of this library prefers P-384, whatever the client's order is. With X25519 only, it does what OpenSSL does: it takes the client's key share.
    let server = |provider: &Arc<rustls::crypto::CryptoProvider>| Arc::new(ServerConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions().unwrap().with_no_client_auth()
        .with_single_cert(chain.clone(), PrivatePkcs8KeyDer::from(key.serialize_der()).into()).unwrap());
    let mut like_browsers = rustls::crypto::ring::default_provider();
    use rustls::crypto::ring::kx_group::{SECP256R1, SECP384R1, X25519};
    like_browsers.kx_groups = vec![X25519, SECP256R1, SECP384R1];
    let (as_today, like_browsers) = (provider, Arc::new(like_browsers));
    for (name, verify, resume, provider) in [("as today, full, certificate checked", true, false, &as_today), ("as today, full, certificate not checked", false, false, &as_today), ("as today, resumed", true, true, &as_today),
        ("X25519 first, full, certificate checked", true, false, &like_browsers), ("X25519 first, full, certificate not checked", false, false, &like_browsers), ("X25519 first, resumed", true, true, &like_browsers)] {
        let mut its = rustls::crypto::CryptoProvider::clone(provider);
        its.kx_groups.truncate(1);
        let server = server(&Arc::new(its));
        let mut client = if verify {
            ClientConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions().unwrap().with_root_certificates(roots.clone()).with_no_client_auth()
        } else {
            ClientConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions().unwrap().dangerous().with_custom_certificate_verifier(Arc::new(NoCheck(provider.clone()))).with_no_client_auth()
        };
        if !resume { client.resumption = rustls::client::Resumption::disabled(); }
        let client = Arc::new(client);
        let (mut spent, mut each, started) = (Duration::ZERO, Vec::new(), Instant::now());
        let (mut theirs, mut group) = (Duration::ZERO, None);
        let mut kind = None;
        while started.elapsed().as_secs_f64() < secs {
            let t = Instant::now();
            let mut c = ClientConnection::new(client.clone(), ServerName::try_from("shop.test").unwrap()).unwrap();
            let mut mine = t.elapsed();
            let mut s = ServerConnection::new(server.clone()).unwrap();
            let whole = Instant::now();
            let before = mine;
            while c.is_handshaking() || s.is_handshaking() || c.wants_write() || s.wants_write() {
                mine += carry(&mut &mut c, &mut &mut s).0;
                mine += carry(&mut &mut s, &mut &mut c).1;
            }
            kind = c.handshake_kind();
            theirs += whole.elapsed() - (mine - before);
            group = c.negotiated_key_exchange_group().map(|g| g.name());
            each.push(mine); spent += mine;
        }
        each.sort();
        println!("{name}: {:?}, {:?}, {} handshakes, server {:.0} us on average, client {:.0} us on average, {:.0} us in the middle", kind.unwrap(), group.unwrap(), each.len(), theirs.as_secs_f64() * 1e6 / each.len() as f64, spent.as_secs_f64() * 1e6 / each.len() as f64, each[each.len() / 2].as_secs_f64() * 1e6);
    }
}

#[derive(Debug)]
struct NoCheck(Arc<rustls::crypto::CryptoProvider>);
impl rustls::client::danger::ServerCertVerifier for NoCheck {
    fn verify_server_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: rustls::pki_types::UnixTime) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> { Ok(rustls::client::danger::ServerCertVerified::assertion()) }
    fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> { rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms) }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> { rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms) }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> { self.0.signature_verification_algorithms.supported_schemes() }
}
