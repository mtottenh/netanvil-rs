//! What a CA has revoked, and the next life of a CA.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::*;
use netanvil_certs::{Ca, Scope, TrustedCa};
use netanvil_serve::{Kind, Serial};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateRevocationListDer;

/// The CA of a cluster is some years old.
const AGE: Duration = Duration::from_secs(1000 * 24 * 60 * 60);

/// An agent that has everything, and the cluster that it belongs to.
fn agent_of_a_cluster() -> (Machine, Machine) {
    let [cluster, machine] = [(); 2].map(|_| Machine::empty());
    let ca = Ca::new(Scope::Cluster, now() - AGE).unwrap();
    cluster.dir.init(&ca, &[], now()).unwrap();
    let addresses = ["agent.example", "10.0.0.2"].map(|address| address.parse().unwrap());
    machine.dir.new_request(Kind::Agent, &addresses).unwrap();
    let files = [
        signed(&cluster, &machine.dir.request(Kind::Agent), "first"),
        cluster.dir.trusted(),
        cluster.dir.revoked(),
    ];
    install(&machine, &files).unwrap();
    (cluster, machine)
}

/// Have a request of an agent signed. `name` is that of the certificate.
fn signed(cluster: &Machine, request: &Path, name: &str) -> PathBuf {
    let request = fs::read_to_string(request).unwrap();
    let mark = format!("netanvil:agent:{name}");
    cluster.sign(&request, &mark, None).unwrap()
}

fn install(machine: &Machine, files: &[PathBuf]) -> Result<(), String> {
    let delivery = machine.dir.delivery(files, now());
    let delivery = delivery.map_err(|e| e.to_string())?;
    delivery.install().map_err(|e| e.to_string())
}

fn serial(path: &Path) -> Serial {
    Serial::read(&certificate(path)).unwrap()
}

fn revoke(cluster: &Machine, serial: &Serial) {
    let ca = cluster.dir.ca().unwrap();
    let serial = std::slice::from_ref(serial);
    cluster.dir.revoke(&ca, serial, now()).unwrap();
}

/// The number of the list, and what it has.
fn list(machine: &Machine) -> (String, Vec<Serial>) {
    let [ca] = &machine.dir.trusted_cas().unwrap()[..] else {
        panic!("one CA");
    };
    let list = ca.list().unwrap();
    let revoked = list.revoked().iter().map(|one| one.serial.clone());
    (list.number().to_string(), revoked.collect())
}

fn mode(path: &Path) -> u32 {
    path.metadata().unwrap().permissions().mode() & 0o7777
}

#[test]
fn each_list_has_all_that_was_revoked_before() {
    let cluster = Machine::new(Scope::Cluster, &[]);
    let request = request(&[]);
    let [first, second] = ["a", "b"].map(|name| {
        let mark = format!("netanvil:leader:{name}");
        serial(&cluster.sign(&request, &mark, None).unwrap())
    });
    // The date is new each time.
    assert_eq!(list(&cluster), ("3".into(), vec![]));
    revoke(&cluster, &first);
    assert_eq!(list(&cluster), ("4".into(), vec![first.clone()]));
    cluster.sign(&request, "netanvil:leader:c", None).unwrap();
    assert_eq!(list(&cluster), ("5".into(), vec![first.clone()]));
    let both = vec![first.clone(), second.clone()];
    revoke(&cluster, &second);
    assert_eq!(list(&cluster), ("6".into(), both.clone()));
    // Once is enough.
    revoke(&cluster, &first);
    assert_eq!(list(&cluster), ("7".into(), both));
    let copy = cluster.dir.of_ca().join("crl.pem");
    let lists = [cluster.dir.revoked(), copy].map(|path| fs::read(path).unwrap());
    assert_eq!(lists[0], lists[1]);

    // Others understand it.
    let list = CertificateRevocationListDer::from_pem_file(cluster.dir.revoked()).unwrap();
    let ca = cluster.trusted();
    let check = |name: &str| {
        let path = cluster.tmp.path().join(format!("leader-{name}.crt"));
        client_with_list(&ca, &certificate(&path), &[], Some(list.clone()))
    };
    assert_eq!(check("a"), Err(rustls::CertificateError::Revoked.into()));
    assert_eq!(check("c"), Ok(()));
    let text = openssl(&[
        "crl",
        "-noout",
        "-text",
        "-CAfile",
        cluster.dir.trusted().to_str().unwrap(),
        "-in",
        cluster.dir.revoked().to_str().unwrap(),
    ]);
    let said = String::from_utf8_lossy(&text.stdout).to_lowercase();
    assert!(text.status.success());
    for serial in [first, second] {
        assert!(said.contains(&serial.to_string()), "{said}");
    }
    let said = String::from_utf8_lossy(&text.stderr);
    assert!(said.contains("verify OK"), "{said}");
}

/// Two people on the machine with the CA.
#[test]
fn changes_at_the_same_time_are_all_kept() {
    let cluster = Machine::new(Scope::Cluster, &[]);
    let dir = &cluster.dir;
    let serials: Vec<_> = (1..=8u8).map(|n| Serial::from_bytes(&[n])).collect();
    std::thread::scope(|scope| {
        for serial in &serials {
            scope.spawn(move || {
                let ca = dir.ca().unwrap();
                dir.revoke(&ca, std::slice::from_ref(serial), now())
                    .unwrap();
            });
        }
    });
    let (number, mut revoked) = list(&cluster);
    revoked.sort_by_key(Serial::to_string);
    assert_eq!((number.as_str(), revoked), ("9", serials));
}

/// The next list would be shorter.
#[test]
fn a_ca_that_has_lost_its_list_does_not_begin_a_new_one() {
    let cluster = Machine::new(Scope::Cluster, &[]);
    let path = cluster.dir.of_ca().join("crl.pem");
    let good = fs::read(&path).unwrap();
    let before = cluster.issued();
    let other = Machine::new(Scope::Cluster, &[]);
    for (content, expected) in [
        (None, "this is missing"),
        (Some(b"half".to_vec()), "no list of revoked certificates"),
        (
            Some(fs::read(other.dir.revoked()).unwrap()),
            "this is of another CA",
        ),
    ] {
        match content {
            Some(content) => fs::write(&path, content).unwrap(),
            None => fs::remove_file(&path).unwrap(),
        }
        let ca = cluster.dir.ca().unwrap();
        let sign = cluster.sign(&request(&[]), "netanvil:leader:a", None);
        let revoke = cluster.dir.revoke(&ca, &[], now());
        for error in [sign.err().unwrap(), revoke.err().unwrap()] {
            let error = error.to_string();
            assert!(error.contains(path.to_str().unwrap()), "{error}");
            assert!(error.contains(expected), "{error}");
        }
        assert_eq!(cluster.issued(), before);
    }
    fs::write(&path, good).unwrap();
    cluster
        .sign(&request(&[]), "netanvil:leader:a", None)
        .unwrap();
}

#[test]
fn a_new_list_is_installed_like_a_certificate() {
    let (cluster, machine) = agent_of_a_cluster();
    let files = [cluster.dir.revoked()];
    let first = fs::read(machine.dir.revoked()).unwrap();
    let old = machine.tmp.path().join("old.pem");
    fs::write(&old, &first).unwrap();

    let leader = cluster.sign(&request(&[]), "netanvil:leader:a", None);
    let leader = serial(&leader.unwrap());
    revoke(&cluster, &leader);
    let delivery = machine.dir.delivery(&files, now()).unwrap();
    assert!(delivery.details().is_none());
    assert!(delivery.new_cas().is_empty() && delivery.lost_cas().is_empty());
    let [new] = delivery.new_lists()[..] else {
        panic!("one list");
    };
    assert!(new.has(&leader));
    assert_eq!(fs::read(machine.dir.revoked()).unwrap(), first);
    delivery.install().unwrap();
    assert_eq!(list(&machine).1, std::slice::from_ref(&leader));
    assert_eq!(mode(&machine.dir.revoked()), 0o644);
    // Again, and nothing happens.
    let before = contents(machine.dir.path());
    let delivery = machine.dir.delivery(&files, now()).unwrap();
    assert!(delivery.new_lists().is_empty());
    delivery.install().unwrap();
    assert_eq!(contents(machine.dir.path()), before);

    // Not back to what was before, nor that of somebody else.
    let other = Machine::new(Scope::Cluster, &[]);
    revoke(&other, &leader);
    for (path, expected) in [
        (old, "has a newer one with the number"),
        (
            other.dir.revoked(),
            "has signed this list. If it is that of a CA between one of them and the \
             certificates, add it to",
        ),
    ] {
        let error = install(&machine, &[path]).unwrap_err();
        assert!(error.contains(expected), "{error}");
        assert_eq!(contents(machine.dir.path()), before);
    }
}

/// Not even if it came between two steps of the same command.
#[test]
fn a_newer_list_is_never_replaced_by_an_older_one() {
    let (cluster, machine) = agent_of_a_cluster();
    let files = [cluster.dir.revoked()];
    let [first, second] = ["netanvil:leader:a", "netanvil:leader:b"]
        .map(|mark| serial(&cluster.sign(&request(&[]), mark, None).unwrap()));
    revoke(&cluster, &first);
    let older = machine.dir.delivery(&files, now()).unwrap();
    revoke(&cluster, &second);
    install(&machine, &files).unwrap();
    let before = contents(machine.dir.path());
    older.install().unwrap();
    assert_eq!(list(&machine).1, [first, second]);
    assert_eq!(contents(machine.dir.path()), before);
}

/// Everything in one file, as somebody could have sent it.
#[test]
fn a_certificate_that_is_revoked_is_not_installed() {
    let (cluster, machine) = agent_of_a_cluster();
    let next = signed(&cluster, &machine.dir.request(Kind::Agent), "next");
    revoke(&cluster, &serial(&next));
    let together = machine.tmp.path().join("together.pem");
    let pem = [next.clone(), cluster.dir.revoked()].map(|path| fs::read(path).unwrap());
    fs::write(&together, pem.concat()).unwrap();
    let before = contents(machine.dir.path());
    let error = install(&machine, &[together]).unwrap_err();
    assert!(error.ends_with("it has been revoked"), "{error}");
    assert_eq!(contents(machine.dir.path()), before);
    // Without the list, nobody on this machine could know that.
    install(&machine, &[next]).unwrap();
}

/// The machine with the CA can trust others as well.
#[test]
fn a_new_list_replaces_that_of_the_same_ca_only() {
    let cluster = Machine::new(Scope::Cluster, &[]);
    let other = Machine::new(Scope::Cluster, &[]);
    for path in [cluster.dir.trusted(), cluster.dir.revoked()] {
        let name = path.file_name().unwrap();
        let both = [&other, &cluster].map(|machine| {
            let path = machine.dir.path().join(name);
            fs::read_to_string(path).unwrap()
        });
        fs::write(&path, both.concat()).unwrap();
    }
    let numbers = |machine: &Machine| {
        let cas = machine.dir.trusted_cas().unwrap();
        let number = |ca: &TrustedCa| ca.list().unwrap().number().to_string();
        cas.iter().map(number).collect::<Vec<_>>()
    };
    assert_eq!(numbers(&cluster), ["1", "1"]);
    cluster
        .sign(&request(&[]), "netanvil:leader:a", None)
        .unwrap();
    assert_eq!(numbers(&cluster), ["1", "2"]);
    // The CA itself has nothing to do with the others.
    let own = fs::read_to_string(cluster.dir.of_ca().join("crl.pem")).unwrap();
    assert_eq!(own.matches("BEGIN X509 CRL").count(), 1);
}

/// Its certificates and lists count with the old certificate and with the new one.
#[test]
fn a_ca_is_renewed_with_the_same_key() {
    let (cluster, machine) = agent_of_a_cluster();
    let old = cluster.trusted();
    let ca = cluster.dir.ca().unwrap();
    let first_end = ca.until();
    let ca = ca.renewed(now()).unwrap();
    cluster.dir.renew_ca(&ca).unwrap();
    let new = cluster.trusted();
    assert_ne!(new, old);
    assert_eq!(ca.until(), first_end + AGE);
    assert_ne!(Serial::read(&new).unwrap(), Serial::read(&old).unwrap());
    assert_eq!(cluster.dir.ca().unwrap().until(), ca.until());

    let request = machine.dir.request(Kind::Agent);
    let [before, after] = [
        machine.own(Kind::Agent),
        certificate(&signed(&cluster, &request, "after")),
    ];
    for ca in [&old, &new] {
        for certificate in [&before, &after] {
            assert_eq!(server(ca, certificate, &[], "agent.example"), Ok(()));
        }
    }
    revoke(&cluster, &Serial::read(&before).unwrap());

    // Nobody has to compare anything, as only the CA itself can do this.
    let files = [cluster.dir.trusted(), cluster.dir.revoked()];
    let delivery = machine.dir.delivery(&files, now()).unwrap();
    assert!(delivery.new_cas().is_empty() && delivery.lost_cas().is_empty());
    let [renewed] = delivery.renewed_cas()[..] else {
        panic!("one CA");
    };
    assert_eq!(
        (renewed.fingerprint, renewed.until),
        (ca.fingerprint(), ca.until())
    );
    delivery.install().unwrap();
    assert_eq!(machine.trusted(), new);
    assert_eq!(list(&machine).1, [Serial::read(&before).unwrap()]);
}

/// With one that has fewer limits, the CA could do more than before.
#[test]
fn a_ca_with_limits_that_get_lost_is_not_renewed() {
    let limits = "nameConstraints=critical,excluded;RID:1.2.3.4";
    let machine = with_ca_of_a_company(&["-addext", limits]);
    let before = contents(machine.dir.path());
    let error = machine.dir.ca().unwrap().renewed(now()).err().unwrap();
    let error = error.to_string();
    assert!(error.contains("cannot be renewed here"), "{error}");
    assert_eq!(contents(machine.dir.path()), before);
}

/// Others that the machine trusts stay.
#[test]
fn only_the_ca_itself_can_get_another_life() {
    let (cluster, machine) = agent_of_a_cluster();
    let other = Machine::new(Scope::Cluster, &[]);
    let pem = |ca: &Machine| fs::read_to_string(ca.dir.trusted()).unwrap();
    fs::write(cluster.dir.trusted(), pem(&other) + &pem(&cluster)).unwrap();
    let ca = cluster.dir.ca().unwrap().renewed(now()).unwrap();
    cluster.dir.renew_ca(&ca).unwrap();
    let trusted = cluster.dir.trusted_cas().unwrap();
    let trusted: Vec<_> = trusted.iter().map(|ca| ca.fingerprint()).collect();
    assert_eq!(
        trusted,
        [other.dir.ca().unwrap().fingerprint(), ca.fingerprint()]
    );

    // The same name, key and limits, but somebody else has signed it.
    let (issuer, key) = cluster.stolen();
    let mut params = issuer.params().clone();
    params.not_after = (now() + 9000 * DAY).into();
    let stranger = rcgen::KeyPair::generate().unwrap();
    let mut of_stranger = params.clone();
    of_stranger.key_identifier_method = rcgen::KeyIdMethod::Sha256;
    let of_stranger = of_stranger.self_signed(&stranger).unwrap();
    // And the same name and limits with another key.
    let of_another_key = params.clone().self_signed(&stranger).unwrap();
    let forged = params.signed_by(&key, &of_stranger, &stranger).unwrap();
    for ca in [forged, of_another_key] {
        let path = machine.tmp.path().join("forged.crt");
        fs::write(&path, ca.pem()).unwrap();
        let delivery = machine.dir.delivery(&[path], now()).unwrap();
        assert!(delivery.renewed_cas().is_empty());
        assert_eq!(delivery.new_cas().len(), 1);
    }

    // Nor does a CA for one machine become one for a cluster without a question.
    let small = Machine::new(Scope::ThisMachine, &[Kind::Agent]);
    let (issuer, key) = small.stolen();
    let mut params = issuer.params().clone();
    params.name_constraints = None;
    let path = small.tmp.path().join("large.crt");
    fs::write(&path, params.self_signed(&key).unwrap().pem()).unwrap();
    let delivery = small.dir.delivery(&[path], now()).unwrap();
    assert_eq!(delivery.new_cas().len(), 1);
}

/// A machine that goes on with a CA made by another program.
fn with_ca_of_a_company(more: &[&str]) -> Machine {
    let machine = Machine::empty();
    let bare = machine.tmp.path().join("company");
    fs::create_dir(&bare).unwrap();
    let path = |name: &str| bare.join(name).to_str().unwrap().to_owned();
    let (key, crt) = (path("ca.key"), path("ca.crt"));
    let args = [
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-days",
        "100",
        "-subj",
        "/C=DE/O=Example Company/CN=Internal CA",
        "-keyout",
        &key,
        "-out",
        &crt,
    ];
    let made = openssl(&[&args, more].concat());
    assert!(made.status.success(), "{made:?}");
    fs::set_permissions(&key, PermissionsExt::from_mode(0o600)).unwrap();
    machine
        .dir
        .init(&Ca::take_over(&bare).unwrap(), &[], now())
        .unwrap();
    machine
}

#[test]
fn a_ca_with_a_name_of_its_own_can_be_renewed_too() {
    let machine = with_ca_of_a_company(&[]);
    let old = machine.trusted();
    let ca = machine.dir.ca().unwrap().renewed(now()).unwrap();
    machine.dir.renew_ca(&ca).unwrap();
    assert_ne!(machine.trusted(), old);
    let request = request(&["agent.example"]);
    let agent = machine.sign(&request, "netanvil:agent:a", None).unwrap();
    for ca in [&old, &machine.trusted()] {
        let agent = certificate(&agent);
        assert_eq!(server(ca, &agent, &[], "agent.example"), Ok(()));
    }
    assert_eq!(
        openssl_verify_loosely(&machine.dir.trusted(), &agent, &[]),
        Ok(())
    );
}
