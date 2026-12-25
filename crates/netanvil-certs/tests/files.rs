//! What is written where, and that nothing gets lost.

mod common;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

use common::*;
use netanvil_certs::files::{self, Rule};
use netanvil_certs::{Address, Ca, Error, Request, Scope};
use netanvil_serve::Kind;

const OWN: [Kind; 2] = [Kind::Agent, Kind::Leader];

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn new_ca() -> Ca {
    Ca::new(Scope::ThisMachine, now()).unwrap()
}

/// Names below the directory, in order.
fn names(dir: &Path) -> Vec<String> {
    let all = contents(dir).into_keys();
    let names = all.map(|path| path.strip_prefix(dir).unwrap().to_str().unwrap().to_owned());
    names.filter(|name| !name.is_empty()).collect()
}

#[test]
fn a_new_directory_has_all_files() {
    let machine = Machine::new(Scope::ThisMachine, &OWN);
    let issued: Vec<_> = machine
        .issued()
        .iter()
        .map(|details| format!("ca/issued/{}.crt", details.serial))
        .collect();
    assert_eq!(issued.len(), 2);
    let mut expected = [
        "ca",
        "ca/ca.crt",
        "ca/ca.key",
        "ca/crl.pem",
        "ca/issued",
        "ca.crt",
        "crl.pem",
        "agent.crt",
        "agent.key",
        "leader.crt",
        "leader.key",
    ]
    .map(String::from)
    .to_vec();
    expected.extend(issued);
    expected.sort();
    let mut found = names(machine.dir.path());
    found.sort();
    assert_eq!(found, expected);
    // Nothing is left beside it either.
    assert_eq!(fs::read_dir(machine.tmp.path()).unwrap().count(), 1);

    let read = |name: &str| fs::read(machine.dir.path().join(name)).unwrap();
    assert_eq!(read("ca.crt"), read("ca/ca.crt"));
    assert_eq!(read("crl.pem"), read("ca/crl.pem"));
    for (path, (mode, content)) in contents(machine.dir.path()) {
        let expected = match path.is_dir() {
            true => 0o700,
            // These are for everybody.
            false if path.ends_with("crl.pem") => 0o644,
            false => 0o600,
        };
        assert_eq!(mode, expected, "{path:?}");
        let has_key = String::from_utf8(content).unwrap().contains("PRIVATE KEY");
        let is_key = path.extension().is_some_and(|extension| extension == "key");
        assert_eq!(has_key, is_key, "{path:?}");
    }
}

#[test]
fn a_ca_for_a_cluster_comes_alone() {
    let machine = Machine::new(Scope::Cluster, &[]);
    let top = names(machine.dir.path());
    let top: Vec<_> = top.iter().filter(|name| !name.contains('/')).collect();
    assert_eq!(top, ["ca", "ca.crt", "crl.pem"]);
}

#[test]
fn a_second_ca_does_not_replace_the_first() {
    for scope in [Scope::ThisMachine, Scope::Cluster] {
        let machine = Machine::new(Scope::ThisMachine, &OWN);
        let before = contents(machine.tmp.path());
        let other = Ca::new(scope, now()).unwrap();
        for kinds in [&OWN[..], &[]] {
            let error = machine.dir.init(&other, kinds, now()).unwrap_err();
            assert!(matches!(error, Error::Exists(_)), "{error}");
            assert_eq!(contents(machine.tmp.path()), before);
        }
    }
}

#[test]
fn a_ca_can_join_other_files_but_not_replace_one() {
    let machine = Machine::empty();
    let dir = machine.dir.path();
    fs::create_dir(dir).unwrap();
    chmod(dir, 0o755);
    fs::write(dir.join("notes"), "mine").unwrap();
    for name in [
        "ca",
        "ca.crt",
        "crl.pem",
        "agent.crt",
        "agent.key",
        "leader.key",
    ] {
        fs::write(dir.join(name), "mine").unwrap();
        let before = contents(machine.tmp.path());
        let error = machine.dir.init(&new_ca(), &OWN, now()).unwrap_err();
        assert!(matches!(error, Error::Exists(path) if path == dir.join(name)));
        assert_eq!(contents(machine.tmp.path()), before);
        fs::remove_file(dir.join(name)).unwrap();
    }
    machine.dir.init(&new_ca(), &OWN, now()).unwrap();
    assert_eq!(fs::read(dir.join("notes")).unwrap(), b"mine");
    let mode = dir.metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755, "it belongs to somebody else");
    assert!(names(dir).iter().all(|name| !name.contains("new")));
    assert_eq!(
        client(&machine.trusted(), &machine.own(Kind::Leader), &[]),
        Ok(())
    );
}

/// Several people start it at the same time. One of them gets a CA, and all
/// files belong to it.
#[test]
fn only_one_of_several_at_once_makes_a_ca() {
    for exists in [false, true] {
        let machine = Machine::empty();
        if exists {
            fs::create_dir(machine.dir.path()).unwrap();
        }
        let results: Vec<_> = std::thread::scope(|scope| {
            let init = || machine.dir.init(&new_ca(), &OWN, now());
            let threads: Vec<_> = (0..8).map(|_| scope.spawn(init)).collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        for error in results.into_iter().filter_map(Result::err) {
            assert!(matches!(error, Error::Exists(_)), "{error}");
        }
        let ca = machine.trusted();
        assert_eq!(certificate(&machine.dir.of_ca().join("ca.crt")), ca);
        assert_eq!(client(&ca, &machine.own(Kind::Leader), &[]), Ok(()));
        let agent = machine.own(Kind::Agent);
        assert_eq!(server(&ca, &agent, &[], "localhost"), Ok(()));
        assert_eq!(machine.issued().len(), 2);
        assert_eq!(fs::read_dir(machine.tmp.path()).unwrap().count(), 1);
        assert_eq!(fs::read_dir(machine.dir.path()).unwrap().count(), 7);
    }
}

#[test]
fn keys_stay_where_they_are_made() {
    let agent = Machine::empty();
    let addresses: Vec<Address> = vec!["agent.example".parse().unwrap()];
    // Also in directories that are not there yet.
    let dir = dir(&agent.tmp.path().join("a/b/certs"));
    let made = dir.new_request(Kind::Agent, &addresses).unwrap();
    assert_eq!(made.key, dir.key(Kind::Agent));
    assert_eq!(made.request, dir.request(Kind::Agent));
    assert_eq!(made.addresses, addresses);
    let fingerprint = made.fingerprint;
    for (path, (mode, content)) in contents(&agent.tmp.path().join("a")) {
        let expected = if path.is_dir() { 0o700 } else { 0o600 };
        assert_eq!(mode, expected, "{path:?}");
        let has_key = String::from_utf8(content).unwrap().contains("PRIVATE KEY");
        assert_eq!(has_key, path == dir.key(Kind::Agent), "{path:?}");
    }
    let request = Request::read(&dir.request(Kind::Agent)).unwrap();
    assert_eq!(request.key.fingerprint(), fingerprint);
    assert_eq!(request.addresses, addresses);

    // The CA is on another machine.
    let ca = Machine::new(Scope::Cluster, &[]);
    let request = fs::read_to_string(dir.request(Kind::Agent)).unwrap();
    let signed = ca.sign(&request, "netanvil:agent:node1", None).unwrap();
    let (certificate, trusted) = (certificate(&signed), ca.trusted());
    assert_eq!(server(&trusted, &certificate, &[], "agent.example"), Ok(()));
    assert_eq!(ca.issued()[0].key, fingerprint);
}

#[test]
fn a_new_request_does_not_replace_anything() {
    let machine = Machine::empty();
    let request = || machine.dir.new_request(Kind::Leader, &[]);
    request().unwrap();
    let before = contents(machine.tmp.path());
    assert!(matches!(request(), Err(Error::Waiting(_))));
    assert_eq!(contents(machine.tmp.path()), before);

    // One of them is enough: it may belong to something else.
    for name in ["leader.key", "leader.csr", "leader.crt"] {
        let machine = Machine::empty();
        let dir = machine.dir.path();
        fs::create_dir(dir).unwrap();
        fs::write(dir.join(name), "mine").unwrap();
        machine.dir.new_request(Kind::Leader, &[]).unwrap();
        let mut expected = ["certs.lock", name, "leader.new.csr", "leader.new.key"];
        expected.sort();
        assert_eq!(names(dir), expected);
        assert_eq!(fs::read(dir.join(name)).unwrap(), b"mine");
    }
    // None for a client with addresses, or a server without.
    let machine = Machine::empty();
    machine.dir.new_request(Kind::Agent, &[]).unwrap_err();
    let addresses = Address::this_machine();
    machine
        .dir
        .new_request(Kind::Leader, &addresses)
        .unwrap_err();
    assert_eq!(fs::read_dir(machine.tmp.path()).unwrap().count(), 0);
}

#[test]
fn what_is_not_recorded_is_not_handed_out() {
    let machine = Machine::new(Scope::Cluster, &[]);
    let issued = machine.dir.of_ca().join("issued");
    let request = request(&[]);
    let leader = machine.sign(&request, "netanvil:leader:a", None).unwrap();
    let serial = &machine.issued()[0].serial;
    let copy = fs::read(issued.join(format!("{serial}.crt"))).unwrap();
    assert_eq!(copy, fs::read(&leader).unwrap());

    // Not over another file, and then it is not recorded either.
    let before = contents(machine.dir.path());
    let error = machine
        .sign(&request, "netanvil:leader:a", None)
        .unwrap_err();
    assert!(matches!(error, Error::Exists(path) if path == leader));
    assert_eq!(contents(machine.dir.path()), before);

    // The name of the copy is taken.
    let request = Request::read(&machine.tmp.path().join("request.csr")).unwrap();
    let mark = "netanvil:leader:b".parse().unwrap();
    let ca = machine.dir.ca().unwrap();
    let draft = ca.sign(mark, &[], &request.key, None, now()).unwrap();
    let copy = issued.join(format!("{}.crt", draft.details().serial));
    fs::write(&copy, "").unwrap();
    let to = machine.tmp.path().join("leader-b.crt");
    let error = machine.dir.issue(&ca, draft, &to, now()).unwrap_err();
    assert!(matches!(error, Error::Exists(path) if path == copy));
    assert!(!to.exists());
}

#[test]
fn a_damaged_copy_is_not_passed_over() {
    let machine = Machine::new(Scope::Cluster, &[]);
    machine
        .sign(&request(&[]), "netanvil:leader:a", None)
        .unwrap();
    let issued = machine.dir.of_ca().join("issued");
    // Not finished, or not ours.
    fs::write(issued.join(".netanvil-new-1234"), "half").unwrap();
    assert_eq!(machine.issued().len(), 1);
    fs::write(issued.join("other.crt"), "half").unwrap();
    let error = machine.dir.issued().unwrap_err().to_string();
    assert!(error.contains("other.crt"), "{error}");
}

#[test]
fn a_ca_that_others_can_change_or_read_is_not_used() {
    let machine = Machine::new(Scope::Cluster, &[]);
    let (dir, ca) = (machine.dir.path(), machine.dir.of_ca());
    let issued = ca.join("issued");
    for (path, good, bad) in [
        (dir.to_path_buf(), 0o755, 0o770),
        (dir.to_path_buf(), 0o700, 0o1777),
        (ca.clone(), 0o750, 0o720),
        (ca.join("ca.key"), 0o400, 0o604),
        (ca.join("ca.crt"), 0o644, 0o646),
    ] {
        chmod(&path, bad);
        let error = machine.dir.ca().err().expect("an error").to_string();
        assert!(error.contains(path.to_str().unwrap()), "{error}");
        assert!(error.contains(&format!("{bad:04o}")), "{error}");
        chmod(&path, good);
        machine.dir.ca().unwrap();
    }
    // Nor does it sign, or say what a CA has signed, as copies could disappear.
    let sign = || machine.sign(&request(&[]), "netanvil:leader:a", None);
    for path in [dir, &ca, &issued] {
        chmod(path, 0o777);
        for error in [machine.dir.issued().err(), sign().err()] {
            let error = error.expect("an error").to_string();
            assert!(error.contains(path.to_str().unwrap()), "{error}");
        }
        chmod(path, 0o700);
    }
    sign().unwrap();
    let serial = &machine.issued()[0].serial;
    chmod(&issued.join(format!("{serial}.crt")), 0o666);
    assert!(machine.dir.issued().is_err());
    // The same for a directory that gets one.
    let machine = Machine::empty();
    fs::create_dir(machine.dir.path()).unwrap();
    chmod(machine.dir.path(), 0o777);
    assert!(machine.dir.init(&new_ca(), &OWN, now()).is_err());
    assert!(machine.dir.new_request(Kind::Leader, &[]).is_err());
    assert_eq!(fs::read_dir(machine.dir.path()).unwrap().count(), 0);
}

/// Whoever can replace something on the way decides what is read in the end.
#[test]
fn a_link_is_only_as_good_as_all_directories_on_its_way() {
    let tmp = tempfile::tempdir().unwrap();
    let at = |path: &str| tmp.path().join(path);
    for dir in ["secret", "secret/..1", "shared", "own"] {
        fs::create_dir(at(dir)).unwrap();
        chmod(&at(dir), 0o755);
    }
    fs::write(at("secret/..1/ca.crt"), "a CA").unwrap();
    // As Kubernetes makes them.
    symlink("..1", at("secret/..data")).unwrap();
    symlink("..data/ca.crt", at("secret/ca.crt")).unwrap();
    symlink("../secret/ca.crt", at("shared/ca.crt")).unwrap();
    symlink(at("shared/ca.crt"), at("own/ca.crt")).unwrap();

    let all = ["secret", "shared", "own"];
    let read = |dir: &str| files::read(&at(dir).join("ca.crt"), Rule::Trusted);
    for dir in all {
        assert_eq!(read(dir).unwrap(), b"a CA", "{dir}");
    }
    for (unsafe_dir, seen_as, concerns) in [
        ("secret/..1", "secret/..data", &all[..]),
        ("secret", "secret", &["shared", "own"]),
        ("shared", "shared", &["own"]),
    ] {
        chmod(&at(unsafe_dir), 0o777);
        for dir in all {
            let result = read(dir);
            if !concerns.contains(&dir) {
                assert_eq!(result.unwrap(), b"a CA", "{dir}");
                continue;
            }
            let error = result.unwrap_err().to_string();
            let file = at(dir).join("ca.crt");
            assert!(error.starts_with(file.to_str().unwrap()), "{error}");
            // Links are named as they are written.
            assert!(error.contains(seen_as), "{error}");
            assert!(error.contains("its mode is 0777"), "{error}");
        }
        chmod(&at(unsafe_dir), 0o755);
    }

    fs::remove_file(at("secret/..data")).unwrap();
    let error = read("own").unwrap_err().to_string();
    assert!(error.contains("No such file"), "{error}");
    fs::remove_file(at("secret/ca.crt")).unwrap();
    symlink(at("own/ca.crt"), at("secret/ca.crt")).unwrap();
    let error = read("own").unwrap_err().to_string();
    assert!(error.contains("Too many levels"), "{error}");
}
