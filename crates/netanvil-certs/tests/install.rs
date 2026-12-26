//! A certificate comes back to the machine with its key.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::*;
use netanvil_certs::{files, Ca, Clock, Delivery, Error, Fingerprint, Scope};
use netanvil_serve::Kind;
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair, SanType};

/// An agent that has asked for a certificate.
fn waiting_agent() -> Machine {
    let machine = Machine::empty();
    let addresses = ["agent.example", "10.0.0.2"].map(|address| address.parse().unwrap());
    machine.dir.new_request(Kind::Agent, &addresses).unwrap();
    machine
}

/// Have the request of a machine signed. `name` is that of the certificate.
fn signed(cluster: &Machine, machine: &Machine, kind: Kind, name: &str) -> PathBuf {
    let request = fs::read_to_string(machine.dir.request(kind)).unwrap();
    let mark = format!("netanvil:{kind}:{name}");
    cluster.sign(&request, &mark, None).unwrap()
}

/// A machine that has everything, and the cluster that it belongs to.
fn agent_of_a_cluster() -> (Machine, Machine) {
    let (cluster, machine) = (Machine::new(Scope::Cluster, &[]), waiting_agent());
    let files = [
        signed(&cluster, &machine, Kind::Agent, "first"),
        cluster.dir.trusted(),
    ];
    let delivery = machine.dir.delivery(&files, now()).unwrap();
    delivery.install().unwrap();
    (cluster, machine)
}

fn fingerprint(ca: &Machine) -> Fingerprint {
    Fingerprint::of(&ca.trusted())
}

fn names(machine: &Machine) -> Vec<String> {
    let files = fs::read_dir(machine.dir.path()).unwrap();
    let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
    let mut names: Vec<_> = names.collect();
    names.sort();
    names
}

#[test]
fn a_new_machine_gets_its_certificate_and_a_ca() {
    let cluster = Machine::new(Scope::Cluster, &[]);
    let certificate_and_ca = |machine: &Machine| {
        let certificate = signed(&cluster, machine, Kind::Agent, "a");
        [certificate, cluster.dir.trusted()]
    };
    let machine = waiting_agent();
    let mut files = certificate_and_ca(&machine);
    let before = contents(machine.tmp.path());
    let look = |files: &[PathBuf]| {
        let delivery = machine.dir.delivery(files, now()).unwrap();
        let mark = &delivery.details().unwrap().mark;
        assert_eq!(mark.to_string(), "netanvil:agent:a");
        assert_eq!(delivery.new_cas(), [fingerprint(&cluster)]);
        assert_eq!(delivery.lost_cas(), []);
        // Somebody may still say no.
        assert_eq!(contents(machine.tmp.path()), before);
        delivery
    };
    look(&files);
    files.reverse();
    look(&files).install().unwrap();

    let expected = [
        "agent.crt",
        "agent.csr",
        "agent.key",
        "ca.crt",
        "certs.lock",
    ];
    assert_eq!(names(&machine), expected);
    assert_eq!(machine.own(Kind::Agent), certificate(&files[1]));
    assert_eq!(machine.trusted(), cluster.trusted());
    let files = machine.dir.files(Kind::Agent);
    files.server(Kind::Agent, Clock::new(now)).unwrap();
}

#[test]
fn the_next_certificate_replaces_the_last_one() {
    let (cluster, machine) = agent_of_a_cluster();
    let first = fs::read(machine.dir.certificate(Kind::Agent)).unwrap();
    let next = [signed(&cluster, &machine, Kind::Agent, "second")];
    let install = || {
        let delivery = machine.dir.delivery(&next, now()).unwrap();
        assert_eq!((delivery.new_cas(), delivery.lost_cas()), (vec![], vec![]));
        delivery.install().unwrap();
    };
    install();
    assert_eq!(machine.own(Kind::Agent), certificate(&next[0]));
    let old = fs::read(machine.dir.path().join("agent.crt.old")).unwrap();
    assert_eq!(old, first);
    // Nothing else has changed.
    let expected = [
        "agent.crt",
        "agent.crt.old",
        "agent.csr",
        "agent.key",
        "ca.crt",
        "certs.lock",
    ];
    assert_eq!(names(&machine), expected);
    // Nor does it lose the old one if somebody does it twice.
    let before = contents(machine.dir.path());
    install();
    assert_eq!(contents(machine.dir.path()), before);
}

#[test]
fn a_change_of_the_ca_is_shown() {
    let (cluster, machine) = agent_of_a_cluster();
    let other = Machine::new(Scope::Cluster, &[]);
    let certificate = signed(&other, &machine, Kind::Agent, "a");

    // Both for a while.
    let both = machine.tmp.path().join("both.crt");
    let pem = |ca: &Machine| fs::read(ca.dir.trusted()).unwrap();
    fs::write(&both, [pem(&cluster), pem(&other)].concat()).unwrap();
    let files = [certificate.clone(), both];
    let delivery = machine.dir.delivery(&files, now()).unwrap();
    assert_eq!(delivery.new_cas(), [fingerprint(&other)]);
    assert_eq!(delivery.lost_cas(), []);

    let files = [certificate, other.dir.trusted()];
    let delivery = machine.dir.delivery(&files, now()).unwrap();
    assert_eq!(delivery.new_cas(), [fingerprint(&other)]);
    assert_eq!(delivery.lost_cas(), [fingerprint(&cluster)]);
    delivery.install().unwrap();
    assert_eq!(machine.trusted(), other.trusted());
    let old = fs::read(machine.dir.path().join("ca.crt.old")).unwrap();
    assert_eq!(old, pem(&cluster));
}

/// A certificate for the key of the agent on this machine, but not as this program
/// makes them.
fn odd(cluster: &Machine, machine: &Machine, name: &str, params: CertificateParams) -> PathBuf {
    let key = fs::read_to_string(machine.dir.key(Kind::Agent)).unwrap();
    let key = KeyPair::from_pem(&key).unwrap();
    let (ca, ca_key) = cluster.stolen();
    let certificate = params.signed_by(&key, &ca, &ca_key).unwrap();
    let path = machine.tmp.path().join(name);
    fs::write(&path, certificate.pem()).unwrap();
    path
}

fn params(names: &[&str], marks: &[&str], usage: ExtendedKeyUsagePurpose) -> CertificateParams {
    let names: Vec<_> = names.iter().map(|name| name.to_string()).collect();
    let mut params = CertificateParams::new(names).unwrap();
    let marks = marks.iter().map(|mark| (*mark).try_into().unwrap());
    params.subject_alt_names.extend(marks.map(SanType::URI));
    params.extended_key_usages = vec![usage];
    params
}

#[test]
fn what_does_not_fit_changes_nothing() {
    use ExtendedKeyUsagePurpose::{ClientAuth, ServerAuth};
    let (cluster, machine) = agent_of_a_cluster();
    let ca = cluster.dir.trusted();
    let own = signed(&cluster, &machine, Kind::Agent, "own");
    let elsewhere = signed(&cluster, &waiting_agent(), Kind::Agent, "elsewhere");
    let leader = Machine::empty();
    leader.dir.new_request(Kind::Leader, &[]).unwrap();
    let leader = signed(&cluster, &leader, Kind::Leader, "leader");
    let other = Machine::new(Scope::Cluster, &[]);
    let of_another_ca = signed(&other, &machine, Kind::Agent, "other");
    let copy = |name: &str, content: Vec<u8>| {
        let path = machine.tmp.path().join(name);
        fs::write(&path, content).unwrap();
        path
    };
    let read = |path: &Path| fs::read(path).unwrap();
    let mixed = copy("mixed.crt", [read(&ca), read(&elsewhere)].concat());
    let key = copy("own.key", read(&machine.dir.key(Kind::Agent)));
    let agent = "netanvil:agent:a";
    let odd = |name, params| odd(&cluster, &machine, name, params);
    let without_mark = odd("1.crt", params(&["agent.example"], &[], ServerAuth));
    let nowhere = odd("2.crt", params(&[], &[agent], ServerAuth));
    let of_a_client = odd("3.crt", params(&["agent.example"], &[agent], ClientAuth));
    let nothing = machine.tmp.path().join("nothing.crt");

    let before = contents(machine.tmp.path());
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    let time = now();
    for (files, time, expected) in [
        (vec![&nothing], time, "nothing.crt"),
        (vec![&key], time, "neither a certificate nor a list"),
        (vec![&elsewhere], time, "agent.key: this is not the key of"),
        (
            vec![&elsewhere, &ca],
            time,
            "agent.key: this is not the key of",
        ),
        (vec![&leader], time, "certs request --as leader"),
        (vec![&own, &elsewhere], time, "so has another one"),
        (vec![&own, &ca, &ca], time, "so has another one"),
        (vec![&own, &mixed], time, "not that of a CA"),
        (vec![&of_another_ca], time, "another CA has signed it"),
        (vec![&of_another_ca, &ca], time, "another CA has signed it"),
        // It has the right key and CA, but the machine would lose its leader.
        (
            vec![&own, &other.dir.trusted()],
            time,
            "another CA has signed it",
        ),
        (vec![&without_mark], time, "has no mark"),
        (vec![&nowhere], time, "needs the names or IP addresses"),
        (vec![&of_a_client], time, "is not for a server"),
        (vec![&own], time + 366 * DAY, "certs renew agent"),
        (vec![&own], time - DAY, "check the clock of this machine"),
        (vec![&own], time + 6 * 365 * DAY, "certs renew ca"),
    ] {
        let files: Vec<_> = files.into_iter().cloned().collect();
        let Err(error) = machine.dir.delivery(&files, time) else {
            panic!("accepted instead of: {expected}");
        };
        let error = error.to_string();
        assert!(error.contains(expected), "{expected}: {error}");
        assert!(!error.contains("PRIVATE KEY"), "{error}");
        assert_eq!(contents(machine.tmp.path()), before, "{expected}");
    }
    // Only this is right.
    machine.dir.delivery(&[own, ca], time).unwrap();

    let new = waiting_agent();
    let own = signed(&cluster, &new, Kind::Agent, "new");
    let error = new.dir.delivery(&[own], time).err().unwrap().to_string();
    assert!(error.contains("trusts no CA yet. Copy ca.crt"), "{error}");
    assert!(!new.dir.trusted().exists());
}

/// In a company, there often is another CA between the one that everybody trusts and the
/// certificates.
#[test]
fn a_certificate_can_come_with_the_ca_between() {
    let (cluster, machine) = agent_of_a_cluster();
    let (root, root_key) = cluster.stolen();
    let mut between = CertificateParams::new([]).unwrap();
    between.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let between_key = KeyPair::generate().unwrap();
    let between = between.signed_by(&between_key, &root, &root_key).unwrap();
    let key = fs::read_to_string(machine.dir.key(Kind::Agent)).unwrap();
    let key = KeyPair::from_pem(&key).unwrap();
    let usage = ExtendedKeyUsagePurpose::ServerAuth;
    let own = params(&["agent.example"], &["netanvil:agent:a"], usage);
    let own = own.signed_by(&key, &between, &between_key).unwrap();
    let file = |name: &str, content: String| {
        let path = machine.tmp.path().join(name);
        fs::write(&path, content).unwrap();
        [path]
    };
    let alone = file("alone.crt", own.pem());
    let error = machine.dir.delivery(&alone, now()).err().unwrap();
    let error = error.to_string();
    let reason = "another CA has signed it, or the one between them is missing in the file";
    assert!(error.contains(reason), "{error}");
    // Nobody would accept it, and what is there now stays.
    let many = file("many.crt", own.pem() + &between.pem().repeat(4));
    let error = machine.dir.delivery(&many, now()).err().unwrap();
    let error = error.to_string();
    let reason = "4 other certificates come with it, and no more than 3 are accepted";
    assert!(error.contains(reason), "{error}");
    let both = file("both.crt", own.pem() + &between.pem());
    machine
        .dir
        .delivery(&both, now())
        .unwrap()
        .install()
        .unwrap();
    let clock = Clock::new(now);
    let service = machine.dir.files(Kind::Agent).server(Kind::Agent, clock);
    service.unwrap();
    let chain = [between.der().clone()];
    let accepted = server(&cluster.trusted(), own.der(), &chain, "agent.example");
    assert_eq!(accepted, Ok(()));
}

/// Somebody else could have chosen the CA, or have the key.
#[test]
fn a_machine_that_others_can_change_gets_nothing() {
    let (cluster, machine) = agent_of_a_cluster();
    let next = [signed(&cluster, &machine, Kind::Agent, "next")];
    let dir = &machine.dir;
    for (path, mode, usual) in [
        (dir.path().to_path_buf(), 0o777, 0o700),
        (dir.trusted(), 0o666, 0o600),
        (dir.key(Kind::Agent), 0o644, 0o600),
    ] {
        let chmod = |mode| fs::set_permissions(&path, fs::Permissions::from_mode(mode));
        chmod(mode).unwrap();
        let error = dir.delivery(&next, now()).err().unwrap();
        assert!(
            matches!(&error, Error::File { path: p, .. } if *p == path),
            "{error}"
        );
        chmod(usual).unwrap();
    }
    dir.delivery(&next, now()).unwrap();
}

/// A service that has its key by way of a group can read them as well.
#[test]
fn only_certificates_are_written_and_all_can_read_them() {
    let (cluster, machine) = (Machine::new(Scope::Cluster, &[]), waiting_agent());
    let (certificate, ca) = (
        signed(&cluster, &machine, Kind::Agent, "a"),
        cluster.dir.trusted(),
    );
    let key = fs::read_to_string(machine.dir.key(Kind::Agent)).unwrap();
    let mut files = Vec::new();
    for (name, path) in [("1", &certificate), ("2", &ca)] {
        let with_more = machine.tmp.path().join(name);
        let pem = fs::read_to_string(path).unwrap();
        fs::write(&with_more, format!("a note\n{pem}{key}")).unwrap();
        files.push(with_more);
    }
    machine
        .dir
        .delivery(&files, now())
        .unwrap()
        .install()
        .unwrap();
    let read = |path: PathBuf| fs::read_to_string(path).unwrap();
    let installed = read(machine.dir.certificate(Kind::Agent));
    assert_eq!(installed, fs::read_to_string(certificate).unwrap());
    assert_eq!(read(machine.dir.trusted()), read(ca));
    for (path, mode) in [
        (machine.dir.certificate(Kind::Agent), 0o644),
        (machine.dir.trusted(), 0o644),
        (machine.dir.key(Kind::Agent), 0o600),
    ] {
        let found = path.metadata().unwrap().permissions().mode() & 0o7777;
        assert_eq!(found, mode, "{path:?}");
    }
}

/// The first of these files could still be written.
#[test]
fn what_cannot_be_kept_is_not_replaced() {
    let (_, machine) = agent_of_a_cluster();
    let other = Machine::new(Scope::Cluster, &[]);
    let files = [
        signed(&other, &machine, Kind::Agent, "a"),
        other.dir.trusted(),
    ];
    let in_the_way = machine.dir.path().join("agent.crt.old");
    fs::create_dir(&in_the_way).unwrap();
    let [trusted, own] = [machine.trusted(), machine.own(Kind::Agent)];
    let install = || machine.dir.delivery(&files, now()).unwrap().install();
    install().unwrap_err();
    assert_eq!(machine.trusted(), trusted);
    assert_eq!(machine.own(Kind::Agent), own);
    fs::remove_dir(in_the_way).unwrap();
    install().unwrap();
    assert_eq!(machine.trusted(), other.trusted());
    // Nothing that is not finished stays.
    assert!(names(&machine).iter().all(|name| !name.contains("new")));
}

/// Whoever has agreed to a change has seen what is there now.
#[test]
fn a_change_by_somebody_else_is_not_undone() {
    let (cluster, machine) = agent_of_a_cluster();
    let other = Machine::new(Scope::Cluster, &[]);
    let dir = &machine.dir;
    let next = [signed(&cluster, &machine, Kind::Agent, "next")];
    let refused = |delivery: Delivery| {
        let error = delivery.install().unwrap_err().to_string();
        assert!(error.contains("somebody else has just changed"), "{error}");
    };
    let own = [dir.trusted(), dir.key(Kind::Agent)];
    for (path, content) in [
        (&own[0], fs::read(other.dir.trusted()).unwrap()),
        (&own[1], b"another key".to_vec()),
    ] {
        let delivery = dir.delivery(&next, now()).unwrap();
        let own = fs::read(path).unwrap();
        fs::write(path, content).unwrap();
        let before = contents(dir.path());
        refused(delivery);
        assert_eq!(contents(dir.path()), before);
        fs::write(path, own).unwrap();
    }

    // Nor at the same time.
    let delivery = dir.delivery(&next, now()).unwrap();
    let busy = files::lock(&dir.path().join("certs")).unwrap();
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| refused(delivery));
        // Long enough for somebody who does not wait.
        std::thread::sleep(Duration::from_millis(200));
        assert!(!waiting.is_finished());
        fs::copy(other.dir.trusted(), dir.trusted()).unwrap();
        drop(busy);
    });
}

/// Certificates of two clusters, but only one `ca.crt`.
#[test]
fn a_certificate_of_another_ca_does_not_go_unnoticed() {
    // One of a client and one of a service.
    let kinds = [Kind::Server, Kind::Leader];
    let (_, machine) = agent_of_a_cluster();
    let other = Machine::new(Scope::Cluster, &kinds);
    let dir = &machine.dir;
    let copy = |kind: Kind| {
        for (from, to) in [
            (other.dir.key(kind), dir.key(kind)),
            (other.dir.certificate(kind), dir.certificate(kind)),
        ] {
            fs::copy(from, to).unwrap();
        }
    };
    assert_eq!(dir.of_another_ca().unwrap(), []);
    kinds.into_iter().for_each(copy);
    assert_eq!(dir.of_another_ca().unwrap(), kinds);

    // The agent joins them, or trusts both, and nothing is wrong any more.
    let next = signed(&other, &machine, Kind::Agent, "next");
    let trusted = [dir.trusted(), other.dir.trusted()].map(|path| fs::read(path).unwrap());
    let both = machine.tmp.path().join("both.crt");
    fs::write(&both, trusted.concat()).unwrap();
    let of_another_ca = |files: &[PathBuf]| {
        let delivery = dir.delivery(files, now()).unwrap();
        delivery.of_another_ca().unwrap()
    };
    for trusted in [other.dir.trusted(), both] {
        assert_eq!(of_another_ca(&[next.clone(), trusted]), []);
    }
    let delivery = dir.delivery(&[next, other.dir.trusted()], now()).unwrap();
    delivery.install().unwrap();
    assert_eq!(dir.of_another_ca().unwrap(), []);

    // Back again, and the others are left behind.
    let (cluster, _) = agent_of_a_cluster();
    let files = [
        signed(&cluster, &machine, Kind::Agent, "back"),
        cluster.dir.trusted(),
    ];
    assert_eq!(of_another_ca(&files), kinds);
    dir.delivery(&files, now()).unwrap().install().unwrap();
    assert_eq!(dir.of_another_ca().unwrap(), kinds);
    // Two CAs can have the same name.
    let own = CertificateParams::from_ca_cert_der(&machine.trusted()).unwrap();
    let another = own.self_signed(&KeyPair::generate().unwrap()).unwrap();
    fs::write(dir.trusted(), another.pem()).unwrap();
    let all = [Kind::Agent, Kind::Server, Kind::Leader];
    assert_eq!(dir.of_another_ca().unwrap(), all);
    // Nobody trusts anything here.
    fs::remove_file(dir.trusted()).unwrap();
    assert_eq!(dir.of_another_ca().unwrap(), []);
}

/// It is of the right CA, so nobody has to look for another reason.
#[test]
fn whatever_else_is_wrong_is_not_about_the_ca() {
    let long_ago = now() - 1000 * DAY;
    let machine = Machine::empty();
    let ca = Ca::new(Scope::Cluster, long_ago).unwrap();
    let kinds = [Kind::Agent, Kind::Leader];
    machine.dir.init(&ca, &kinds, long_ago).unwrap();
    let dir = &machine.dir;
    // They have ended.
    assert_eq!(dir.of_another_ca().unwrap(), []);
    // One is for something else.
    fs::copy(dir.certificate(Kind::Leader), dir.certificate(Kind::Agent)).unwrap();
    // One cannot be read.
    let damaged = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
    for nonsense in ["nothing", damaged] {
        fs::write(dir.certificate(Kind::Leader), nonsense).unwrap();
        assert_eq!(dir.of_another_ca().unwrap(), []);
    }
}

/// What `certs list` shows.
#[test]
fn a_directory_says_who_the_machine_is() {
    let (cluster, machine) = agent_of_a_cluster();
    machine.dir.new_request(Kind::Leader, &[]).unwrap();
    machine.dir.renew(Kind::Agent).unwrap();
    let own = machine.dir.own().unwrap();
    let [Ok(agent), Err(next), Err(leader)] = &own[..] else {
        panic!("{own:?}");
    };
    assert_eq!(agent.mark.to_string(), "netanvil:agent:first");
    for (error, name) in [(next, "agent.new.key"), (leader, "leader.key")] {
        let expected = format!("{name}: there is no certificate for it yet");
        let error = error.to_string();
        assert!(error.ends_with(&expected), "{error}");
    }
    let [ca] = &machine.dir.trusted_cas().unwrap()[..] else {
        panic!("one CA");
    };
    assert_eq!(ca.fingerprint(), fingerprint(&cluster));
    assert_eq!(ca.until(), cluster.dir.ca().unwrap().until());
    assert_eq!(ca.fingerprint(), cluster.dir.ca().unwrap().fingerprint());

    let new = waiting_agent();
    assert!(new.dir.trusted_cas().unwrap().is_empty());
    // One that others can change says nothing for sure.
    let path = machine.dir.certificate(Kind::Agent);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
    let own = machine.dir.own().unwrap();
    let error = own[0].as_ref().unwrap_err().to_string();
    assert!(error.contains("others can change it"), "{error}");
}
