//! Certificates that change, end or are revoked while they are in use.

mod common;

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use common::*;
use netanvil_certs::files::MAX_BYTES;
use netanvil_certs::{Ca, ClientFiles, Clock, Files, Lifetime, Notice, Scope, ServerFiles};
use netanvil_serve::{timestamp, ClientTls, Kind, Refused, RevocationList, Serial, ServerTls};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, CertificateRevocationListParams,
    CrlDistributionPoint, CrlIssuingDistributionPoint, CrlScope, DnType, ExtendedKeyUsagePurpose,
    IsCa, KeyIdMethod, KeyPair, KeyUsagePurpose, RevokedCertParams, SanType,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::{ClientConfig, ServerConfig};
use tracing::Level;

const MINUTE: Duration = Duration::from_secs(60);

/// A cluster on one machine, whose clock stands still unless a test turns it.
struct Cluster {
    machine: Machine,
    /// Seconds since the start.
    passed: Arc<AtomicU64>,
}

impl Cluster {
    fn new() -> Self {
        Self::on(Machine::new(Scope::ThisMachine, Kind::ALL))
    }

    fn on(machine: Machine) -> Self {
        Self {
            machine,
            passed: Arc::default(),
        }
    }

    fn clock(&self) -> Clock {
        let passed = self.passed.clone();
        Clock::new(move || now() + Duration::from_secs(passed.load(Ordering::Relaxed)))
    }

    fn now(&self) -> SystemTime {
        self.clock().now()
    }

    fn wait(&self, time: Duration) {
        self.passed.fetch_add(time.as_secs(), Ordering::Relaxed);
    }

    fn wait_until(&self, time: SystemTime) {
        self.wait(time.duration_since(self.now()).unwrap());
    }

    fn agent(&self) -> Arc<ServerFiles> {
        let files = self.machine.dir.files(Kind::Agent);
        files.server(Kind::Agent, self.clock()).unwrap()
    }

    fn leader(&self) -> Arc<ClientFiles> {
        let files = self.machine.dir.files(Kind::Leader);
        files
            .client(Kind::Leader, Kind::Agent, self.clock())
            .unwrap()
    }

    fn serial(&self, kind: Kind) -> Serial {
        Serial::read(&self.machine.own(kind)).unwrap()
    }

    fn revoke(&self, serial: &Serial) {
        let dir = &self.machine.dir;
        let ca = dir.ca().unwrap();
        dir.revoke(&ca, std::slice::from_ref(serial), self.now())
            .unwrap();
    }

    /// Give this machine another certificate of this kind with another key.
    fn renew(&self, kind: Kind) {
        self.renew_for(kind, None);
    }

    fn renew_for(&self, kind: Kind, lifetime: Option<&str>) {
        let dir = &self.machine.dir;
        let lifetime = lifetime.map(|lifetime| lifetime.parse().unwrap());
        let ca = dir.ca().unwrap();
        dir.renew_here(&ca, kind, lifetime, self.now()).unwrap();
    }

    /// Give the agent and the leader certificates that this CA has signed for ever. Their
    /// numbers are 1 and 2. `more` is what they show with them.
    fn replace_certificates(&self, ca: &Certificate, ca_key: &KeyPair, more: &str) {
        for (serial, kind, usage) in [
            (1, Kind::Agent, ExtendedKeyUsagePurpose::ServerAuth),
            (2, Kind::Leader, ExtendedKeyUsagePurpose::ClientAuth),
        ] {
            let mut own = CertificateParams::new(["localhost".into()]).unwrap();
            let mark = format!("netanvil:{kind}:x").try_into().unwrap();
            own.subject_alt_names.push(SanType::URI(mark));
            own.extended_key_usages = vec![usage];
            own.serial_number = Some(serial.into());
            let key = KeyPair::generate().unwrap();
            let own = own.signed_by(&key, ca, ca_key).unwrap();
            let dir = &self.machine.dir;
            fs::write(dir.certificate(kind), own.pem() + more).unwrap();
            fs::write(dir.key(kind), key.serialize_pem()).unwrap();
        }
    }

    /// Go on with another CA between the one that everybody trusts and the certificates.
    fn with_ca_between(&self) -> (Certificate, KeyPair) {
        self.with_this_ca_between(|_| {})
    }

    fn with_this_ca_between(
        &self,
        change: impl FnOnce(&mut CertificateParams),
    ) -> (Certificate, KeyPair) {
        let (between, key) = ca_below(&self.machine.stolen(), "between", change);
        self.replace_certificates(&between, &key, &between.pem());
        (between, key)
    }

    fn crl(&self) -> PathBuf {
        self.machine.dir.revoked()
    }

    fn lists(&self) -> String {
        fs::read_to_string(self.crl()).unwrap()
    }

    /// Which of these lists are in the file.
    fn stores(&self, lists: &[String]) -> Vec<bool> {
        let stored = self.lists();
        lists.iter().map(|list| stored.contains(list)).collect()
    }
}

/// Another CA that this one has signed.
fn ca_below(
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

/// A certificate of a leader that this CA has signed, with the number 7.
fn leader_of(ca: &(Certificate, KeyPair)) -> CertificateDer<'static> {
    leader_numbered(ca, 7)
}

fn leader_numbered((ca, key): &(Certificate, KeyPair), number: u64) -> CertificateDer<'static> {
    let mut own = CertificateParams::new(["localhost".into()]).unwrap();
    let mark = "netanvil:leader:x".try_into().unwrap();
    own.subject_alt_names.push(SanType::URI(mark));
    own.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    own.serial_number = Some(number.into());
    let own = own
        .signed_by(&KeyPair::generate().unwrap(), ca, key)
        .unwrap();
    own.der().clone()
}

/// What the agent sees of the client, and the client of the agent.
fn talk(leader: &ClientFiles, agent: &ServerFiles) -> Result<Connected, String> {
    connect(&leader.config(), &agent.config(), "localhost")
}

fn chain(connected: &Connected) -> Vec<CertificateDer<'static>> {
    connected.server.peer_certificates().unwrap().to_vec()
}

/// All errors and warnings, one per line.
fn problems(notices: &[Notice]) -> Vec<&str> {
    let problems = notices.iter().filter(|notice| notice.level != Level::INFO);
    problems.map(|notice| notice.text.as_str()).collect()
}

#[track_caller]
fn assert_one(notices: &[Notice], level: Level, parts: &[&str]) {
    let [notice] = notices else {
        panic!("not one of {parts:?}: {notices:?}");
    };
    assert_eq!(notice.level, level, "{notice:?}");
    for part in parts {
        assert!(notice.text.contains(part), "{part:?}: {}", notice.text);
    }
}

#[test]
fn an_open_connection_ends_with_its_certificate() {
    let cluster = Cluster::new();
    let (agent, leader) = (cluster.agent(), cluster.leader());
    let shown = chain(&talk(&leader, &agent).unwrap());
    let end = cluster.now() + Lifetime::longest(Kind::Leader).as_duration();
    assert_eq!(leader.until(), end);
    cluster.wait_until(end);
    assert_eq!(agent.check(&shown), Ok(()));
    cluster.wait(Duration::from_secs(1));
    let error = agent.check(&shown).unwrap_err().error;
    let [until, now] = [end, cluster.now()].map(timestamp);
    // Otherwise both could look the same.
    let expected = format!("your certificate was valid until {until}, and here it is {now}");
    assert_eq!(error, expected);
    // Nor can it connect again.
    let error = talk(&leader, &agent).err().unwrap();
    assert!(
        error.contains("server: ") && error.contains("expired"),
        "{error}"
    );
    // Without any certificate, there is nothing to be good.
    assert!(agent.check(&[]).is_err());
}

#[test]
fn a_revoked_client_gets_nothing_any_more() {
    let cluster = Cluster::new();
    let agent = cluster.agent();
    let [leader, metrics] = [Kind::Leader, Kind::Metrics].map(|kind| {
        let files = cluster.machine.dir.files(kind);
        files.client(kind, Kind::Agent, cluster.clock()).unwrap()
    });
    let [leader_chain, metrics_chain] =
        [&leader, &metrics].map(|client| chain(&talk(client, &agent).unwrap()));
    assert_eq!(agent.refresh(), []);

    cluster.revoke(&cluster.serial(Kind::Leader));
    // Until the agent looks at its files.
    assert_eq!(agent.check(&leader_chain), Ok(()));
    let notices = agent.refresh();
    let expected = ["trusts what is in", "number 2, with 1 revoked certificate"];
    assert_one(&notices, Level::INFO, &expected);
    let error = agent.check(&leader_chain).unwrap_err().error;
    assert_eq!(error, "your certificate has been revoked");
    let error = talk(&leader, &agent).err().unwrap();
    assert!(
        error.starts_with("server: ") && error.contains("Revoked"),
        "{error}"
    );
    // Nobody else is concerned.
    assert_eq!(agent.check(&metrics_chain), Ok(()));
    talk(&metrics, &agent).unwrap();
}

/// The same from the other side.
#[test]
fn a_leader_does_not_go_on_with_a_revoked_agent() {
    let cluster = Cluster::new();
    let (agent, leader) = (cluster.agent(), cluster.leader());
    talk(&leader, &agent).unwrap();
    let before = leader.config();
    leader.refresh();
    assert!(Arc::ptr_eq(&before, &leader.config()));

    cluster.revoke(&cluster.serial(Kind::Agent));
    leader.refresh();
    // So the connections of before are not used any more.
    assert!(!Arc::ptr_eq(&before, &leader.config()));
    let error = talk(&leader, &agent).err().unwrap();
    assert!(
        error.starts_with("client: ") && error.contains("Revoked"),
        "{error}"
    );
}

#[test]
fn a_leader_looks_again_when_the_certificate_of_an_agent_ends() {
    let cluster = Cluster::new();
    cluster.renew_for(Kind::Agent, Some("2d"));
    let (agent, leader) = (cluster.agent(), cluster.leader());
    let before = leader.config();
    let expect_new = |is_new| {
        assert_eq!(!Arc::ptr_eq(&before, &leader.config()), is_new);
    };
    talk(&leader, &agent).unwrap();
    cluster.wait(DAY);
    expect_new(false);
    // Nobody has to look at any files for this.
    cluster.wait(DAY);
    expect_new(true);
    cluster.wait(MINUTE);
    let error = talk(&leader, &agent).err().unwrap();
    assert!(
        error.starts_with("client: ") && error.contains("expired"),
        "{error}"
    );
    // It is not asked for another one again and again.
    assert!(Arc::ptr_eq(&leader.config(), &leader.config()));
}

#[test]
fn a_ca_that_is_not_trusted_any_more_vouches_for_nobody() {
    let cluster = Cluster::new();
    let agent = cluster.agent();
    let shown = chain(&talk(&cluster.leader(), &agent).unwrap());
    let other = Machine::new(Scope::ThisMachine, &[]);
    for name in ["ca.crt", "crl.pem"] {
        let from = other.dir.path().join(name);
        fs::copy(from, cluster.machine.dir.path().join(name)).unwrap();
    }
    agent.refresh();
    let error = agent.check(&shown).unwrap_err().error;
    assert_eq!(
        error,
        "this service does not trust the CA of your certificate any more"
    );
}

/// `webpki` does not look at the dates of a CA. Another program may have signed longer
/// than that is valid.
#[test]
fn a_ca_that_ends_takes_its_certificates_along() {
    let start = now() - 5 * 365 * DAY + 10 * DAY;
    let machine = Machine::empty();
    let ca = Ca::new(Scope::ThisMachine, start).unwrap();
    machine
        .dir
        .init(&ca, &[Kind::Agent, Kind::Leader], now())
        .unwrap();
    let cluster = Cluster::on(machine);
    let (ca, key) = cluster.machine.stolen();
    cluster.replace_certificates(&ca, &key, "");
    let (agent, leader) = (cluster.agent(), cluster.leader());
    let shown = chain(&talk(&leader, &agent).unwrap());
    let before = leader.config();
    cluster.wait(10 * DAY - Duration::from_secs(1));
    assert_eq!(agent.check(&shown), Ok(()));
    assert!(Arc::ptr_eq(&before, &leader.config()));
    cluster.wait(Duration::from_secs(1));
    assert!(!Arc::ptr_eq(&before, &leader.config()));
    let error = agent.check(&shown).unwrap_err().error;
    let by_leader = talk(&leader, &agent).err().unwrap();
    assert!(by_leader.starts_with("client: "), "{by_leader}");
    // The certificates themselves are good for ever.
    let ca = cluster.machine.dir.ca().unwrap().fingerprint();
    for error in [error, by_leader] {
        let expected = format!("the CA {ca} is valid from");
        assert!(error.contains(&expected), "{error}");
    }
}

/// A new `ca.crt` has to get to every machine then.
#[test]
fn it_is_time_for_another_life_of_the_ca_in_its_last_days() {
    let cluster = Cluster::new();
    let agent = cluster.agent();
    let about_the_ca = || {
        let mut notices = agent.refresh();
        notices.retain(|notice| notice.text.starts_with("the CA "));
        notices
    };
    let ca = cluster.machine.dir.ca().unwrap();
    let end = ca.until();
    cluster.wait_until(end - 30 * DAY - MINUTE);
    assert_eq!(about_the_ca(), []);
    cluster.wait(MINUTE);
    let expected = ["is only valid until", "certs renew ca"];
    assert_one(&about_the_ca(), Level::WARN, &expected);
    assert_eq!(about_the_ca(), []);
    cluster.wait(DAY);
    assert_one(&about_the_ca(), Level::WARN, &expected);

    cluster.wait_until(end);
    let expected = ["was valid until", "certs renew ca"];
    assert_one(&about_the_ca(), Level::ERROR, &expected);
    assert_eq!(about_the_ca(), []);
    // Nothing starts with it any more.
    let files = cluster.machine.dir.files(Kind::Agent);
    let error = files.server(Kind::Agent, cluster.clock()).err().unwrap();
    let error = error.to_string();
    for part in ["ca.crt", "the CA", "certs renew ca"] {
        assert!(error.contains(part), "{error}");
    }

    let renewed = ca.renewed(cluster.now()).unwrap();
    cluster.machine.dir.renew_ca(&renewed).unwrap();
    assert_eq!(about_the_ca(), []);
}

/// In a company, there often is another CA between the one that everybody trusts and the
/// certificates. Each of the two can have a list, which says nothing about what the other
/// one has signed.
#[test]
fn each_list_is_about_what_its_ca_has_signed() {
    let cluster = Cluster::new();
    let (root, root_key) = cluster.machine.stolen();
    let of_root = cluster.lists();
    let number =
        |number: u64| move |ca: &mut CertificateParams| ca.serial_number = Some(number.into());
    let (between, key) = cluster.with_this_ca_between(number(3));
    let [of_between, against_leader, against_agent, against_nobody] =
        [None, Some(2), Some(1), Some(3)].map(|revoked| list(&between, &key, (1, now()), revoked));
    // The other CA has signed the certificate of this one, and none with the number 2.
    let [against_between, against_nobody_too] =
        [Some(3), Some(2)].map(|revoked| list(&root, &root_key, (9, now()), revoked));
    for (lists, refused_by) in [
        (vec![&of_root], vec![]),
        (vec![&of_between], vec![]),
        (vec![&of_root, &of_between], vec![]),
        (vec![&against_nobody_too, &against_nobody], vec![]),
        (vec![&against_leader], vec!["server"]),
        (vec![&of_root, &against_leader], vec!["server"]),
        (vec![&of_root, &against_agent], vec!["client"]),
        (vec![&against_between], vec!["client", "server"]),
        (
            vec![&of_between, &against_between],
            vec!["client", "server"],
        ),
    ] {
        let _ = fs::remove_file(cluster.crl());
        let (agent, leader) = (cluster.agent(), cluster.leader());
        let shown = chain(&talk(&leader, &agent).unwrap());
        assert_eq!(shown.len(), 2);
        let lists: String = lists.into_iter().map(String::as_str).collect();
        fs::write(cluster.crl(), &lists).unwrap();
        agent.refresh();
        leader.refresh();
        let error = talk(&leader, &agent).err();
        let by = error.as_ref().and_then(|error| error.split(':').next());
        assert_eq!(by, refused_by.first().copied(), "{error:?} with {lists}");
        assert!(error.is_none_or(|error| error.contains("Revoked")));
        // Nor can the leader go on with the connection that it has.
        let expected = match refused_by.contains(&"server") {
            true => Err(Refused::forbidden("your certificate has been revoked")),
            false => Ok(()),
        };
        assert_eq!(agent.check(&shown), expected, "{lists}");
        assert!(agent.check(&shown[..1]).is_err());
    }
}

/// Nobody has to know all CAs in advance. But whoever does not have such a list should
/// know that.
#[test]
fn a_ca_between_without_a_list_is_named() {
    let cluster = Cluster::new();
    let (between, key) = cluster.with_ca_between();
    let (agent, leader) = (cluster.agent(), cluster.leader());
    assert_eq!((agent.refresh(), leader.refresh()), (vec![], vec![]));
    for is_first in [true, false] {
        talk(&leader, &agent).unwrap();
        for notices in [agent.refresh(), leader.refresh()] {
            match is_first {
                true => {
                    let expected = ["no list of the CA", "\"CN=between\"", "still accepted"];
                    assert_one(&notices, Level::WARN, &expected);
                }
                false => assert_eq!(notices, []),
            }
        }
    }
    // Again every day, as it is easy to miss.
    cluster.wait(DAY);
    for notices in [agent.refresh(), leader.refresh()] {
        let expected = ["no list of the CA", "\"CN=between\"", "Add its newest list"];
        assert_one(&notices, Level::WARN, &expected);
    }
    let of_between = list(&between, &key, (1, cluster.now()), None);
    fs::write(cluster.crl(), cluster.lists() + &of_between).unwrap();
    let agent = cluster.agent();
    talk(&cluster.leader(), &agent).unwrap();
    assert_eq!(agent.refresh(), []);
}

/// Whoever has the key of a CA can make as many others as he likes.
#[test]
fn a_hundred_cas_without_a_list_are_named() {
    let cluster = Cluster::new();
    let root = cluster.machine.stolen();
    let agent = cluster.agent();
    let own_key = KeyPair::generate().unwrap();
    for i in 0..101 {
        let (between, key) = ca_below(&root, &format!("ca{i}"), |_| {});
        let mut own = CertificateParams::default();
        let mark = "netanvil:leader:x".try_into().unwrap();
        own.subject_alt_names.push(SanType::URI(mark));
        own.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let own = own.signed_by(&own_key, &between, &key).unwrap();
        let shown = [own, between].map(CertificateDer::from);
        // It counts once, however often somebody comes with it.
        for _ in 0..3 {
            assert_eq!(agent.check(&shown), Ok(()));
        }
    }
    let notices = agent.refresh();
    let named = |i| {
        let name = format!("\"CN=ca{i}\"");
        let mut texts = notices.iter().map(|notice| &notice.text);
        texts.any(|text| text.contains(&name))
    };
    assert_eq!((0..101).filter(|i| named(*i)).count(), 100);
    assert_eq!(notices.len(), 100);
}

/// Whoever connects chooses what else it shows.
#[test]
fn more_certificates_do_not_hide_what_is_revoked() {
    let cluster = Cluster::new();
    let root = cluster.machine.stolen();
    let (between, key) = cluster.with_ca_between();
    let with_same_key = |year| {
        let mut params = between.params().clone();
        params.not_after = rcgen::date_time_ymd(year, 1, 1);
        CertificateDer::from(params.signed_by(&key, &root.0, &root.1).unwrap())
    };
    let own = || cluster.machine.own(Kind::Leader);
    let years = [2001, 2002, 3000, 3001, 3002];
    let [ended, ended_too, good, good_too, another] = years.map(with_same_key);
    let foreign = CertificateDer::from(ca_below(&root, "foreign", |_| {}).0);
    let between_too = || between.der().clone();
    let agent = cluster.agent();
    let shown = [
        [own(), foreign.clone(), ended.clone(), between_too()],
        [own(), between_too(), ended.clone(), foreign],
        [own(), ended, ended_too, between_too()],
        [own(), good, good_too, another],
    ];
    for shown in &shown {
        assert_eq!(agent.check(shown), Ok(()));
    }
    let against_leader = list(&between, &key, (1, now()), Some(2));
    fs::write(cluster.crl(), cluster.lists() + &against_leader).unwrap();
    agent.refresh();
    for shown in &shown {
        let error = agent.check(shown).unwrap_err().error;
        assert_eq!(error, "your certificate has been revoked");
    }
}

const TOO_MANY: &str = "4 other certificates come with it, and no more than 3 are accepted";

/// If a CA between gets another life under the same name, a certificate can come with the older
/// ones as well for a while, whatever has become of them.
#[test]
fn there_can_be_several_ways_to_the_trusted_ca() {
    let cluster = Cluster::new();
    let (root, root_key) = cluster.machine.stolen();
    let (between, key) = cluster.with_ca_between();
    let another = |serial: u64, year| {
        let mut params = between.params().clone();
        params.serial_number = Some(serial.into());
        params.not_after = rcgen::date_time_ymd(year, 1, 1);
        CertificateDer::from(params.signed_by(&key, &root, &root_key).unwrap())
    };
    fs::write(cluster.crl(), list(&root, &root_key, (9, now()), Some(3))).unwrap();
    let agent = cluster.agent();
    for (revoked, is_accepted) in [(0, true), (2, true), (3, false)] {
        let own = [cluster.machine.own(Kind::Leader)];
        let revoked = (3000..3000 + revoked).map(|year| another(3, year));
        let good = [another(4, 3000)];
        let shown: Vec<_> = own.into_iter().chain(revoked).chain(good).collect();
        match agent.check(&shown) {
            Ok(()) => assert!(is_accepted),
            Err(Refused { error, .. }) => {
                assert!(!is_accepted && error.contains(TOO_MANY), "{error}")
            }
        }
    }
}

/// Each side has to deal with what the other one shows before that has proven anything.
#[test]
fn a_certificate_brings_along_a_few_others_at_most() {
    let cluster = Cluster::new();
    let (between, _) = cluster.with_ca_between();
    let (leader, agent) = (cluster.leader(), cluster.agent());
    for (number, is_accepted) in [(3, true), (4, false)] {
        let others = vec![between.der().clone(); number];
        let shows = |kind| {
            let key = cluster.machine.dir.key(kind);
            let key = PrivateKeyDer::from_pem_file(key).unwrap();
            let shown = [&[cluster.machine.own(kind)], &others[..]].concat();
            let provider = leader.config().crypto_provider().clone();
            let shown = CertifiedKey::from_der(shown, key, &provider).unwrap();
            Arc::new(SingleCertAndKey::from(shown))
        };
        let mut client = ClientConfig::clone(&leader.config());
        client.client_auth_cert_resolver = shows(Kind::Leader);
        let mut server = ServerConfig::clone(&agent.config());
        server.cert_resolver = shows(Kind::Agent);
        for (client, server, who_refuses) in [
            (client.into(), agent.config(), "server: "),
            (leader.config(), server.into(), "client: "),
        ] {
            match connect(&client, &server, "localhost") {
                Ok(_) => assert!(is_accepted, "{who_refuses}"),
                Err(error) => {
                    assert!(!is_accepted && error.starts_with(who_refuses), "{error}");
                    assert!(error.contains(TOO_MANY), "{error}");
                }
            }
        }
    }
}

/// Everybody else would refuse it.
#[test]
fn nobody_starts_with_a_certificate_that_brings_too_many_along() {
    let cluster = Cluster::new();
    let (between, key) = cluster.with_ca_between();
    let start = |kind| {
        let files = cluster.machine.dir.files(kind);
        match kind {
            Kind::Agent => files.server(kind, cluster.clock()).map(drop),
            _ => files.client(kind, Kind::Agent, cluster.clock()).map(drop),
        }
    };
    for (number, works) in [(3, true), (4, false)] {
        cluster.replace_certificates(&between, &key, &between.pem().repeat(number));
        for kind in [Kind::Agent, Kind::Leader] {
            let Err(error) = start(kind) else {
                assert!(works);
                continue;
            };
            let error = error.to_string();
            let path = cluster.machine.dir.certificate(kind);
            assert!(!works && error.contains(path.to_str().unwrap()), "{error}");
            assert!(error.contains(TOO_MANY), "{error}");
        }
    }
}

/// Names are not unique. The key says which CA it is.
#[test]
fn cas_with_the_same_name_do_not_revoke_for_each_other() {
    let cluster = Cluster::new();
    let root = cluster.machine.stolen();
    let of_root = cluster.lists();
    // In both, the certificate of the leader has the number 2.
    let [first, second] = [(); 2].map(|()| {
        let (ca, key) = ca_below(&root, "same", |_| {});
        cluster.replace_certificates(&ca, &key, &ca.pem());
        let shown = vec![cluster.machine.own(Kind::Leader), ca.der().clone()];
        let lists = [None, Some(2)].map(|revoked| list(&ca, &key, (1, now()), revoked));
        (shown, lists)
    });
    let (first, [of_first, against_first]) = first;
    let (second, [of_second, against_second]) = second;
    for (lists, good) in [
        (vec![&against_first], [false, true]),
        (vec![&against_second], [true, false]),
        (vec![&of_first, &against_second], [true, false]),
        (vec![&of_second, &against_first], [false, true]),
        (vec![&against_first, &against_second], [false, false]),
    ] {
        for lists in [lists.clone(), lists.into_iter().rev().collect()] {
            let lists: String = lists.into_iter().map(String::as_str).collect();
            fs::write(cluster.crl(), of_root.clone() + &lists).unwrap();
            let agent = cluster.agent();
            let accepted = [&first, &second].map(|shown| agent.check(shown).is_ok());
            assert_eq!(accepted, good, "{lists}");
        }
    }
}

/// The same for a CA between in the own certificate file, before anybody has shown it in a
/// connection, whether the own certificate needs it or not. A newer list in the file counts.
#[test]
fn a_service_does_not_go_back_to_an_older_list_of_a_ca_in_its_own_file() {
    for needs_it in [true, false] {
        let cluster = Cluster::new();
        let of_root = cluster.lists();
        let (between, shown, revoked) = if needs_it {
            let between = cluster.with_ca_between();
            let shown = [cluster.machine.own(Kind::Leader), between.0.der().clone()];
            (between, shown, 2)
        } else {
            // As in a file with all CAs of a company.
            let root = cluster.machine.stolen();
            let between = ca_below(&root, "between", |_| {});
            cluster.replace_certificates(&root.0, &root.1, &between.0.pem());
            let shown = [leader_of(&between), between.0.der().clone()];
            (between, shown, 7)
        };
        let [first, second, third] = [(1, None), (2, Some(revoked)), (3, None)]
            .map(|(number, revoked)| list(&between.0, &between.1, (number, now()), revoked));
        fs::write(cluster.crl(), of_root.clone() + &second).unwrap();
        let agent = cluster.agent();
        fs::write(cluster.crl(), of_root.clone() + &first).unwrap();
        let expected = [
            "has been replaced by number 1",
            "number 2, which is in use here",
        ];
        assert_one(&agent.refresh(), Level::WARN, &expected);
        let refused = Err(Refused::forbidden("your certificate has been revoked"));
        assert_eq!(agent.check(&shown), refused, "{needs_it}");
        let lists = cluster.lists();
        assert!(
            lists.contains(&second) && !lists.contains(&first),
            "{lists}"
        );
        fs::write(cluster.crl(), of_root + &third).unwrap();
        assert_eq!(problems(&agent.refresh()), Vec::<&str>::new());
        assert_eq!(agent.check(&shown), Ok(()));
        assert_eq!(cluster.agent().check(&shown), Ok(()));
    }
}

/// Somebody may trust both, so that the certificates are good with a file that does not
/// have the one between them.
#[test]
fn a_ca_between_can_be_trusted_itself() {
    let cluster = Cluster::new();
    let of_root = cluster.lists();
    let (between, key) = cluster.with_ca_between();
    let [of_between, against_leader] =
        [(1, None), (2, Some(2))].map(|(n, revoked)| list(&between, &key, (n, now()), revoked));
    let root = fs::read_to_string(cluster.machine.dir.trusted()).unwrap();
    for trusted in [root.clone() + &between.pem(), between.pem() + &root] {
        fs::write(cluster.machine.dir.trusted(), trusted).unwrap();
        fs::write(cluster.crl(), of_root.clone() + &of_between).unwrap();
        let agent = cluster.agent();
        let shown = chain(&talk(&cluster.leader(), &agent).unwrap());
        for shown in [&shown[..], &shown[..1]] {
            assert_eq!(agent.check(shown), Ok(()));
            assert_eq!(agent.revocation_lists(shown).len(), 2);
        }
        agent.take(&against_leader, &shown).unwrap();
        for shown in [&shown[..], &shown[..1]] {
            let error = agent.check(shown).unwrap_err().error;
            assert_eq!(error, "your certificate has been revoked");
        }
    }
}

/// The certificate of an agent can be good for longer than the CA that has signed it.
#[test]
fn a_ca_between_that_ends_takes_its_certificates_along() {
    let cluster = Cluster::new();
    cluster.with_this_ca_between(|between| between.not_after = (now() + DAY).into());
    let (agent, leader) = (cluster.agent(), cluster.leader());
    let shown = chain(&talk(&leader, &agent).unwrap());
    let before = leader.config();
    cluster.wait(DAY);
    assert_eq!(agent.check(&shown), Ok(()));
    cluster.wait(MINUTE);
    // Nobody has to look at any files for this.
    assert!(!Arc::ptr_eq(&before, &leader.config()));
    let error = agent.check(&shown).unwrap_err().error;
    let by_leader = talk(&leader, &agent).err().unwrap();
    assert!(by_leader.starts_with("client: "), "{by_leader}");
    for error in [error, by_leader] {
        let expected = "a CA between it and the trusted one was valid until";
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn a_renewed_certificate_is_used_without_a_restart() {
    let cluster = Cluster::new();
    let (agent, leader) = (cluster.agent(), cluster.leader());
    let connected = talk(&leader, &agent).unwrap();
    let agent_seen = |connected: &Connected| {
        let seen = connected.client.peer_certificates().unwrap();
        Serial::read(&seen[0]).unwrap()
    };
    let first = agent_seen(&connected);
    assert_eq!(first, cluster.serial(Kind::Agent));

    cluster.renew(Kind::Agent);
    let second = cluster.serial(Kind::Agent);
    assert_ne!(second, first);
    let notices = agent.refresh();
    // The list has a new date as well.
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert_eq!(problems(&notices), Vec::<&str>::new());
    assert!(notices[1].text.contains(&second.to_string()), "{notices:?}");
    // Whoever is connected notices nothing, and all others get the new one.
    assert_eq!(agent.check(&chain(&connected)), Ok(()));
    assert_eq!(agent_seen(&talk(&leader, &agent).unwrap()), second);

    cluster.renew(Kind::Leader);
    let before = leader.config();
    leader.refresh();
    assert!(!Arc::ptr_eq(&before, &leader.config()));
    let shown = chain(&talk(&leader, &agent).unwrap());
    let serial = Serial::read(&shown[0]).unwrap();
    assert_eq!(serial, cluster.serial(Kind::Leader));
}

/// Files that do not fit together, or that nobody can read.
#[test]
fn what_cannot_be_used_changes_nothing_and_is_reported() {
    let cluster = Cluster::new();
    let other = Machine::new(Scope::ThisMachine, &[Kind::Agent]);
    let dir = &cluster.machine.dir;
    let agent = cluster.agent();
    let config = agent.config();
    for (path, content, what, reason) in [
        (
            dir.key(Kind::Agent),
            fs::read_to_string(other.dir.key(Kind::Agent)).unwrap(),
            "cannot use the new certificate",
            "this is not the key of",
        ),
        (
            dir.certificate(Kind::Agent),
            "half".into(),
            "cannot use the new certificate",
            "no certificate in it",
        ),
        (
            dir.trusted(),
            "half".into(),
            "cannot use the files that say whom to trust",
            "no certificate in it",
        ),
        (
            dir.revoked(),
            "half".into(),
            "cannot use the files that say whom to trust",
            "no list of revoked certificates in it",
        ),
    ] {
        let good = fs::read_to_string(&path).unwrap();
        fs::write(&path, content).unwrap();
        // Somebody may just be copying them.
        assert_eq!(agent.refresh(), [], "{path:?}");
        let expected = [what, "stays in use", path.to_str().unwrap(), reason];
        assert_one(&agent.refresh(), Level::ERROR, &expected);
        // Not every 10 seconds, but every day.
        assert_eq!(agent.refresh(), []);
        cluster.wait(DAY);
        assert_one(&agent.refresh(), Level::ERROR, &expected);
        assert!(Arc::ptr_eq(&config, &agent.config()));
        fs::write(&path, good).unwrap();
        assert_eq!(agent.refresh(), []);
        assert!(Arc::ptr_eq(&config, &agent.config()));
    }
}

#[test]
fn a_mistake_in_one_file_does_not_keep_the_others_from_being_used() {
    let cluster = Cluster::new();
    let agent = cluster.agent();
    let shown = chain(&talk(&cluster.leader(), &agent).unwrap());
    fs::write(cluster.machine.dir.certificate(Kind::Agent), "half").unwrap();
    cluster.revoke(&cluster.serial(Kind::Leader));
    agent.refresh();
    assert!(agent.check(&shown).unwrap_err().error.contains("revoked"));
}

fn numbers(path: &Path) -> usize {
    let text = fs::read_to_string(path).unwrap();
    text.matches("BEGIN X509 CRL").count()
}

/// `webpki` uses the first one of a CA, whichever that is.
#[test]
fn the_newest_list_of_a_ca_counts_in_any_order() {
    let cluster = Cluster::new();
    let first = fs::read_to_string(cluster.crl()).unwrap();
    let shown = chain(&talk(&cluster.leader(), &cluster.agent()).unwrap());
    cluster.revoke(&cluster.serial(Kind::Leader));
    let second = fs::read_to_string(cluster.crl()).unwrap();
    assert_eq!(numbers(&cluster.crl()), 1);
    for lists in [[&first, &second], [&second, &first]] {
        fs::write(cluster.crl(), lists.map(String::as_str).concat()).unwrap();
        assert!(cluster.agent().check(&shown).is_err());
    }
    fs::write(cluster.crl(), &first).unwrap();
    assert_eq!(cluster.agent().check(&shown), Ok(()));

    // Another program may give the same number to all of its lists.
    cluster.wait(DAY);
    let (ca, key) = cluster.machine.stolen();
    cluster.replace_certificates(&ca, &key, "");
    let [older, newer] = [(DAY, None), (Duration::ZERO, Some(2))]
        .map(|(ago, revoked)| list(&ca, &key, (7, cluster.now() - ago), revoked));
    for lists in [[&older, &newer], [&newer, &older]] {
        fs::write(cluster.crl(), &older).unwrap();
        let agent = cluster.agent();
        let shown = chain(&talk(&cluster.leader(), &agent).unwrap());
        fs::write(cluster.crl(), lists.map(String::as_str).concat()).unwrap();
        agent.refresh();
        assert!(agent.check(&shown).unwrap_err().error.contains("revoked"));
    }

    // Nobody knows a CA in between before somebody shows it.
    let cluster = Cluster::new();
    let (between, key) = cluster.with_ca_between();
    let shown = [cluster.machine.own(Kind::Leader), between.der().clone()];
    let [older, newer] = [(1, None), (2, Some(2))]
        .map(|(number, revoked)| list(&between, &key, (number, now()), revoked));
    for lists in [[&older, &newer], [&newer, &older]] {
        fs::write(cluster.crl(), lists.map(String::as_str).concat()).unwrap();
        let checked = cluster.agent().check(&shown);
        let expected = Refused::forbidden("your certificate has been revoked");
        assert_eq!(checked, Err(expected));
    }
}

/// The list of the CA in this directory as `openssl` makes it, with one certificate.
fn list_of_openssl(ca: &Path, digest: &str, extension: &str, revoked: &Serial) -> String {
    let path = |name: &str| ca.join(name).to_str().unwrap().to_owned();
    let entry = format!("R\t400101000000Z\t260101000000Z\t{revoked}\tunknown\t/CN=x\n");
    fs::write(path("index.txt"), entry).unwrap();
    // It counts up by itself.
    if !ca.join("crlnumber").exists() {
        fs::write(path("crlnumber"), "1000\n").unwrap();
    }
    let config = format!(
        "[ca]\ndefault_ca = here\n[here]\ndatabase = {}\ncrlnumber = {}\ndefault_crl_days = 30\n\
         crl_extensions = more\n[more]\n{extension}\n",
        path("index.txt"),
        path("crlnumber")
    );
    fs::write(path("ca.cnf"), config).unwrap();
    let (config, certificate, key) = (path("ca.cnf"), path("ca.crt"), path("ca.key"));
    let which = ["-config", &config, "-cert", &certificate, "-keyfile", &key];
    let output = openssl(&[&["ca", "-gencrl", "-md", digest][..], &which].concat());
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// A company has other programs for its CAs. If nobody can check the signature of a list,
/// nobody knows what the CA has revoked.
#[test]
fn a_list_from_another_program_counts_if_it_can_be_checked() {
    let company = tempfile::tempdir().unwrap();
    let path = |name: &str| company.path().join(name).to_str().unwrap().to_owned();
    let (certificate, key) = (path("ca.crt"), path("ca.key"));
    let new = ["req", "-x509", "-nodes", "-newkey", "rsa:2048"];
    let what = ["-subj", "/CN=Company", "-days", "100"];
    let files = ["-out", &certificate, "-keyout", &key];
    let output = openssl(&[&new[..], &what, &files].concat());
    assert!(output.status.success(), "{output:?}");
    let machine = Machine::empty();
    let ca = Ca::take_over(company.path()).unwrap();
    machine.dir.init(&ca, Kind::ALL, now()).unwrap();
    let cluster = Cluster::on(machine);
    let agent = cluster.agent();
    let shown = chain(&talk(&cluster.leader(), &agent).unwrap());
    let revoked = Err(Refused::forbidden("your certificate has been revoked"));
    let id = "authorityKeyIdentifier = keyid";
    let list = |digest| list_of_openssl(company.path(), digest, id, &cluster.serial(Kind::Leader));
    fs::write(cluster.crl(), list("sha1")).unwrap();
    assert_eq!(agent.refresh(), []);
    let expected = [
        "cannot use the files",
        "stays in use",
        "is of an unknown kind",
    ];
    assert_one(&agent.refresh(), Level::ERROR, &expected);
    assert_eq!(agent.check(&shown), Ok(()));
    fs::write(cluster.crl(), list("sha256")).unwrap();
    assert_eq!(problems(&agent.refresh()), Vec::<&str>::new());
    assert_eq!(agent.check(&shown), revoked);

    // One of a CA in between is only looked at when somebody shows this CA.
    let of_between = tempfile::tempdir().unwrap();
    let (between, key) = cluster.with_ca_between();
    fs::write(of_between.path().join("ca.crt"), between.pem()).unwrap();
    fs::write(of_between.path().join("ca.key"), key.serialize_pem()).unwrap();
    let shown = [cluster.machine.own(Kind::Leader), between.der().clone()];
    let list = |digest, extension, kind| {
        list_of_openssl(of_between.path(), digest, extension, &cluster.serial(kind))
    };
    fs::write(cluster.crl(), list("sha1", id, Kind::Leader)).unwrap();
    let error = cluster.agent().check(&shown).unwrap_err().error;
    let expected = "no list of revoked certificates here says whether";
    assert!(error.contains(expected), "{error}");
    fs::write(cluster.crl(), list("sha256", id, Kind::Leader)).unwrap();
    assert_eq!(cluster.agent().check(&shown), revoked);
    // One that does not say which key has signed it can still be the newest of this CA.
    let older = list("sha256", "", Kind::Metrics);
    let newer = list("sha256", id, Kind::Leader);
    let newest = list("sha256", "", Kind::Leader);
    for lists in [
        [&older, &newer],
        [&newer, &older],
        [&older, &newest],
        [&newest, &older],
    ] {
        fs::write(cluster.crl(), lists.map(String::as_str).concat()).unwrap();
        assert_eq!(cluster.agent().check(&shown), revoked);
    }
}

/// Somebody could copy an old file by mistake, or delete it. The next start would not
/// know better, so the list goes back into the file.
#[test]
fn a_service_does_not_go_back_to_an_older_list() {
    let cluster = Cluster::new();
    let agent = cluster.agent();
    let first = fs::read_to_string(cluster.crl()).unwrap();
    let shown = chain(&talk(&cluster.leader(), &agent).unwrap());
    cluster.revoke(&cluster.serial(Kind::Leader));
    let second = fs::read_to_string(cluster.crl()).unwrap();
    agent.refresh();
    let refused = || agent.check(&shown).unwrap_err().error.contains("revoked");
    assert!(refused());

    for (cannot_write, missing) in [(false, false), (false, true), (true, false), (true, true)] {
        let locked = cluster.machine.dir.path().join("certs.lock");
        fs::remove_file(&locked).unwrap();
        if cannot_write {
            // As root could.
            fs::create_dir(&locked).unwrap();
        }
        match missing {
            true => fs::remove_file(cluster.crl()).unwrap(),
            false => fs::write(cluster.crl(), &first).unwrap(),
        }
        let notices = agent.refresh();
        assert!(refused());
        let is_repaired = fs::read_to_string(cluster.crl()).ok().as_ref() == Some(&second);
        assert_eq!(is_repaired, !cannot_write);
        if cannot_write {
            let expected = ["older than the one in use, or missing", "certs.lock"];
            assert_one(&notices, Level::ERROR, &expected);
            // This is one problem, also if it was there in another way before.
            let other_way = match missing {
                true => fs::write(cluster.crl(), &first),
                false => fs::remove_file(cluster.crl()),
            };
            other_way.unwrap();
            assert_eq!(agent.refresh(), []);
            cluster.wait(DAY);
            assert_eq!(agent.refresh().len(), 1);
            fs::remove_dir(&locked).unwrap();
            let notices = agent.refresh();
            assert_one(
                &notices,
                Level::WARN,
                &["the list of the CA", "was put back"],
            );
            assert_eq!(fs::read_to_string(cluster.crl()).unwrap(), second);
        } else {
            // Whoever has done that should not have to guess.
            let what = match missing {
                true => "has been taken out",
                false => "has been replaced by number 1",
            };
            let expected = ["the list of the CA", what, "number 2, which is in use here"];
            assert_one(&notices, Level::WARN, &expected);
        }
        assert_eq!(agent.refresh(), []);
        assert!(refused());
    }
}

/// A leader brings it. That can be anybody with the certificate of a leader, so only the
/// CA decides what counts.
#[test]
fn a_list_from_a_leader_counts_if_it_is_genuine_and_newer() {
    let cluster = Cluster::new();
    let first = fs::read_to_string(cluster.crl()).unwrap();
    let leader = cluster.serial(Kind::Leader);
    cluster.revoke(&leader);
    let second = fs::read_to_string(cluster.crl()).unwrap();
    fs::write(cluster.crl(), &first).unwrap();
    let agent = cluster.agent();
    let shown = chain(&talk(&cluster.leader(), &agent).unwrap());
    // Whoever has brought a list may be in it.
    let somebody = [cluster.machine.own(Kind::Metrics)];
    let numbers = |agent: &ServerFiles| {
        let lists = agent.revocation_lists(&somebody);
        lists
            .into_iter()
            .map(|list| list.number)
            .collect::<Vec<_>>()
    };
    let before = numbers(&agent);

    let other = Cluster::new();
    other.revoke(&other.serial(Kind::Leader));
    let of_another_ca = fs::read_to_string(other.crl()).unwrap();
    let forged = forged(&cluster, 99);
    for changes_nothing in [&first, &of_another_ca, &forged, &String::new()] {
        assert_eq!(agent.take(changes_nothing, &shown), Ok(vec![]));
        assert_eq!(
            (numbers(&agent), agent.check(&shown)),
            (before.clone(), Ok(()))
        );
    }
    let too_long = format!("{}{second}", " ".repeat(1024 * 1024));
    for (wrong, why) in [
        (&second.replace("MII", "MIJ"), "damaged"),
        (&too_long, "1048576 bytes at most"),
    ] {
        let error = agent.take(wrong, &shown).unwrap_err();
        assert!(error.contains(why), "{error}");
        assert_eq!(
            (numbers(&agent), agent.check(&shown)),
            (before.clone(), Ok(()))
        );
    }
    assert_eq!(fs::read_to_string(cluster.crl()).unwrap(), first);

    // The wrong ones do not keep a good one from being used.
    let notices = agent.take(&[of_another_ca, forged, second.clone()].concat(), &shown);
    assert_one(&notices.unwrap(), Level::INFO, &["has got a new list"]);
    assert!(agent.check(&shown).unwrap_err().error.contains("revoked"));
    assert_ne!(numbers(&agent), before);
    assert_eq!(fs::read_to_string(cluster.crl()).unwrap(), second);
    assert_eq!(agent.refresh(), []);
    let after = numbers(&agent);
    assert_eq!(agent.take(&first, &somebody), Ok(vec![]));
    assert_eq!(numbers(&agent), after);
    // And after a restart.
    assert!(cluster.agent().check(&shown).is_err());
}

/// With a read-only directory, or while somebody else is changing it.
#[test]
fn a_list_that_cannot_be_stored_counts_as_well() {
    let cluster = Cluster::new();
    let first = fs::read_to_string(cluster.crl()).unwrap();
    cluster.revoke(&cluster.serial(Kind::Leader));
    let second = fs::read_to_string(cluster.crl()).unwrap();
    let locked = cluster.machine.dir.path().join("certs.lock");
    for is_busy in [false, true] {
        fs::write(cluster.crl(), &first).unwrap();
        let agent = cluster.agent();
        let shown = chain(&talk(&cluster.leader(), &agent).unwrap());
        let lock = is_busy.then(|| {
            let lock = fs::File::open(&locked).unwrap();
            lock.lock().unwrap();
            lock
        });
        if !is_busy {
            fs::remove_file(&locked).unwrap();
            fs::create_dir(&locked).unwrap();
        }
        let notices = agent.take(&second, &shown).unwrap();
        assert!(agent.check(&shown).unwrap_err().error.contains("revoked"));
        assert_eq!(fs::read_to_string(cluster.crl()).unwrap(), first);
        // Soon there is another attempt, so somebody else at work is no problem.
        let problems = problems(&notices);
        assert_eq!(problems.len(), usize::from(!is_busy), "{problems:?}");
        match lock {
            Some(lock) => drop(lock),
            None => fs::remove_dir(&locked).unwrap(),
        }
        assert_eq!(agent.refresh(), []);
        assert_eq!(fs::read_to_string(cluster.crl()).unwrap(), second);
    }
}

/// Each CA has a list of its own in the same file.
#[test]
fn a_new_list_of_one_ca_leaves_those_of_others_alone() {
    let [cluster, other] = [Cluster::new(), Cluster::new()];
    let read = |cluster: &Cluster| {
        let [ca, list] = [cluster.machine.dir.trusted(), cluster.crl()];
        [ca, list].map(|path| fs::read_to_string(path).unwrap())
    };
    let [(ca, list), (other_ca, other_list)] = [&cluster, &other].map(|c| read(c).into());
    fs::write(cluster.machine.dir.trusted(), ca + &other_ca).unwrap();
    other.revoke(&other.serial(Kind::Leader));
    let newer = fs::read_to_string(other.crl()).unwrap();
    for (before, after) in [
        (list.clone() + &other_list, list.clone() + &newer),
        // It can be the first one.
        (list.clone(), list.clone() + &newer),
        (other_list.clone(), newer.clone()),
    ] {
        fs::write(cluster.crl(), before).unwrap();
        let agent = cluster.agent();
        agent
            .take(&newer, &[cluster.machine.own(Kind::Leader)])
            .unwrap();
        assert_eq!(fs::read_to_string(cluster.crl()).unwrap(), after);
        assert_eq!(numbers(&cluster.crl()), after.matches("BEGIN").count());
    }
}

/// Which CAs these are about, and the numbers of their lists.
fn named(lists: Vec<RevocationList>) -> Vec<(String, Option<String>)> {
    lists.into_iter().map(|one| (one.ca, one.number)).collect()
}

/// Whoever sees the certificate of the leader can say whether these are genuine, but no
/// others.
#[test]
fn a_leader_passes_on_the_lists_of_the_cas_that_vouch_for_it() {
    let cluster = Cluster::new();
    let of_root = cluster.lists();
    let root = cluster.machine.stolen();
    let (other, other_key) = ca_below(&root, "other", |_| {});
    let of_other = list(&other, &other_key, (1, now()), None);
    let (between, key) = cluster.with_ca_between();
    let of_between = list(&between, &key, (5, now()), None);
    fs::write(cluster.crl(), of_between.clone() + &of_other + &of_root).unwrap();
    let (names, lists) = cluster.leader().revocation_lists();
    assert_eq!(lists, of_root.clone() + &of_between);
    let names = named(names);
    assert_eq!(names.len(), 2);
    assert_eq!(names[1], ("CN=between".into(), Some("5".into())));

    // Somebody may have added the first CA as well, although that is not needed.
    let own = fs::read_to_string(cluster.machine.dir.certificate(Kind::Leader)).unwrap();
    let whole = own + &fs::read_to_string(cluster.machine.dir.trusted()).unwrap();
    fs::write(cluster.machine.dir.certificate(Kind::Leader), whole).unwrap();
    let (again, lists) = cluster.leader().revocation_lists();
    assert_eq!((named(again), lists), (names, of_root + &of_between));
}

/// The files of an agent do not have the CA between them. Whoever connects shows it.
#[test]
fn an_agent_goes_by_the_lists_of_the_cas_that_vouch_for_a_leader() {
    let cluster = Cluster::new();
    let of_root = cluster.lists();
    let (between, key) = cluster.with_ca_between();
    let [of_between, against_leader] =
        [(1, None), (2, Some(2))].map(|(n, revoked)| list(&between, &key, (n, now()), revoked));
    fs::remove_file(cluster.crl()).unwrap();
    let agent = cluster.agent();
    let shown = chain(&talk(&cluster.leader(), &agent).unwrap());
    let numbers = |shown: &[_]| {
        let lists = named(agent.revocation_lists(shown)).into_iter();
        lists.map(|(_, number)| number).collect::<Vec<_>>()
    };
    assert_eq!(numbers(&shown), [None, None]);
    let names = named(agent.revocation_lists(&shown));
    assert_eq!(names[1], ("CN=between".into(), None));

    // This one alone locks nobody out, whoever has brought it.
    agent.take(&of_root, &shown).unwrap();
    assert_eq!(agent.check(&shown), Ok(()));
    talk(&cluster.leader(), &agent).unwrap();
    let first = numbers(&shown)[0].clone();
    assert!(first.is_some());
    assert_eq!(numbers(&shown), [first.clone(), None]);

    let notices = agent.take(&of_between, &shown).unwrap();
    let expected = ["has got a new list", "the CA \"CN=between\": number 1"];
    assert_one(&notices, Level::INFO, &expected);
    assert_eq!(numbers(&shown), [first.clone(), Some("1".into())]);
    assert_eq!(cluster.lists(), of_root.clone() + &of_between);
    // With a certificate that the first CA has signed itself, nobody sees the other one.
    let somebody = [cluster.machine.own(Kind::Metrics)];
    assert_eq!(numbers(&somebody), [first]);

    agent.take(&against_leader, &shown).unwrap();
    let agents = [agent, cluster.agent()];
    for agent in &agents {
        let error = agent.check(&shown).unwrap_err().error;
        assert_eq!(error, "your certificate has been revoked");
        assert_eq!(agent.check(&somebody), Ok(()));
        // So it cannot bring anything else.
        let error = agent.take(&of_between, &shown).unwrap_err();
        assert_eq!(error, "your certificate has been revoked");
        assert_eq!(agent.revocation_lists(&shown).len(), 1);
    }
    assert_eq!(cluster.lists(), of_root + &against_leader);
}

#[test]
fn an_agent_does_not_go_by_any_list_that_somebody_brings() {
    let cluster = Cluster::new();
    let root = cluster.machine.stolen();
    let of_root = cluster.lists();
    let more = |name| ca_below(&root, name, |_| {});
    let (other, other_key) = more("other");
    let (same_name, same_name_key) = more("between");
    let (between, key) = cluster.with_ca_between();
    let present = list(&between, &key, (5, now()), None);
    let scoped = |scope| with_scope(&between, &key, 6, scope, Some(2));
    let scoped_of_root = with_scope(&root.0, &root.1, 9, CrlScope::UserCertsOnly, None);
    let signed_by = |key: &KeyPair| list(&between, key, (6, now()), Some(2));
    let good = signed_by(&key);
    let shown = [cluster.machine.own(Kind::Leader), between.der().clone()];
    let somebody = [cluster.machine.own(Kind::Metrics)];
    // Whoever could change that has to know why.
    let not_for_all = "it is only for some of the certificates of this CA";
    for (what, brought, by, why) in [
        (
            "older",
            list(&between, &key, (4, now()), Some(2)),
            &shown[..],
            None,
        ),
        (
            "forged",
            signed_by(&KeyPair::generate().unwrap()),
            &shown,
            None,
        ),
        (
            "of a CA that is not shown",
            list(&other, &other_key, (6, now()), Some(2)),
            &shown,
            None,
        ),
        (
            "of one with the same name",
            list(&same_name, &same_name_key, (6, now()), Some(2)),
            &shown,
            None,
        ),
        (
            "only for some",
            scoped(CrlScope::UserCertsOnly),
            &shown,
            Some(not_for_all),
        ),
        (
            "for no certificates of clients",
            scoped(CrlScope::CaCertsOnly),
            &shown,
            Some(not_for_all),
        ),
        (
            "of a trusted CA, only for some",
            scoped_of_root,
            &shown,
            Some(not_for_all),
        ),
        ("from somebody else", good.clone(), &somebody, None),
    ] {
        for present in [&present, &String::new()] {
            fs::write(cluster.crl(), of_root.clone() + present).unwrap();
            let agent = cluster.agent();
            if what == "older" && present.is_empty() {
                continue;
            }
            let notices = agent.take(&brought, by).unwrap();
            match why {
                None => assert_eq!(notices, [], "{what}"),
                Some(why) => {
                    let expected = ["does not count here", why, "Add the list to"];
                    assert_one(&notices, Level::WARN, &expected);
                }
            }
            assert_eq!(agent.check(&shown), Ok(()), "{what}");
            assert_eq!(cluster.lists(), of_root.clone() + present, "{what}");
        }
    }
    // So this is not because of the other list or of the certificates.
    cluster.agent().take(&good, &shown).unwrap();
    assert!(cluster.agent().check(&shown).is_err());

    // With the lists of two CAs of the same name in the file, nobody would start.
    let name = root.0.params().distinguished_name.clone();
    let (between, key) = cluster.with_this_ca_between(|ca| ca.distinguished_name = name);
    fs::remove_file(cluster.crl()).unwrap();
    let agent = cluster.agent();
    let shown = [cluster.machine.own(Kind::Leader), between.der().clone()];
    assert_eq!(agent.check(&shown), Ok(()));
    let brought = list(&between, &key, (9, now()), None);
    assert_eq!(agent.take(&brought, &shown), Ok(vec![]));
    assert!(!cluster.crl().exists());
    assert_ne!(agent.take(&of_root, &shown), Ok(vec![]));
    assert_eq!(cluster.lists(), of_root);

    // Nobody would accept anything of this CA with such a list.
    let may_not_sign = |ca: &mut CertificateParams| {
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    };
    let (between, key) = cluster.with_this_ca_between(may_not_sign);
    fs::write(cluster.crl(), &of_root).unwrap();
    let agent = cluster.agent();
    let shown = chain(&talk(&cluster.leader(), &agent).unwrap());
    let mut as_if_it_might = between.params().clone();
    as_if_it_might.key_usages.clear();
    let signer = as_if_it_might.self_signed(&key).unwrap();
    let brought = list(&signer, &key, (1, now()), None);
    assert_eq!(agent.take(&brought, &shown), Ok(vec![]));
    assert_eq!(agent.check(&shown), Ok(()));
}

/// Some programs make lists that are not about all certificates of the CA. Somebody has to
/// put them on each machine.
#[test]
fn a_list_for_some_certificates_counts_if_it_is_in_the_file() {
    let cluster = Cluster::new();
    let root = cluster.machine.stolen();
    let (between, key) = cluster.with_ca_between();
    let shown = [cluster.machine.own(Kind::Leader), between.der().clone()];
    let users = |number, revoked| {
        let scope = CrlScope::UserCertsOnly;
        with_scope(&between, &key, number, scope, revoked)
    };
    let of_root = cluster.lists();
    fs::write(cluster.crl(), of_root.clone() + &users(1, None)).unwrap();
    let agent = cluster.agent();
    assert_eq!(agent.check(&shown), Ok(()));
    talk(&cluster.leader(), &agent).unwrap();
    // Somebody has chosen this kind for this machine, so a newer one is as good.
    let newer = users(2, Some(2));
    agent.take(&newer, &shown).unwrap();
    let error = agent.check(&shown).unwrap_err().error;
    assert_eq!(error, "your certificate has been revoked");
    assert_eq!(cluster.lists(), of_root.clone() + &newer);
    // It is not lost with the file.
    fs::write(cluster.crl(), &of_root).unwrap();
    let expected = ["the list of the CA \"CN=between\"", "has been taken out"];
    assert_one(&agent.refresh(), Level::WARN, &expected);
    assert!(agent.check(&shown).unwrap_err().error.contains("revoked"));
    assert_eq!(cluster.lists(), of_root + &newer);

    // The same with one of the CA that everybody trusts. The two have an answer about
    // everything on this way.
    let (root, root_key) = root;
    let cas = with_scope(&root, &root_key, 9, CrlScope::CaCertsOnly, None);
    let users = users(3, None);
    fs::write(cluster.crl(), cas.clone() + &users).unwrap();
    let agent = cluster.agent();
    assert_eq!(agent.check(&shown), Ok(()));
    fs::write(cluster.crl(), &users).unwrap();
    assert_one(&agent.refresh(), Level::WARN, &["has been taken out"]);
    assert_eq!(cluster.lists(), cas + &users);

    // Without an answer about a certificate, it could be revoked.
    for list in [
        with_scope(&between, &key, 9, CrlScope::CaCertsOnly, None),
        with_scope(&root, &root_key, 9, CrlScope::UserCertsOnly, None),
    ] {
        fs::write(cluster.crl(), list).unwrap();
        let agent = cluster.agent();
        for error in [
            agent.check(&shown).unwrap_err().error,
            talk(&cluster.leader(), &agent).err().unwrap(),
        ] {
            let expected = "no list of revoked certificates here says whether";
            assert!(error.contains(expected), "{error}");
        }
    }
}

/// See `a_service_does_not_go_back_to_an_older_list`.
#[test]
fn the_newest_list_of_a_ca_between_is_kept_as_well() {
    let cluster = Cluster::new();
    let (between, key) = cluster.with_ca_between();
    let [of_between, against_leader] =
        [(1, None), (2, Some(2))].map(|(n, revoked)| list(&between, &key, (n, now()), revoked));
    let of_root = cluster.lists();
    let newest = of_root.clone() + &against_leader;
    let agent = cluster.agent();
    let shown = chain(&talk(&cluster.leader(), &agent).unwrap());
    fs::write(cluster.crl(), &newest).unwrap();
    agent.refresh();
    for (lists, what) in [
        (
            of_root.clone() + &of_between,
            "has been replaced by number 1",
        ),
        (of_root, "has been taken out"),
    ] {
        fs::write(cluster.crl(), lists).unwrap();
        let expected = [
            "the list of the CA \"CN=between\"",
            what,
            "number 2, which is in use",
        ];
        assert_one(&agent.refresh(), Level::WARN, &expected);
        assert!(agent.check(&shown).unwrap_err().error.contains("revoked"));
        assert_eq!(cluster.lists(), newest);
        assert_eq!(agent.refresh(), []);
    }
}

#[test]
fn a_ca_without_a_list_warns_that_nothing_is_revoked() {
    let cluster = Cluster::new();
    let list = fs::read(cluster.crl()).unwrap();
    fs::remove_file(cluster.crl()).unwrap();
    let agent = cluster.agent();
    talk(&cluster.leader(), &agent).unwrap();
    let expected = ["there is no list of the CA", "still accepted"];
    assert_one(&agent.refresh(), Level::WARN, &expected);
    // Again every day, as it is easy to miss.
    cluster.wait(DAY - MINUTE);
    assert_eq!(agent.refresh(), []);
    cluster.wait(MINUTE);
    assert_one(&agent.refresh(), Level::WARN, &expected);
    fs::write(cluster.crl(), list).unwrap();
    assert_eq!(problems(&agent.refresh()), Vec::<&str>::new());
}

/// A list with the name of this CA that revokes this certificate or none.
fn list(
    ca: &Certificate,
    key: &KeyPair,
    (number, issued): (u64, SystemTime),
    revoked: Option<u64>,
) -> String {
    let list = CertificateRevocationListParams {
        this_update: issued.into(),
        next_update: (issued + DAY).into(),
        crl_number: number.into(),
        issuing_distribution_point: None,
        revoked_certs: revoked.map(revoke).into_iter().collect(),
        key_identifier_method: ca.params().key_identifier_method.clone(),
    };
    list.signed_by(ca, key).unwrap().pem().unwrap()
}

fn revoke(serial: u64) -> RevokedCertParams {
    RevokedCertParams {
        serial_number: serial.into(),
        revocation_time: now().into(),
        reason_code: None,
        invalidity_date: None,
    }
}

/// The same if it is only for some of the certificates of this CA.
fn with_scope(
    ca: &Certificate,
    key: &KeyPair,
    number: u64,
    scope: CrlScope,
    revoked: Option<u64>,
) -> String {
    let list = CertificateRevocationListParams {
        this_update: now().into(),
        next_update: (now() + DAY).into(),
        crl_number: number.into(),
        issuing_distribution_point: Some(CrlIssuingDistributionPoint {
            distribution_point: CrlDistributionPoint {
                uris: vec!["http://localhost/crl".into()],
            },
            scope: Some(scope),
        }),
        revoked_certs: revoked.map(revoke).into_iter().collect(),
        key_identifier_method: ca.params().key_identifier_method.clone(),
    };
    list.signed_by(ca, key).unwrap().pem().unwrap()
}

/// One with this many certificates, among them that of [`leader_of`].
fn long_list((ca, key): &(Certificate, KeyPair), number: u64, revoked: u64) -> String {
    let others = (1_000_000..1_000_000 + revoked - 1).map(revoke);
    let list = CertificateRevocationListParams {
        this_update: now().into(),
        next_update: (now() + 30 * DAY).into(),
        crl_number: number.into(),
        issuing_distribution_point: None,
        revoked_certs: others.chain([revoke(7)]).collect(),
        key_identifier_method: ca.params().key_identifier_method.clone(),
    };
    list.signed_by(ca, key).unwrap().pem().unwrap()
}

/// Whoever has the key of a CA between can make other CAs with any name, and lists that
/// say anything about their CA. Only the key that has signed a list says whose it is.
#[test]
fn nobody_can_push_the_list_of_another_ca_out_of_the_file() {
    let cluster = Cluster::new();
    let root = cluster.machine.stolen();
    let between = cluster.with_ca_between();
    let against_leader = list(&between.0, &between.1, (5, now()), Some(2));
    let genuine = cluster.lists() + &against_leader;
    let shown = [cluster.machine.own(Kind::Leader), between.0.der().clone()];
    let revoked = Err(Refused::forbidden("your certificate has been revoked"));
    // One that the trusted CA has signed for somebody else, and one below it, which have
    // the name of the CA between.
    let (evil, beside) = (
        ca_below(&root, "evil", |_| {}),
        ca_below(&root, "between", |_| {}),
    );
    let below = ca_below(&evil, "between", |_| {});
    for (signer, way) in [
        (&below, vec![below.0.der().clone(), evil.0.der().clone()]),
        (&beside, vec![beside.0.der().clone()]),
    ] {
        let forged = CertificateRevocationListParams {
            this_update: now().into(),
            next_update: (now() + DAY).into(),
            crl_number: 1_000_000u64.into(),
            issuing_distribution_point: None,
            revoked_certs: Vec::new(),
            key_identifier_method: KeyIdMethod::PreSpecified(between.0.key_identifier()),
        };
        let forged = forged
            .signed_by(&signer.0, &signer.1)
            .unwrap()
            .pem()
            .unwrap();
        let thief = [&[leader_of(signer)][..], &way].concat();
        for lists in [genuine.clone(), genuine.clone() + &forged] {
            fs::write(cluster.crl(), &lists).unwrap();
            let agent = cluster.agent();
            assert_eq!(agent.check(&shown), revoked);
            agent.take(&forged, &thief).unwrap();
            for agent in [agent.clone(), cluster.agent()] {
                assert_eq!(agent.check(&shown), revoked);
                agent.refresh();
                assert_eq!(agent.check(&shown), revoked);
                assert!(cluster.lists().contains(&against_leader));
            }
            // A newer one of the CA between goes into the file, not only into use.
            let newer = list(&between.0, &between.1, (6, now()), Some(2));
            let leader = [leader_of(&between), between.0.der().clone()];
            assert_ne!(agent.take(&newer, &leader), Ok(vec![]));
            assert!(cluster.lists().contains(&newer));
            assert_eq!(cluster.agent().check(&shown), revoked);
        }
    }
}

/// Another trusted CA with the same name has not signed the certificate, which says less
/// than that it is revoked.
#[test]
fn a_revoked_certificate_is_called_so_beside_a_ca_of_the_same_name() {
    let cluster = Cluster::new();
    let root = cluster.machine.stolen();
    let twin = root.0.params().clone();
    let twin = twin.self_signed(&KeyPair::generate().unwrap()).unwrap();
    cluster.revoke(&cluster.serial(Kind::Leader));
    let trusted = fs::read_to_string(cluster.machine.dir.trusted()).unwrap();
    let shown = [cluster.machine.own(Kind::Leader)];
    for cas in [trusted.clone() + &twin.pem(), twin.pem() + &trusted] {
        fs::write(cluster.machine.dir.trusted(), cas).unwrap();
        let refused = Err(Refused::forbidden("your certificate has been revoked"));
        assert_eq!(cluster.agent().check(&shown), refused);
    }
}

/// A CA can get another key under its old name. Lists of other programs often do not say
/// which key has signed them, and each of them is needed for what its key has signed.
#[test]
fn the_lists_of_two_cas_with_the_same_name_are_both_kept() {
    let cluster = Cluster::new();
    let root = cluster.machine.stolen();
    let of_root = cluster.lists();
    let [old, new] = [(); 2].map(|()| ca_below(&root, "same", |_| {}));
    cluster.replace_certificates(&old.0, &old.1, &old.0.pem());
    let dirs = [&old, &new].map(|(ca, key)| {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("ca.crt"), ca.pem()).unwrap();
        fs::write(dir.path().join("ca.key"), key.serialize_pem()).unwrap();
        dir
    });
    // The new one goes on from where the old one was.
    fs::write(dirs[1].path().join("crlnumber"), "2000\n").unwrap();
    let without_key = |dir: &tempfile::TempDir, serial: &Serial| {
        list_of_openssl(dir.path(), "sha256", "", serial)
    };
    let against_leader = without_key(&dirs[0], &cluster.serial(Kind::Leader));
    let of_new = without_key(&dirs[1], &Serial::from_bytes(&[3]));
    let shown = [cluster.machine.own(Kind::Leader), old.0.der().clone()];
    let leader_of_new = [leader_of(&new), new.0.der().clone()];
    let revoked = Err(Refused::forbidden("your certificate has been revoked"));
    for lists in [[&against_leader, &of_new], [&of_new, &against_leader]] {
        let [first, second] = lists.map(String::as_str);
        fs::write(cluster.crl(), of_root.clone() + first + second).unwrap();
        let agent = cluster.agent();
        assert_eq!(agent.check(&shown), revoked);
        fs::write(cluster.crl(), of_root.clone() + second + first).unwrap();
        assert_eq!(problems(&agent.refresh()), Vec::<&str>::new());
        assert_eq!(agent.check(&shown), revoked);
        // A newer one of the new CA replaces only its own.
        let newer = without_key(&dirs[1], &Serial::from_bytes(&[4]));
        assert_ne!(agent.take(&newer, &leader_of_new), Ok(vec![]));
        assert_eq!(agent.check(&shown), revoked);
        let lists = cluster.lists();
        assert!(
            lists.contains(&against_leader) && lists.contains(&newer),
            "{lists}"
        );
        assert!(!lists.contains(&of_new), "{lists}");
        assert_eq!(cluster.agent().check(&shown), revoked);
    }
}

/// The same number in the list of another CA with the same name is that of another
/// certificate.
#[test]
fn a_ca_of_the_same_name_does_not_revoke_the_own_certificate() {
    let cluster = Cluster::new();
    let root = cluster.machine.stolen();
    let [own, other] = [(); 2].map(|()| ca_below(&root, "same", |_| {}));
    cluster.replace_certificates(&own.0, &own.1, &own.0.pem());
    assert_eq!(cluster.serial(Kind::Agent), Serial::from_bytes(&[1]));
    let of_root = cluster.lists();
    fs::write(
        cluster.crl(),
        of_root.clone() + &list(&other.0, &other.1, (1, now()), Some(1)),
    )
    .unwrap();
    let agent = cluster.agent();
    assert_eq!(problems(&agent.refresh()), Vec::<&str>::new());
    fs::write(
        cluster.crl(),
        of_root + &list(&own.0, &own.1, (1, now()), Some(1)),
    )
    .unwrap();
    assert_one(&agent.refresh(), Level::ERROR, &["has been revoked"]);
    let files = cluster.machine.dir.files(Kind::Agent);
    assert!(files.server(Kind::Agent, cluster.clock()).is_err());
}

/// A program that writes the file every day replaces the list of a CA that nobody has
/// shown here yet. Once somebody has, a service knows which one is newer.
#[test]
fn whoever_writes_the_file_decides_about_lists_of_cas_that_nobody_has_shown() {
    let cluster = Cluster::new();
    let root = cluster.machine.stolen();
    let of_root = cluster.lists();
    let other = ca_below(&root, "other", |_| {});
    let lists: Vec<_> = (1..=3)
        .map(|n| list(&other.0, &other.1, (n, now()), Some(n + 10)))
        .collect();
    fs::write(cluster.crl(), of_root.clone() + &lists[0]).unwrap();
    let agent = cluster.agent();
    for list in [&lists[1], &lists[2], &String::new(), &lists[2]] {
        fs::write(cluster.crl(), of_root.clone() + list).unwrap();
        assert_eq!(problems(&agent.refresh()), Vec::<&str>::new());
        assert_eq!(cluster.lists(), of_root.clone() + list);
    }
    assert_eq!(
        agent.check(&[leader_of(&other), other.0.der().clone()]),
        Ok(())
    );
    fs::write(cluster.crl(), of_root.clone() + &lists[0]).unwrap();
    let expected = [
        "the list of the CA \"CN=other\"",
        "has been replaced by number 1",
        "number 3, which is in use",
    ];
    assert_one(&agent.refresh(), Level::WARN, &expected);
    assert_eq!(cluster.lists(), of_root + &lists[2]);
}

/// Whoever has the key of a CA between can make as many others below it as he likes. So
/// only lists of CAs that a trusted one has signed itself come from others.
#[test]
fn lists_of_cas_further_below_have_to_be_in_the_file() {
    let cluster = Cluster::new();
    let root = cluster.machine.stolen();
    let upper = ca_below(&root, "upper", |_| {});
    let lower = ca_below(&upper, "lower", |_| {});
    cluster.replace_certificates(&lower.0, &lower.1, &(lower.0.pem() + &upper.0.pem()));
    let shown = [
        cluster.machine.own(Kind::Leader),
        lower.0.der().clone(),
        upper.0.der().clone(),
    ];
    let agent = cluster.agent();
    assert_eq!(agent.check(&shown), Ok(()));
    let against_leader = list(&lower.0, &lower.1, (1, now()), Some(2));
    let expected = [
        "a new list of the CA \"CN=lower\"",
        "does not count here",
        "none of the trusted CAs has signed this CA itself",
        "Add the list to",
    ];
    let notices = agent.take(&against_leader, &shown).unwrap();
    assert_one(&notices, Level::WARN, &expected);
    // Not again on the same day.
    assert_eq!(agent.take(&against_leader, &shown), Ok(vec![]));
    assert_eq!(agent.check(&shown), Ok(()));
    let notices = agent.refresh();
    let about_lower = problems(&notices)
        .into_iter()
        .find(|text| text.contains("\"CN=lower\""));
    let about_lower = about_lower.unwrap_or_else(|| panic!("{notices:?}"));
    assert!(
        about_lower.contains("Add its newest list to"),
        "{about_lower}"
    );
    assert_ne!(
        agent.take(&list(&upper.0, &upper.1, (1, now()), None), &shown),
        Ok(vec![])
    );
    fs::write(cluster.crl(), cluster.lists() + &against_leader).unwrap();
    agent.refresh();
    let error = agent.check(&shown).unwrap_err();
    assert_eq!(
        error,
        Refused::forbidden("your certificate has been revoked")
    );
    // Another leader can go on, and brings nothing new.
    cluster.wait(DAY);
    let shown = [&[leader_of(&lower)][..], &shown[1..]].concat();
    assert_eq!(agent.take(&against_leader, &shown), Ok(vec![]));
    let newer = list(&lower.0, &lower.1, (2, now()), Some(2));
    assert_one(&agent.take(&newer, &shown).unwrap(), Level::WARN, &expected);
}

/// Each CA that a trusted one has signed has room for one list of its own, and all of them
/// together for half of the file. Then a list that revokes one of them still counts. That
/// of a revoked CA takes no room any more, but stays: the CA can have another certificate
/// with the same key.
#[test]
fn lists_of_cas_between_have_room_of_their_own() {
    let cluster = Cluster::new();
    let root = cluster.machine.stolen();
    let cas: Vec<_> = (0..5u64)
        .map(|n| {
            let number = |params: &mut CertificateParams| {
                params.serial_number = Some((40 + n).into());
            };
            ca_below(&root, &format!("ca{n}"), number)
        })
        .collect();
    let shown: Vec<_> = cas
        .iter()
        .map(|ca| vec![leader_of(ca), ca.0.der().clone()])
        .collect();
    // Another CA with the name of the root has revoked nothing of it.
    let twin_key = KeyPair::generate().unwrap();
    let twin = root.0.params().clone().self_signed(&twin_key).unwrap();
    let trusted = cluster.machine.dir.trusted();
    fs::write(
        &trusted,
        fs::read_to_string(&trusted).unwrap() + &twin.pem(),
    )
    .unwrap();
    let of_twin = list(&twin, &twin_key, (1, now()), Some(41));
    fs::write(cluster.crl(), cluster.lists() + &of_twin).unwrap();
    let agent = cluster.agent();
    let about = |notices: &[Notice], part: &str| {
        let about = notices.iter().filter(|notice| notice.text.contains(part));
        about
            .map(|notice| (notice.level, notice.text.clone()))
            .collect::<Vec<_>>()
    };
    let (for_one, for_all) = (Files::ROOM_FOR_ONE_CA, Files::ROOM_FOR_CAS_BETWEEN);
    let huge = long_list(&cas[0], 1, 5_000);
    assert!(huge.len() > for_one);
    let notices = agent.take(&huge, &shown[0]).unwrap();
    let [(level, text)] = &about(&notices, "does not count here")[..] else {
        panic!("{notices:?}");
    };
    assert_eq!(*level, Level::WARN);
    let room = format!("there is only room for {for_one}");
    for part in ["\"CN=ca0\"", &room, "Add the list to"] {
        assert!(text.contains(part), "{text}");
    }
    assert_eq!(agent.check(&shown[0]), Ok(()));
    let long: Vec<_> = cas.iter().map(|ca| long_list(ca, 2, 4_200)).collect();
    assert!((4 * long[0].len()..5 * long[0].len()).contains(&for_all));
    for (list, shown) in long.iter().zip(&shown).take(4) {
        assert!(list.len() < for_one);
        agent.take(list, shown).unwrap();
        assert!(agent.check(shown).is_err());
    }
    let notices = agent.take(&long[4], &shown[4]).unwrap();
    let [(_, text)] = &about(&notices, "does not count here")[..] else {
        panic!("{notices:?}");
    };
    let room = format!("there is only room for {for_all}");
    assert!(text.contains(&room), "{text}");
    assert_eq!(agent.check(&shown[4]), Ok(()));
    // Not again on the same day.
    let notices = agent.take(&long[4], &shown[4]).unwrap();
    assert_eq!(about(&notices, "does not count here"), []);
    cluster.revoke(&Serial::read(cas[0].0.der()).unwrap());
    agent.refresh();
    agent.take(&long[4], &shown[4]).unwrap();
    assert!(agent.check(&shown[4]).is_err());
    let lists = cluster.lists();
    assert!(lists.contains(&long[0]) && lists.contains(&long[4]));
    // The same key can be in another certificate of the CA, and its list still counts.
    let mut again = CertificateParams::default();
    again.distinguished_name.push(DnType::CommonName, "ca0");
    again.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    again.serial_number = Some(1_000u64.into());
    let again = again.signed_by(&cas[0].1, &root.0, &root.1).unwrap();
    let with_again = |number| [leader_numbered(&cas[0], number), again.der().clone()];
    assert!(agent.check(&with_again(7)).is_err());
    assert_eq!(agent.check(&with_again(8)), Ok(()));
}

/// CAs that the one of the cluster has signed. A [`long_list`] of that one revokes them if
/// their numbers begin with a million.
fn cas_below(cluster: &Cluster, name: &str, first: u64) -> [(Certificate, KeyPair); 4] {
    let root = cluster.machine.stolen();
    std::array::from_fn(|n| {
        let number = Some((first + n as u64).into());
        let change = |params: &mut CertificateParams| params.serial_number = number;
        ca_below(&root, &format!("{name}{n}"), change)
    })
}

/// What a leader with this number shows whose certificate this CA has signed.
fn shown_by(ca: &(Certificate, KeyPair), number: u64) -> [CertificateDer<'static>; 2] {
    [leader_numbered(ca, number), ca.0.der().clone()]
}

/// Somebody brings a list that counts from now on.
#[track_caller]
fn bring(agent: &ServerFiles, list: &str, by: &[CertificateDer<'static>]) {
    let notices = agent.take(list, by).unwrap();
    assert_eq!(problems(&notices), Vec::<&str>::new());
    assert_eq!(notices.len(), 1, "{notices:?}");
}

/// Whoever had the keys of some CAs until they were revoked must not leave the file full of
/// their lists. The largest ones go, as then the most of the others stay.
#[test]
fn lists_of_revoked_cas_take_little_room_in_the_file() {
    let cluster = Cluster::new();
    let root = cluster.machine.stolen();
    let by_root = [cluster.machine.own(Kind::Leader)];
    let bad = cas_below(&cluster, "bad", 1_000_000);
    let lists: Vec<_> = [4_200, 4_210, 1_500, 4_220]
        .iter()
        .zip(&bad)
        .map(|(certificates, ca)| long_list(ca, 1, *certificates))
        .collect();
    let agent = cluster.agent();
    for (ca, list) in bad.iter().zip(&lists) {
        bring(&agent, list, &shown_by(ca, 8));
    }
    assert_eq!(cluster.stores(&lists), [true; 4]);
    bring(&agent, &long_list(&root, 50, 10), &by_root);
    assert!(agent.check(&shown_by(&bad[2], 8)).is_err());
    assert_eq!(cluster.stores(&lists), [false, false, true, false]);

    let assert_said = |notices: &[Notice]| {
        let problems = problems(notices);
        assert_eq!(problems.len(), 3, "{problems:?}");
        for (text, n) in problems.iter().zip([0, 1, 3]) {
            let ca = format!("for the list of the CA \"CN=bad{n}\"");
            for part in [
                "there is no room in",
                &ca,
                "only counts until the next start",
            ] {
                assert!(text.contains(part), "{part:?}: {text}");
            }
        }
    };
    assert_said(&agent.refresh());
    // The file stays as it is until there is something new for it.
    let file = || {
        let file = fs::metadata(cluster.crl()).unwrap();
        (file.ino(), file.modified().unwrap())
    };
    let before = file();
    cluster.wait(DAY - MINUTE);
    assert_eq!(agent.refresh(), []);
    cluster.wait(MINUTE);
    assert_said(&agent.refresh());
    assert_eq!(file(), before);
    bring(&agent, &long_list(&root, 51, 10), &by_root);
    assert_eq!(cluster.stores(&lists), [false, false, true, false]);

    // Such a CA can have another certificate with the same key.
    let mut again = CertificateParams::default();
    again.distinguished_name.push(DnType::CommonName, "bad0");
    again.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let again = again.signed_by(&bad[0].1, &root.0, &root.1).unwrap();
    let with_again = [leader_of(&bad[0]), again.der().clone()];
    assert!(agent.check(&with_again).is_err());

    // After a start, nobody knows that the last one is of a revoked CA. But the others have
    // enough room.
    let agent = cluster.agent();
    assert_eq!(agent.check(&with_again), Ok(()));
    let good = cas_below(&cluster, "good", 40);
    for ca in &good[..3] {
        let list = long_list(ca, 1, 4_200);
        bring(&agent, &list, &shown_by(ca, 8));
        assert_eq!(cluster.stores(&[list]), [true]);
    }
}

/// The CAs that somebody trusts come first, even if one has revoked very many certificates.
#[test]
fn lists_of_revoked_cas_only_get_the_room_that_others_leave() {
    let cluster = Cluster::new();
    let root = cluster.machine.stolen();
    let by_root = [cluster.machine.own(Kind::Leader)];
    let [bad, ..] = cas_below(&cluster, "bad", 1_000_000);
    let good = cas_below(&cluster, "good", 40);
    let of_bad = long_list(&bad, 1, 1_500);
    let agent = cluster.agent();
    bring(&agent, &of_bad, &shown_by(&bad, 8));
    let of_good: Vec<_> = good[..3].iter().map(|ca| long_list(ca, 1, 4_300)).collect();
    for (ca, list) in good.iter().zip(&of_good) {
        bring(&agent, list, &shown_by(ca, 8));
    }
    let of_root = long_list(&root, 50, 10);
    bring(&agent, &of_root, &by_root);
    assert_eq!(cluster.stores(std::slice::from_ref(&of_bad)), [true]);

    let of_root = long_list(&root, 51, 21_000);
    let others = [&of_good[..], std::slice::from_ref(&of_root)].concat();
    let size = others.concat().len();
    let too_large = MAX_BYTES as usize + 1;
    assert!((size..size + of_bad.len()).contains(&too_large), "{size}");
    bring(&agent, &of_root, &by_root);
    assert_eq!(cluster.stores(&others), [true; 4]);
    assert_eq!(cluster.stores(&[of_bad]), [false]);
    let agent = cluster.agent();
    for ca in &good[..3] {
        assert!(agent.check(&shown_by(ca, 7)).is_err());
        assert_eq!(agent.check(&shown_by(ca, 8)), Ok(()));
    }
}

/// A list that has the name of the CA, but this one has not signed it.
fn forged(cluster: &Cluster, number: u64) -> String {
    let (ca, _) = cluster.machine.stolen();
    list(&ca, &KeyPair::generate().unwrap(), (number, now()), None)
}

#[test]
fn a_forged_list_is_not_used() {
    let cluster = Cluster::new();
    let agent = cluster.agent();
    let forged = forged(&cluster, 99);
    let good = fs::read_to_string(cluster.crl()).unwrap();
    for content in [forged.clone(), good.clone() + &forged, forged + &good] {
        fs::write(cluster.crl(), content).unwrap();
        agent.refresh();
        let expected = ["same name has signed, but with another key"];
        cluster.wait(DAY);
        assert_one(&agent.refresh(), Level::ERROR, &expected);
        let files = cluster.machine.dir.files(Kind::Agent);
        assert!(files.server(Kind::Agent, cluster.clock()).is_err());
    }
}

/// The days are those of the manual.
#[test]
fn it_is_time_for_the_next_certificate_in_the_last_third_of_a_life() {
    for (kind, days) in [
        (Kind::Agent, 30),
        (Kind::Server, 30),
        (Kind::Leader, 30),
        (Kind::Metrics, 10),
    ] {
        let cluster = Cluster::new();
        let files = cluster.machine.dir.files(kind);
        let refresh: Box<dyn Fn() -> Vec<Notice>> = match kind {
            Kind::Agent | Kind::Server => {
                let files = files.server(kind, cluster.clock()).unwrap();
                Box::new(move || files.refresh())
            }
            _ => {
                let files = files.client(kind, Kind::Agent, cluster.clock()).unwrap();
                Box::new(move || files.refresh())
            }
        };
        // Lists get old as well.
        let refresh = || {
            let mut notices = refresh();
            notices.retain(|notice| !notice.text.starts_with("the list of the CA"));
            notices
        };
        let end = cluster.now() + Lifetime::longest(kind).as_duration();
        // It begins 5 minutes early.
        cluster.wait_until(end - days * DAY - 5 * MINUTE);
        assert_eq!(refresh(), [], "{kind}");
        cluster.wait(5 * MINUTE);
        let renew = format!("certs renew {kind}");
        let expected = ["is only valid until", renew.as_str()];
        assert_one(&refresh(), Level::WARN, &expected);
        assert_eq!(refresh(), []);
        cluster.wait(DAY - MINUTE);
        assert_eq!(refresh(), []);
        cluster.wait(MINUTE);
        assert_one(&refresh(), Level::WARN, &expected);
        cluster.wait_until(end);
        let ended = ["nobody accepts it any more", renew.as_str()];
        assert_one(&refresh(), Level::ERROR, &ended);
        cluster.renew(kind);
        assert_eq!(problems(&refresh()), Vec::<&str>::new());
    }
}

/// A cluster in which nobody revokes anything must not stop.
#[test]
fn an_old_list_is_a_warning_and_nothing_else() {
    let cluster = Cluster::new();
    let old = fs::read(cluster.crl()).unwrap();
    cluster.wait(360 * DAY);
    cluster.renew(Kind::Agent);
    cluster.renew(Kind::Leader);
    // Nobody has copied the new one.
    fs::write(cluster.crl(), old).unwrap();
    let (agent, leader) = (cluster.agent(), cluster.leader());
    assert_eq!(agent.refresh(), []);
    cluster.wait(5 * DAY);
    let expected = ["the list of the CA", "was to be replaced by"];
    assert_one(&agent.refresh(), Level::WARN, &expected);
    talk(&leader, &agent).unwrap();
    assert_eq!(agent.refresh(), []);
}

/// Both sides know in advance whether a test can end before their certificates do.
#[test]
fn a_certificate_has_to_last_for_a_test() {
    let cluster = Cluster::new();
    cluster.renew_for(Kind::Leader, Some("10d"));
    cluster.renew_for(Kind::Agent, Some("20d"));
    let leader = cluster.leader();
    let agent = cluster.machine.own(Kind::Agent);
    assert_eq!(leader.lasts(6 * DAY), Ok(None));
    let error = leader.lasts(11 * DAY).unwrap_err();
    for part in [
        "is only valid until",
        "certs renew leader",
        "The test would take longer",
    ] {
        assert!(error.contains(part), "{error}");
    }
    // No other one would be better.
    let known = leader.lasts(91 * DAY).unwrap().unwrap();
    assert!(known.contains("while the test runs"), "{known}");

    assert_eq!(leader.server_lasts(&agent, 13 * DAY), Ok(None));
    let error = leader.server_lasts(&agent, 21 * DAY).unwrap_err();
    assert!(error.contains("certs renew agent"), "{error}");
    let known = leader.server_lasts(&agent, 366 * DAY).unwrap().unwrap();
    assert!(known.contains("while the test runs"), "{known}");
    // It ends soon anyway.
    cluster.wait(14 * DAY);
    let known = leader.server_lasts(&agent, DAY).unwrap().unwrap();
    assert!(known.contains("certs renew agent"), "{known}");
    assert!(leader.server_lasts(b"nonsense", DAY).is_err());
}

/// Somebody has to look at the files, or whatever is revoked later would be accepted.
#[test]
fn nobody_goes_on_with_files_that_nobody_looks_at_any_more() {
    let cluster = Cluster::new();
    let fails = Arc::new(AtomicBool::new(false));
    let clock = {
        let (fails, clock) = (fails.clone(), cluster.clock());
        Clock::new(move || match fails.load(Ordering::Relaxed) {
            true => panic!("expected"),
            false => clock.now(),
        })
    };
    let files = |kind| cluster.machine.dir.files(kind);
    let agent = files(Kind::Agent).server(Kind::Agent, clock.clone());
    let leader = files(Kind::Leader).client(Kind::Leader, Kind::Agent, clock);
    let (agent, leader) = (agent.unwrap(), leader.unwrap());
    let client = [cluster.machine.own(Kind::Leader)];
    assert_eq!(agent.check(&client), Ok(()));
    assert_eq!(leader.lasts(MINUTE), Ok(None));

    fails.store(true, Ordering::Relaxed);
    let looks = {
        let (agent, leader) = (agent.clone(), leader.clone());
        [
            std::thread::spawn(move || agent.refresh()),
            std::thread::spawn(move || leader.refresh()),
        ]
    };
    for look in looks {
        look.join().unwrap_err();
    }
    fails.store(false, Ordering::Relaxed);
    let refused = agent.check(&client).unwrap_err();
    assert_eq!(refused.status, 503);
    for (error, who) in [
        (refused.error, "this agent cannot look"),
        (leader.lasts(MINUTE).unwrap_err(), "cannot look"),
    ] {
        assert!(error.starts_with(who), "{error}");
        assert!(error.ends_with("has to be started again"), "{error}");
    }
}

#[test]
fn nobody_starts_with_a_revoked_certificate() {
    let cluster = Cluster::new();
    let running = cluster.agent();
    cluster.revoke(&cluster.serial(Kind::Agent));
    let files = cluster.machine.dir.files(Kind::Agent);
    let error = files.server(Kind::Agent, cluster.clock()).err().unwrap();
    let error = error.to_string();
    for part in ["agent.crt", "has been revoked", "certs renew agent"] {
        assert!(error.contains(part), "{error}");
    }
    // One that runs goes on, as others refuse it. It says so, and uses the new list.
    let notices = running.refresh();
    let expected = ["agent.crt has been revoked", "certs renew agent"];
    let errors: Vec<_> = notices
        .into_iter()
        .filter(|n| n.level == Level::ERROR)
        .collect();
    assert_one(&errors, Level::ERROR, &expected);
    cluster.renew(Kind::Agent);
    assert_eq!(problems(&running.refresh()), Vec::<&str>::new());

    // Another CA can use the same numbers.
    let cluster = Cluster::new();
    let (root, root_key) = cluster.machine.stolen();
    cluster.with_ca_between();
    assert_eq!(cluster.serial(Kind::Agent).to_string(), "01");
    let of_root = list(&root, &root_key, (9, now()), Some(1));
    fs::write(cluster.crl(), of_root).unwrap();
    assert_eq!(cluster.agent().refresh(), []);
}
