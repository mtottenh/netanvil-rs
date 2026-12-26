//! Who can log in at a leader, and what that is good for, with real handshakes but without
//! a network.

mod common;

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use netanvil_certs::{
    Clock, Files, Fingerprint, Id, LeaderCa, LeaderFiles, Lifetime, Login, LoginDir, NewKey,
    Notice, Request, Scope, UserCa, Visitor,
};
use netanvil_serve::{timestamp, ClientTls, Kind, Mark, ServerTls, LOGIN_PROTOCOL};
use rcgen::{Certificate, CertificateParams, ExtendedKeyUsagePurpose, KeyPair, SanType};
use rustls::client::Resumption;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use rustls::server::ServerSessionMemoryCache;
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::version::TLS12;
use rustls::{ClientConfig, HandshakeKind, ServerConfig};
use tracing::Level;

/// How long the certificate of a leader is good for its users.
fn life() -> Duration {
    Lifetime::longest(Kind::Server).as_duration()
}

/// A leader daemon and those who use it. The clock stands still unless a test turns it.
struct Leader {
    machine: Machine,
    /// Seconds since the start.
    passed: Arc<AtomicU64>,
}

impl Leader {
    fn new() -> Self {
        let leader = Self {
            machine: Machine::new(Scope::Cluster, Kind::ALL),
            passed: Arc::default(),
        };
        UserCa::open(&leader.users(), now()).unwrap();
        leader
    }

    fn clock(&self) -> Clock {
        let passed = self.passed.clone();
        Clock::new(move || now() + Duration::from_secs(passed.load(Ordering::Relaxed)))
    }

    fn wait(&self, time: Duration) {
        self.passed.fetch_add(time.as_secs(), Ordering::Relaxed);
    }

    fn users(&self) -> PathBuf {
        self.machine.tmp.path().join(UserCa::DIR)
    }

    fn files(&self) -> Arc<LeaderFiles> {
        let files = self.machine.dir.files(Kind::Server);
        files.leader(&self.users(), self.clock()).unwrap()
    }

    fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(&self.machine.trusted())
    }

    /// Somebody who knows the CA by its fingerprint.
    fn visitor(&self) -> Visitor {
        self.visitor_with(LeaderCa::Fingerprint(self.fingerprint()))
    }

    fn visitor_with(&self, ca: LeaderCa) -> Visitor {
        Visitor::new(ca, self.clock())
    }

    /// The files of somebody who has logged in as this.
    fn log_in(&self, kind: Kind) -> Files {
        self.log_in_to(&format!("login-{kind}"), kind)
    }

    /// The same if a login before that has left something there.
    fn log_in_to(&self, dir: &str, kind: Kind) -> Files {
        let users = UserCa::open(&self.users(), now()).unwrap();
        let key = NewKey::new().unwrap();
        let request = Request::from_pem(key.request().unwrap().as_bytes()).unwrap();
        let login = Login {
            user: Id::new().unwrap(),
            proof: Fingerprint::of(b"a proof"),
        };
        let mark: Mark = format!("netanvil:{kind}:ann").parse().unwrap();
        let certificate = users.sign(mark, login, &request.key, None, self.clock().now());
        let certificate = certificate.unwrap().record(|_| Ok::<_, ()>(())).unwrap();
        let dir = LoginDir::at(self.machine.tmp.path().join(dir));
        let ca = fs::read_to_string(self.machine.dir.trusted()).unwrap();
        dir.store(key, &certificate, &ca, String::new()).unwrap();
        dir.files()
    }

    /// A client with these files, for a service of this kind.
    fn client(&self, files: &Files, kind: Kind, server: Kind) -> Arc<ClientConfig> {
        files.client(kind, server, self.clock()).unwrap().config()
    }
}

/// How a visitor is received, and the error of the side that refuses the other one.
fn visit(visitor: &Visitor, door: &Arc<ServerConfig>) -> Result<Connected, String> {
    connect(&visitor.config(), door, "localhost")
}

fn refusal(visitor: &Visitor, door: &Arc<ServerConfig>) -> String {
    visit(visitor, door).err().expect("this must not work")
}

fn chain(connected: &Connected) -> Vec<CertificateDer<'static>> {
    connected.server.peer_certificates().unwrap().to_vec()
}

fn texts(notices: &[Notice]) -> Vec<(Level, &str)> {
    let texts = notices.iter().map(|n| (n.level, n.text.as_str()));
    texts.collect()
}

#[test]
fn a_fingerprint_is_enough_to_recognise_a_leader() {
    let leader = Leader::new();
    let door = leader.files().door();
    let ca = LeaderCa::read(&leader.machine.dir.trusted()).unwrap();
    for visitor in [leader.visitor(), leader.visitor_with(ca)] {
        assert_eq!(visitor.ca(), "");
        let connected = visit(&visitor, &door).unwrap();
        // Nobody has asked for a certificate.
        assert_eq!(connected.server.peer_certificates(), None);
        let protocols = [
            connected.client.alpn_protocol(),
            connected.server.alpn_protocol(),
        ];
        assert_eq!(protocols, [Some(LOGIN_PROTOCOL); 2]);
        let connections = [
            netanvil_serve::connection(&connected.client).unwrap(),
            netanvil_serve::connection(&connected.server).unwrap(),
        ];
        assert_eq!(connections[0], connections[1]);
        // From now on, he can trust it.
        let ca = CertificateDer::from_pem_slice(visitor.ca().as_bytes()).unwrap();
        assert_eq!(ca, leader.machine.trusted());
    }
}

#[test]
fn nobody_logs_in_at_somebody_else() {
    let leader = Leader::new();
    let door = leader.files().door();
    let other = Leader::new();

    let error = refusal(&other.visitor(), &door);
    let expected = format!("no CA with the fingerprint {}", other.fingerprint());
    assert!(error.contains(&expected), "{error}");
    let ca = LeaderCa::read(&other.machine.dir.trusted()).unwrap();
    let error = refusal(&other.visitor_with(ca), &door);
    assert!(error.contains("another CA has signed"), "{error}");

    // The right CA, but it has signed for another address.
    let visitor = leader.visitor();
    let error = connect(&visitor.config(), &door, "leader.example");
    let error = error.err().unwrap();
    assert!(error.contains("leader.example"), "{error}");
    assert_eq!(visitor.ca(), "", "somebody would store it");
}

/// The leader's door with another certificate or key.
fn posing_as_leader(
    door: &ServerConfig,
    chain: Vec<CertificateDer<'static>>,
    key: &Files,
) -> Arc<ServerConfig> {
    let mut config = door.clone();
    config.cert_resolver = shows(config.crypto_provider(), chain, key);
    config.into()
}

/// Shows these certificates with this key. Nobody checks here whether they belong together.
fn shows(
    provider: &CryptoProvider,
    chain: Vec<CertificateDer<'static>>,
    key: &Files,
) -> Arc<SingleCertAndKey> {
    let key = PemObject::from_pem_file(&key.key).unwrap();
    let key = provider.key_provider.load_private_key(key).unwrap();
    Arc::new(CertifiedKey::new(chain, key).into())
}

#[test]
fn whoever_only_shows_the_right_certificates_is_not_the_leader() {
    let leader = Leader::new();
    let door = leader.files().door();
    let (dir, ca) = (&leader.machine.dir, leader.machine.trusted());
    let own = leader.machine.own(Kind::Server);
    let thief = Machine::new(Scope::Cluster, Kind::ALL);
    let of_thief = thief.dir.files(Kind::Server);
    let shown = vec![own, ca.clone()];
    let original = posing_as_leader(&door, shown.clone(), &dir.files(Kind::Server));
    visit(&leader.visitor(), &original).unwrap();

    // Another key.
    let error = refusal(
        &leader.visitor(),
        &posing_as_leader(&door, shown, &of_thief),
    );
    assert!(error.contains("BadSignature"), "{error}");
    // Another certificate, beside a CA that has nothing to do with it.
    let shown = vec![thief.own(Kind::Server), ca.clone()];
    let error = refusal(
        &leader.visitor(),
        &posing_as_leader(&door, shown, &of_thief),
    );
    assert!(error.contains("another CA has signed"), "{error}");
    // Somebody else of the same cluster.
    for (kind, reason) in [(Kind::Agent, "agent"), (Kind::Leader, "leader")] {
        let shown = vec![leader.machine.own(kind), ca.clone()];
        let posing = posing_as_leader(&door, shown, &dir.files(kind));
        let error = refusal(&leader.visitor(), &posing);
        assert!(error.contains(reason), "{error}");
    }
}

#[test]
fn a_leader_whose_certificate_has_ended_is_not_believed() {
    let leader = Leader::new();
    let door = leader.files().door();
    leader.wait(life() + DAY);
    let error = refusal(&leader.visitor(), &door);
    assert!(error.contains("was valid until"), "{error}");
    let here = format!(", and here it is {}. ", timestamp(leader.clock().now()));
    assert!(error.contains(&here), "{error}");
    // Somebody whose clock is wrong.
    let past = Clock::new(|| now() - DAY);
    let visitor = Visitor::new(LeaderCa::Fingerprint(leader.fingerprint()), past);
    let error = refusal(&visitor, &door);
    assert!(error.contains("Check the clock"), "{error}");
}

/// Older versions have no value that belongs to one connection only.
#[test]
fn nobody_logs_in_with_an_old_version_of_tls() {
    let leader = Leader::new();
    let door = leader.files().door();
    let config = leader.visitor().config();
    let provider = config.crypto_provider().clone();
    let mut old = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS12])
        .unwrap()
        .with_root_certificates(roots(&leader.machine.trusted()))
        .with_no_client_auth();
    old.alpn_protocols = config.alpn_protocols.clone();
    let error = connect(&Arc::new(old), &door, "localhost").err().unwrap();
    assert!(error.contains("server: "), "{error}");

    // Nor does a visitor accept one, whatever the leader is.
    let mut old = ServerConfig::builder_with_provider(door.crypto_provider().clone())
        .with_protocol_versions(&[&TLS12])
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(door.cert_resolver.clone());
    old.alpn_protocols = door.alpn_protocols.clone();
    let error = refusal(&leader.visitor(), &old.into());
    assert!(error.contains("server: "), "{error}");
}

/// In a company, there can be other CAs between the one that people know and the leader. That
/// one comes along as well, and does not count as one of those.
#[test]
fn a_leader_can_be_some_cas_below_the_one_that_people_know() {
    let leader = Leader::new();
    let dir = &leader.machine.dir;
    let known = leader.machine.trusted();
    let key = fs::read_to_string(dir.key(Kind::Server)).unwrap();
    let key = KeyPair::from_pem(&key).unwrap();
    let signed_by = |(ca, ca_key): &(Certificate, KeyPair)| {
        let mut own = CertificateParams::new(["localhost".into()]).unwrap();
        let mark = "netanvil:server:x".try_into().unwrap();
        own.subject_alt_names.push(SanType::URI(mark));
        own.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        own.signed_by(&key, ca, ca_key).unwrap()
    };
    let mut above = leader.machine.stolen();
    let (mut between, mut between_pem) = (Vec::new(), String::new());
    for number in 1..=3 {
        above = ca_below(&above, &format!("ca{number}"), |_| {});
        between.insert(0, above.0.der().clone());
        between_pem.insert_str(0, &above.0.pem());
        let own = signed_by(&above).pem() + &between_pem;
        fs::write(dir.certificate(Kind::Server), own).unwrap();
        let door = leader.files().door();
        let ca = LeaderCa::read(&dir.trusted()).unwrap();
        for visitor in [leader.visitor(), leader.visitor_with(ca)] {
            visit(&visitor, &door).unwrap();
            let ca = CertificateDer::from_pem_slice(visitor.ca().as_bytes()).unwrap();
            assert_eq!(ca, known);
        }
    }
    // No leader starts with one more than that. Their number comes first, even for somebody
    // who knows another CA.
    let last = ca_below(&above, "ca4", |_| {});
    let own = [signed_by(&last), last.0].map(CertificateDer::from);
    let another = LeaderCa::Fingerprint(Fingerprint::of(b"another CA"));
    let shown = [&own[..], &between, &[known]].concat();
    let door = posing_as_leader(&leader.files().door(), shown, &dir.files(Kind::Server));
    let reason = "4 other certificates come with it, and no more than 3 are accepted";
    for visitor in [leader.visitor(), leader.visitor_with(another)] {
        let error = refusal(&visitor, &door);
        assert!(error.contains(reason), "{error}");
    }
}

/// The administrator has renewed the CA.
#[test]
fn a_visitor_gets_the_renewed_ca() {
    let leader = Leader::new();
    let old = LeaderCa::read(&leader.machine.dir.trusted()).unwrap();
    let before = leader.machine.trusted();
    let dir = &leader.machine.dir;
    // Some programs put it into the file of the certificate as well.
    let own = dir.certificate(Kind::Server);
    let with_ca = [&own, &dir.trusted()].map(|path| fs::read_to_string(path).unwrap());
    fs::write(&own, with_ca.concat()).unwrap();
    let renewed = dir.ca().unwrap().renewed(now() + DAY).unwrap();
    dir.renew_ca(&renewed).unwrap();
    let after = leader.machine.trusted();
    assert_ne!(before, after);
    leader.wait(2 * DAY);
    let door = leader.files().door();
    let visitor = leader.visitor_with(old);
    visit(&visitor, &door).unwrap();
    let ca = CertificateDer::from_pem_slice(visitor.ca().as_bytes()).unwrap();
    assert_eq!(ca, after);
}

/// Nobody recognises a leader by it any more. Whoever has the old key could renew the CA as
/// well.
#[test]
fn a_ca_that_has_ended_is_of_no_use() {
    let leader = Leader::new();
    let dir = &leader.machine.dir;
    let old = LeaderCa::read(&dir.trusted()).unwrap();
    leader.wait(Lifetime::CA.as_duration() + DAY);
    let time = leader.clock().now();
    let renewed = dir.ca().unwrap().renewed(time).unwrap();
    dir.renew_ca(&renewed).unwrap();
    dir.renew_here(&renewed, Kind::Server, None, time).unwrap();
    let door = leader.files().door();
    let error = refusal(&leader.visitor_with(old), &door);
    for part in [
        "the CA by which you would recognise it was valid until",
        "ask its administrator for the fingerprint of the renewed CA",
    ] {
        assert!(error.contains(part), "{error}");
    }
    visit(&leader.visitor(), &door).unwrap();
}

/// Somebody can have the key of the leader without that of the CA.
#[test]
fn a_leader_cannot_name_another_ca() {
    let leader = Leader::new();
    let (dir, ca) = (&leader.machine.dir, leader.machine.trusted());
    let other = Machine::new(Scope::Cluster, &[Kind::Agent]);
    let longer = other.dir.ca().unwrap().renewed(now() + DAY).unwrap();
    other.dir.renew_ca(&longer).unwrap();
    let mut same_name = CertificateParams::from_ca_cert_der(&ca).unwrap();
    same_name.not_after = rcgen::date_time_ymd(4000, 1, 1);
    let same_name = same_name.self_signed(&KeyPair::generate().unwrap());
    let shown = vec![
        leader.machine.own(Kind::Server),
        ca.clone(),
        other.trusted(),
        same_name.unwrap().der().clone(),
    ];
    let door = posing_as_leader(&leader.files().door(), shown, &dir.files(Kind::Server));
    for known in [
        LeaderCa::Fingerprint(leader.fingerprint()),
        LeaderCa::read(&dir.trusted()).unwrap(),
    ] {
        let visitor = leader.visitor_with(known);
        visit(&visitor, &door).unwrap();
        let stored = CertificateDer::from_pem_slice(visitor.ca().as_bytes()).unwrap();
        assert_eq!(stored, ca);
    }
}

/// Only those who have logged in, whatever the cluster says about somebody.
#[test]
fn a_leader_only_believes_those_who_have_logged_in() {
    let leader = Leader::new();
    let files = leader.files();
    for kind in [Kind::Operator, Kind::Submitter, Kind::Metrics] {
        let ann = leader.log_in(kind);
        let ann = leader.client(&ann, kind, Kind::Server);
        let connected = connect(&ann, &files.config(), "localhost").unwrap();
        let details = files.check(&chain(&connected)).unwrap();
        assert_eq!(details.mark.to_string(), format!("netanvil:{kind}:ann"));
        assert_eq!(details.login.unwrap().proof, Fingerprint::of(b"a proof"));

        let of_cluster = leader.machine.dir.files(kind);
        let of_cluster = leader.client(&of_cluster, kind, Kind::Server);
        let error = connect(&of_cluster, &files.config(), "localhost");
        let error = error.err().unwrap();
        assert!(error.starts_with("server: "), "{error}");
    }
    assert!(files.check(&[]).is_err());
    let own = leader.machine.own(Kind::Operator);
    assert!(files.check(&[own]).is_err());
}

/// The same as at every other service.
#[test]
fn a_user_brings_along_a_few_others_at_most() {
    let leader = Leader::new();
    let (files, ann) = (leader.files(), leader.log_in(Kind::Operator));
    let config = leader.client(&ann, Kind::Operator, Kind::Server);
    for (number, is_accepted) in [(3, true), (4, false)] {
        let others = vec![leader.machine.trusted(); number];
        let shown = [&[certificate(&ann.certificate)], &others[..]].concat();
        let mut config = ClientConfig::clone(&config);
        config.client_auth_cert_resolver = shows(config.crypto_provider(), shown, &ann);
        match connect(&config.into(), &files.config(), "localhost") {
            Ok(connected) => {
                files.check(&chain(&connected)).unwrap();
                assert!(is_accepted);
            }
            Err(error) => {
                assert!(!is_accepted, "{error}");
                assert!(error.contains("4 other certificates come"), "{error}");
            }
        }
    }
}

/// So the key of the CA for users is worth nothing at an agent, or where a test is watched.
#[test]
fn nobody_else_believes_those_who_have_logged_in() {
    let leader = Leader::new();
    let files = leader.log_in(Kind::Operator);
    for kind in [Kind::Agent, Kind::Server] {
        let service = leader.machine.dir.files(kind);
        let service = service.server(kind, leader.clock()).unwrap();
        let ann = leader.client(&files, Kind::Operator, kind);
        let error = connect(&ann, &service.config(), "localhost").err().unwrap();
        assert!(error.starts_with("server: "), "{error}");
        assert!(service.check(&[certificate(&files.certificate)]).is_err());
    }
}

/// Then anybody who controls the machine of the leader could control its agents.
#[test]
fn a_cluster_does_not_trust_a_ca_for_users() {
    let leader = Leader::new();
    let of_users = fs::read(leader.users().join("ca.crt")).unwrap();
    let dir = &leader.machine.dir;
    let of_cluster = fs::read(dir.trusted()).unwrap();
    for cas in [of_users.clone(), [of_cluster, of_users].concat()] {
        fs::write(dir.trusted(), &cas).unwrap();
        for kind in [Kind::Agent, Kind::Server] {
            let error = dir.files(kind).server(kind, leader.clock());
            let error = error.err().unwrap().to_string();
            assert!(error.contains("only for the users of a leader"), "{error}");
        }
        let error = dir
            .files(Kind::Leader)
            .client(Kind::Leader, Kind::Agent, leader.clock());
        let error = error.err().unwrap().to_string();
        assert!(error.contains("only for the users of a leader"), "{error}");
        let from = leader.machine.tmp.path().join("cas.crt");
        fs::write(&from, &cas).unwrap();
        let error = Machine::empty().dir.delivery(&[from], now());
        let error = error.err().unwrap().to_string();
        assert!(error.contains("only for the users of a leader"), "{error}");
    }

    // Nor does a leader believe its cluster by mistake.
    let other = Leader::new();
    let ca = other.machine.dir.of_ca().join("ca.crt");
    fs::copy(ca, other.users().join("ca.crt")).unwrap();
    let error = other.machine.dir.files(Kind::Server);
    let error = error.leader(&other.users(), other.clock());
    let error = error.err().unwrap().to_string();
    assert!(error.contains("not a CA for the users"), "{error}");
}

/// A program can run longer than a login lasts, and the next one can have another role.
#[test]
fn a_program_goes_on_with_the_next_login() {
    const HOUR: Duration = Duration::from_secs(60 * 60);
    let leader = Leader::new();
    let api = leader.files();
    let files = leader.log_in_to("my login", Kind::Viewer);
    let start = |kind| files.client(kind, Kind::Server, leader.clock());
    let client = start(Kind::Viewer).unwrap();
    let is_served = || connect(&client.config(), &api.config(), "localhost").is_ok();
    // That the leader's CA has not signed it and has brought no list is nothing to worry about.
    assert_eq!(client.refresh(), Vec::new());
    assert!(is_served());

    let dir = files.key.parent().unwrap().display();
    let again = format!("To log in again: netanvil-cli login --out '{dir}'");
    for (level, text) in [
        (Level::WARN, "is only valid until"),
        (Level::ERROR, "nobody accepts it any more"),
    ] {
        leader.wait(17 * HOUR);
        let notices = client.refresh();
        let [notice] = &notices[..] else {
            panic!("{notices:?}")
        };
        assert_eq!(notice.level, level, "{notices:?}");
        assert!(notice.text.contains(text), "{notices:?}");
        assert!(notice.text.ends_with(&again), "{notices:?}");
        assert!(client.lasts(24 * HOUR).unwrap_err().contains(&again));
    }
    assert!(!is_served());
    let error = start(Kind::Viewer).err().unwrap().to_string();
    assert!(error.ends_with(": log in again"), "{error}");

    leader.log_in_to("my login", Kind::Operator);
    let notices = client.refresh();
    let [(Level::INFO, text)] = texts(&notices)[..] else {
        panic!("{notices:?}")
    };
    assert!(text.starts_with("from now on, uses the new"), "{text}");
    assert!(is_served());
    // Not everything can become of somebody who logs in.
    let error = start(Kind::Leader).err().unwrap().to_string();
    let expected = "is of kind operator (ann), but has to be one of kind leader";
    assert!(error.contains(expected), "{error}");
}

#[test]
fn a_new_ca_for_users_ends_all_logins() {
    let leader = Leader::new();
    let files = leader.files();
    let connect_as = |ann: &Files| {
        let ann = leader.client(ann, Kind::Operator, Kind::Server);
        connect(&ann, &files.config(), "localhost")
    };
    let ann = leader.log_in(Kind::Operator);
    let shown = chain(&connect_as(&ann).unwrap());
    assert_eq!(texts(&files.refresh()), []);

    let before = files.door();
    UserCa::reset(&leader.users(), now()).unwrap();
    assert!(files.check(&shown).is_ok(), "nobody has looked yet");
    let notices = files.refresh();
    let [(Level::WARN, text)] = texts(&notices)[..] else {
        panic!("{notices:?}");
    };
    assert!(text.contains("everybody has to log in"), "{text}");
    // Also on a connection that is open.
    let error = files.check(&shown).unwrap_err();
    assert!(error.contains("does not trust the CA"), "{error}");
    assert!(connect_as(&ann).is_err());
    let ann = leader.log_in(Kind::Operator);
    assert!(files.check(&chain(&connect_as(&ann).unwrap())).is_ok());
    // Whoever logs in does not notice.
    assert!(Arc::ptr_eq(&before, &files.door()));
    // The old one is gone, and nothing is left of it.
    let modes: Vec<_> = contents(&leader.users()).into_keys().collect();
    assert_eq!(modes.len(), 3, "{modes:?}");
    let left = fs::read_dir(leader.machine.tmp.path()).unwrap();
    let left = left.map(|entry| entry.unwrap().file_name().into_string().unwrap());
    let left: Vec<_> = left.filter(|name| name.starts_with('.')).collect();
    assert_eq!(left, [""; 0]);
}

#[test]
fn a_damaged_ca_for_users_changes_nothing_and_is_reported() {
    let leader = Leader::new();
    let files = leader.files();
    let ann = leader.log_in(Kind::Operator);
    let shown = [certificate(&ann.certificate)];
    let path = leader.users().join("ca.crt");
    let good = fs::read(&path).unwrap();
    fs::write(&path, &good[..good.len() / 2]).unwrap();
    // Somebody may be replacing it just now.
    assert_eq!(texts(&files.refresh()), []);
    let notices = files.refresh();
    let [(Level::ERROR, text)] = texts(&notices)[..] else {
        panic!("{notices:?}");
    };
    assert!(text.contains(leader.users().to_str().unwrap()), "{text}");
    assert!(files.check(&shown).is_ok());
    fs::write(&path, good).unwrap();
    files.refresh();
    assert!(files.check(&shown).is_ok());

    fs::remove_dir_all(leader.users()).unwrap();
    let error = leader.machine.dir.files(Kind::Server);
    let error = error.leader(&leader.users(), leader.clock());
    assert!(error.is_err(), "nobody could use it");
}

/// Whoever can put a CA there would be every user of this leader.
#[test]
fn a_ca_for_users_does_not_count_where_others_can_write() {
    let leader = Leader::new();
    let files = leader.files();
    let place = leader.users();
    let shown = |files: &Files| [certificate(&files.certificate)];
    let ann = shown(&leader.log_in(Kind::Operator));
    let (good, open_to_all) = (place.join("ca.crt"), Permissions::from_mode(0o777));
    let their = leader.machine.tmp.path().join("their-ca");
    UserCa::open(&their, now()).unwrap();
    fs::set_permissions(&place, open_to_all).unwrap();
    fs::copy(their.join("ca.crt"), &good).unwrap();
    for _ in 0..3 {
        for notice in files.refresh() {
            assert_eq!(notice.level, Level::ERROR, "{notice:?}");
            assert!(notice.text.contains("others can replace"), "{notice:?}");
        }
        assert!(files.check(&ann).is_ok());
    }
    let start = leader.machine.dir.files(Kind::Server);
    assert!(start.leader(&place, leader.clock()).is_err());

    // It is not about that CA.
    fs::set_permissions(&place, Permissions::from_mode(0o700)).unwrap();
    assert_eq!(files.refresh().len(), 1);
    assert!(files.check(&ann).is_err());
}

/// The leader has not seen anything of the client then that would be worth something, nor the
/// other way round. One side is enough for that.
#[test]
fn no_login_goes_on_from_an_earlier_one() {
    let leader = Leader::new();
    let files = leader.files();
    let ours = (leader.visitor().config(), files.door());
    let mut client = ClientConfig::clone(&ours.0);
    client.resumption = Resumption::in_memory_sessions(8);
    let mut server = ServerConfig::clone(&ours.1);
    server.session_storage = ServerSessionMemoryCache::new(8);
    server.send_tls13_tickets = 1;
    let others = (Arc::new(client), Arc::new(server));
    for (client, server, last) in [
        (&ours.0, &others.1, HandshakeKind::Full),
        (&others.0, &ours.1, HandshakeKind::Full),
        // It is possible.
        (&others.0, &others.1, HandshakeKind::Resumed),
    ] {
        connect(client, server, "localhost").unwrap();
        let again = connect(client, server, "localhost").unwrap();
        assert_eq!(again.server.handshake_kind(), Some(last));
    }
}

#[test]
fn a_renewed_certificate_is_shown_to_everybody() {
    let leader = Leader::new();
    let files = leader.files();
    let ann = leader.log_in(Kind::Operator);
    let ann = leader.client(&ann, Kind::Operator, Kind::Server);
    let shown = || {
        let visitor = visit(&leader.visitor(), &files.door()).unwrap();
        let ann = connect(&ann, &files.config(), "localhost").unwrap();
        [visitor, ann].map(|connected| connected.client.peer_certificates().unwrap()[0].clone())
    };
    let before = leader.machine.own(Kind::Server);
    assert_eq!(shown(), [before.clone(), before.clone()]);
    let dir = &leader.machine.dir;
    let ca = dir.ca().unwrap();
    dir.renew_here(&ca, Kind::Server, None, now()).unwrap();
    files.refresh();
    let after = leader.machine.own(Kind::Server);
    assert_ne!(after, before);
    assert_eq!(shown(), [after.clone(), after]);
}

/// A leader is told when its certificate ends, but nothing about clients of its cluster,
/// which it does not have.
#[test]
fn a_leader_is_warned_before_its_certificate_ends() {
    let leader = Leader::new();
    let files = leader.files();
    // Nobody says that no certificate of the cluster can be revoked here. The part of the
    // program that talks to the agents looks after this file.
    let lists = leader.machine.dir.revoked();
    fs::remove_file(&lists).unwrap();
    assert_eq!(texts(&files.refresh()), []);
    assert!(!lists.exists());
    leader.wait(life() - 20 * DAY);
    let notices = files.refresh();
    let [(Level::WARN, text)] = texts(&notices)[..] else {
        panic!("{notices:?}");
    };
    assert!(text.contains("server"), "{text}");
}
