//! The next certificate of a machine that has one already, or only a key.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::*;
use netanvil_certs::{files, Address, Ca, Clock, Error, Request, Scope, Unsigned};
use netanvil_serve::{Kind, Serial};

fn addresses(all: &[&str]) -> Vec<Address> {
    all.iter().map(|address| address.parse().unwrap()).collect()
}

/// An agent that has everything, and the cluster that it belongs to.
fn agent_of_a_cluster() -> (Machine, Machine) {
    let (cluster, machine) = (Machine::new(Scope::Cluster, &[]), Machine::empty());
    let addresses = addresses(&["agent.example", "10.0.0.2"]);
    let first = machine.dir.new_request(Kind::Agent, &addresses).unwrap();
    assert!(!first.is_next);
    assert_eq!(first.owner, None);
    let files = [signed(&cluster, &first, "first"), cluster.dir.trusted()];
    install(&machine, &files).unwrap();
    (cluster, machine)
}

/// Have a request signed. `name` is that of the certificate.
fn signed(cluster: &Machine, unsigned: &Unsigned, name: &str) -> PathBuf {
    let request = fs::read_to_string(&unsigned.request).unwrap();
    let mark = format!("netanvil:{}:{name}", unsigned.kind);
    cluster.sign(&request, &mark, None).unwrap()
}

fn install(machine: &Machine, files: &[PathBuf]) -> Result<(), String> {
    let delivery = machine.dir.delivery(files, now());
    let delivery = delivery.map_err(|e| e.to_string())?;
    delivery.install().map_err(|e| e.to_string())
}

fn mode(path: &Path) -> u32 {
    path.metadata().unwrap().permissions().mode() & 0o7777
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// That a service can start with what is there.
fn is_usable(machine: &Machine, kind: Kind) {
    let files = machine.dir.files(kind);
    match kind {
        Kind::Leader => drop(files.client(kind, Kind::Agent, Clock::new(now)).unwrap()),
        _ => drop(files.server(kind, Clock::new(now)).unwrap()),
    }
}

#[test]
fn the_old_pair_stays_until_the_new_certificate_is_there() {
    let (cluster, machine) = agent_of_a_cluster();
    let dir = &machine.dir;
    let read = |path: &Path| fs::read(path).unwrap();
    let present = [
        dir.key(Kind::Agent),
        dir.certificate(Kind::Agent),
        dir.request(Kind::Agent),
    ];
    let old = present.each_ref().map(|path| read(path));

    let next = dir.renew(Kind::Agent).unwrap();
    let owner = next.owner.as_ref().unwrap();
    assert_eq!(owner.to_string(), "netanvil:agent:first");
    assert_eq!(next.addresses, addresses(&["agent.example", "10.0.0.2"]));
    assert!(next.is_next);
    let request = Request::read(&next.request).unwrap();
    assert_eq!(request.addresses, next.addresses);
    assert_eq!(request.key.fingerprint(), next.fingerprint);
    assert_eq!(present.each_ref().map(|path| read(path)), old);
    is_usable(&machine, Kind::Agent);
    let new_key = read(&next.key);
    assert_ne!(new_key, old[0]);
    assert_eq!(mode(&next.key), 0o600);

    let new = signed(&cluster, &next, "second");
    install(&machine, std::slice::from_ref(&new)).unwrap();
    assert_eq!(read(&present[0]), new_key);
    assert_eq!(machine.own(Kind::Agent), certificate(&new));
    is_usable(&machine, Kind::Agent);
    let kept = |name: &str| dir.path().join(name);
    assert_eq!(read(&kept("agent.key.old")), old[0]);
    assert_eq!(read(&kept("agent.crt.old")), old[1]);
    assert_eq!(mode(&kept("agent.key.old")), 0o600);
    // This belongs to the present key again, and can be signed once more.
    let request = Request::read(&present[2]).unwrap();
    assert_eq!(request.key.fingerprint(), next.fingerprint);
    assert!(!next.key.exists() && !next.request.exists());
    assert!(dir.renew(Kind::Agent).unwrap().is_next);
}

/// The agent can be reached in one more way.
#[test]
fn the_next_certificate_can_have_other_addresses() {
    let (cluster, machine) = agent_of_a_cluster();
    let more = addresses(&["agent.example", "10.0.0.2", "10.0.0.3"]);
    let next = machine.dir.new_request(Kind::Agent, &more).unwrap();
    assert!(next.is_next);
    let owner = next.owner.as_ref().unwrap();
    assert_eq!(owner.name.as_str(), "first");
    let at = |address| {
        let (ca, agent) = (cluster.trusted(), machine.own(Kind::Agent));
        server(&ca, &agent, &[], address)
    };
    assert!(at("10.0.0.2").is_ok() && at("10.0.0.3").is_err());
    install(&machine, &[signed(&cluster, &next, "second")]).unwrap();
    assert!(at("10.0.0.2").is_ok() && at("10.0.0.3").is_ok());
}

/// Whoever has begun is told how to go on, and nobody has the wrong one signed.
#[test]
fn there_is_one_request_at_a_time() {
    let (cluster, machine) = agent_of_a_cluster();
    let dir = &machine.dir;
    let next = dir.renew(Kind::Agent).unwrap();
    let new = Machine::empty();
    let first = new.dir.new_request(Kind::Leader, &[]).unwrap();
    for (machine, waiting) in [(&machine, &next), (&new, &first)] {
        let kind = waiting.kind;
        let before = contents(machine.dir.path());
        for again in [
            machine.dir.new_request(kind, &waiting.addresses),
            machine.dir.renew(kind),
        ] {
            let Err(Error::Waiting(found)) = again else {
                panic!("{again:?}");
            };
            assert_eq!(*found, *waiting);
        }
        assert_eq!(machine.dir.waiting(kind).unwrap().as_ref(), Some(waiting));
        assert_eq!(contents(machine.dir.path()), before);
        // Others have nothing to do with it.
        assert_eq!(machine.dir.waiting(Kind::Metrics).unwrap(), None);
    }
    install(&machine, &[signed(&cluster, &next, "a")]).unwrap();
    assert_eq!(dir.waiting(Kind::Agent).unwrap(), None);

    // The request without its key is of no use, but the other way round it may be on its
    // way.
    dir.renew(Kind::Agent).unwrap();
    let (key, request) = (dir.next_key(Kind::Agent), dir.next_request(Kind::Agent));
    let useless = format!("this is of no use without {}. Remove it", key.display());
    let moved = "its request is not here any more. If that is being signed, wait for the \
                 certificate and install it. Otherwise remove the key";
    for (missing, left, problem) in [(&request, &key, moved), (&key, &request, &useless)] {
        let content = fs::read(missing).unwrap();
        fs::remove_file(missing).unwrap();
        for again in [
            dir.renew(Kind::Agent),
            dir.new_request(Kind::Agent, &next.addresses),
        ] {
            let error = again.unwrap_err().to_string();
            assert_eq!(error, format!("{}: {problem}", left.display()));
        }
        fs::write(missing, content).unwrap();
        chmod(missing, 0o600);
    }
    for one in [dir.next_key(Kind::Agent), dir.next_request(Kind::Agent)] {
        fs::remove_file(one).unwrap();
    }
    dir.renew(Kind::Agent).unwrap();
}

/// Somebody moves the request to the machine with the CA instead of copying it.
#[test]
fn a_key_can_wait_without_its_request() {
    let (cluster, machine) = agent_of_a_cluster();
    let next = machine.dir.renew(Kind::Agent).unwrap();
    let new = signed(&cluster, &next, "second");
    fs::remove_file(&next.request).unwrap();
    machine.dir.renew(Kind::Agent).unwrap_err();
    install(&machine, &[new]).unwrap();
    is_usable(&machine, Kind::Agent);
    assert!(!next.key.exists());
    machine.dir.renew(Kind::Agent).unwrap();
}

/// It has the same name each time.
#[test]
fn a_certificate_that_was_signed_beside_its_request_is_not_left_over() {
    let (cluster, machine) = agent_of_a_cluster();
    let dir = &machine.dir;
    let beside = dir.next_certificate(Kind::Agent);
    for (name, is_here) in [("second", true), ("third", false)] {
        let next = dir.renew(Kind::Agent).unwrap();
        let new = signed(&cluster, &next, name);
        let files = match is_here {
            true => vec![beside.clone()],
            false => vec![new.clone()],
        };
        if is_here {
            fs::copy(&new, &beside).unwrap();
        }
        install(&machine, &files).unwrap();
        assert_eq!(machine.own(Kind::Agent), certificate(&new));
        assert!(!beside.exists());
        // Only that one is at a place of ours.
        assert!(new.exists());
    }
    // Another certificate may still be needed.
    let next = dir.renew(Kind::Agent).unwrap();
    let new = signed(&cluster, &next, "fourth");
    fs::copy(machine.dir.certificate(Kind::Agent), &beside).unwrap();
    install(&machine, &[new]).unwrap();
    assert!(beside.exists());
}

/// The request of the first key is signed again while the next one is on its way.
#[test]
fn a_certificate_finds_the_key_that_it_is_for() {
    let (cluster, machine) = agent_of_a_cluster();
    let dir = &machine.dir;
    let key = fs::read(dir.key(Kind::Agent)).unwrap();
    let next = dir.renew(Kind::Agent).unwrap();
    let again = fs::read_to_string(dir.request(Kind::Agent)).unwrap();
    let again = cluster.sign(&again, "netanvil:agent:again", None).unwrap();
    install(&machine, &[again]).unwrap();
    is_usable(&machine, Kind::Agent);
    assert_eq!(fs::read(dir.key(Kind::Agent)).unwrap(), key);
    assert!(next.key.exists() && next.request.exists());
    install(&machine, &[signed(&cluster, &next, "next")]).unwrap();
    is_usable(&machine, Kind::Agent);
    assert_ne!(fs::read(dir.key(Kind::Agent)).unwrap(), key);
}

/// Its certificate has another name, and somebody uses both.
#[test]
fn a_key_of_somebody_else_is_not_in_the_way() {
    // Whoever uses it now need not be careful with it.
    for (name, kind, usual) in [
        ("agent.key", Kind::Agent, 0o600),
        ("leader.key", Kind::Leader, 0o644),
    ] {
        let (cluster, machine) = (Machine::new(Scope::Cluster, &[]), Machine::empty());
        let dir = machine.dir.path();
        fs::create_dir(dir).unwrap();
        for other in [name, "agent.pem"] {
            fs::write(dir.join(other), "theirs").unwrap();
            chmod(&dir.join(other), usual);
        }
        assert_eq!(machine.dir.waiting(kind).unwrap(), None);
        let wanted = match kind {
            Kind::Agent => addresses(&["agent.example"]),
            _ => Vec::new(),
        };
        let next = machine.dir.new_request(kind, &wanted).unwrap();
        assert!(next.is_next);
        assert_eq!(next.owner, None);
        assert_eq!(mode(&next.key), 0o600);
        assert_eq!(fs::read(dir.join(name)).unwrap(), b"theirs");
        let files = [signed(&cluster, &next, "a"), cluster.dir.trusted()];
        install(&machine, &files).unwrap();
        is_usable(&machine, kind);
        let old = dir.join(format!("{name}.old"));
        assert_eq!(fs::read(&old).unwrap(), b"theirs");
        assert_eq!(mode(&old), 0o600);
        assert_eq!(fs::read(dir.join("agent.pem")).unwrap(), b"theirs");
    }
}

/// A leader and an agent of a cluster from before there were kinds.
#[test]
fn older_certificates_can_be_renewed() {
    let tmp = tempfile::tempdir().unwrap();
    let old = tmp.path().join("old");
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/old-certs.sh");
    let made = std::process::Command::new(script)
        .arg(&old)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let machine = Machine {
        dir: dir(&old),
        tmp,
    };
    let cluster = Machine::empty();
    let ca = Ca::take_over(&old).unwrap();
    cluster.dir.init(&ca, &[], now()).unwrap();

    let agent = certificate(&machine.dir.certificate(Kind::Agent));
    for (kind, expected) in [
        (Kind::Agent, addresses(&["localhost", "127.0.0.1"])),
        (Kind::Leader, vec![]),
    ] {
        let before = fs::read(machine.dir.key(kind)).unwrap();
        let next = machine.dir.renew(kind).unwrap();
        assert_eq!(next.addresses, expected);
        // It does not say so.
        assert_eq!(next.owner, None);
        assert_eq!(fs::read(machine.dir.key(kind)).unwrap(), before);
        install(&machine, &[signed(&cluster, &next, "a")]).unwrap();
        is_usable(&machine, kind);
    }
    assert_ne!(machine.own(Kind::Agent), agent);
}

#[test]
fn without_a_certificate_there_is_nothing_to_renew() {
    let machine = Machine::empty();
    fs::create_dir(machine.dir.path()).unwrap();
    for (kind, request) in [
        (Kind::Leader, "certs request --as leader"),
        (Kind::Agent, "certs request ADDRESS... --as agent"),
    ] {
        // Not even if there is a key.
        for key in [None, Some(machine.dir.key(kind))] {
            if let Some(key) = &key {
                fs::write(key, "theirs").unwrap();
            }
            let before = contents(machine.dir.path());
            let error = machine.dir.renew(kind).unwrap_err().to_string();
            assert!(error.contains(request), "{error}");
            assert_eq!(contents(machine.dir.path()), before);
        }
    }
}

/// As in a try-out, whose certificates have all ended.
#[test]
fn where_the_ca_is_everything_happens_at_once() {
    let kinds = [Kind::Agent, Kind::Leader];
    let machine = Machine::empty();
    let earlier = now() - 400 * DAY;
    let ca = Ca::new(Scope::ThisMachine, earlier).unwrap();
    machine.dir.init(&ca, &kinds, earlier).unwrap();
    let dir = &machine.dir;
    for kind in kinds {
        let ended = dir.files(kind).server(kind, Clock::new(now));
        let ended = ended.err().unwrap().to_string();
        assert!(ended.contains(&format!("certs renew {kind}")), "{ended}");
        let ca = dir.ca_of(kind).unwrap().unwrap();
        // Nobody finds half of it in the way later. The lock is empty.
        let all = || {
            let mut all = contents(dir.path());
            all.remove(&dir.path().join("certs.lock"));
            all
        };
        let before = all();
        let too_long = Some("366d".parse().unwrap());
        for (lifetime, time, reason) in [
            (too_long, now(), "days"),
            // Only the CA itself knows that.
            (None, ca.until() + DAY, "certs renew ca"),
        ] {
            let error = dir.renew_here(&ca, kind, lifetime, time);
            let error = error.unwrap_err().to_string();
            assert!(error.contains(reason), "{error}");
            assert_eq!(all(), before);
        }

        let day = Some("1d".parse().unwrap());
        let details = dir.renew_here(&ca, kind, day, now()).unwrap();
        assert_eq!(
            details.mark.to_string(),
            format!("netanvil:{kind}:localhost")
        );
        assert!(details.until < now() + Duration::from_secs(25 * 60 * 60));
        let own = Serial::read(&machine.own(kind)).unwrap();
        assert_eq!(details.serial, own);
        is_usable(&machine, kind);
    }
    assert_eq!(machine.issued().len(), 4);
    let names = contents(dir.path()).into_keys();
    let left = names.filter(|path| path.to_string_lossy().contains("new"));
    assert_eq!(left.count(), 0);
}

/// It is what somebody has asked for last, for example because the agent has got another
/// name.
#[test]
fn where_the_ca_is_a_request_that_waits_is_used() {
    let machine = Machine::new(Scope::ThisMachine, &[Kind::Agent]);
    let dir = &machine.dir;
    let ca = dir.ca_of(Kind::Agent).unwrap().unwrap();
    let wanted = addresses(&["localhost", "agent.localhost"]);
    let next = dir.new_request(Kind::Agent, &wanted).unwrap();
    let details = dir.renew_here(&ca, Kind::Agent, None, now()).unwrap();
    assert_eq!(details.key, next.fingerprint);
    assert_eq!(details.addresses, wanted);
    is_usable(&machine, Kind::Agent);

    // If this CA cannot sign it, somebody has to decide what becomes of it.
    let elsewhere = addresses(&["agent.example"]);
    let next = dir.new_request(Kind::Agent, &elsewhere).unwrap();
    let before = contents(dir.path());
    for _ in 0..2 {
        let error = dir.renew_here(&ca, Kind::Agent, None, now()).unwrap_err();
        let error = error.to_string();
        for part in [
            &format!("{}: agent.example can be another", next.request.display()),
            &format!("remove it and {}", next.key.display()),
        ] {
            assert!(error.contains(part), "{error}");
        }
        assert_eq!(contents(dir.path()), before);
    }
    fs::remove_file(&next.request).unwrap();
    fs::remove_file(&next.key).unwrap();
    let details = dir.renew_here(&ca, Kind::Agent, None, now()).unwrap();
    assert_eq!(details.addresses, wanted);
}

/// Its owner would get a certificate with the name of this machine, and this machine none.
#[test]
fn where_the_ca_is_a_request_for_another_key_is_not_signed() {
    let kind = Kind::Agent;
    let (machine, other) = (Machine::new(Scope::ThisMachine, &[kind]), Machine::empty());
    let dir = &machine.dir;
    let ca = dir.ca_of(kind).unwrap().unwrap();
    let next = dir.new_request(kind, &addresses(&["localhost"])).unwrap();
    let wrong = other.dir.new_request(kind, &next.addresses).unwrap();
    fs::copy(wrong.request, &next.request).unwrap();
    let (before, issued) = (contents(dir.path()), machine.issued().len());
    for _ in 0..2 {
        let error = dir.renew_here(&ca, kind, None, now()).unwrap_err();
        let (error, key) = (error.to_string(), next.key.display());
        for part in [
            &format!("{}: this is not for the key {key}", next.request.display()),
            &format!("remove it and {key}"),
        ] {
            assert!(error.contains(part), "{error}");
        }
        assert_eq!(contents(dir.path()), before);
        assert_eq!(machine.issued().len(), issued);
    }
    fs::remove_file(&next.request).unwrap();
    fs::remove_file(&next.key).unwrap();
    dir.renew_here(&ca, kind, None, now()).unwrap();
    assert_eq!(machine.issued().len(), issued + 1);
    is_usable(&machine, kind);
}

/// Otherwise two could make a key at the same time, and only one of these stays.
#[test]
fn whoever_asks_waits_for_others() {
    let machine = Machine::new(Scope::ThisMachine, &[Kind::Agent, Kind::Leader]);
    let dir = &machine.dir;
    let ca = dir.ca_of(Kind::Leader).unwrap().unwrap();
    let request = || drop(dir.renew(Kind::Agent).unwrap());
    let renew = || drop(dir.renew_here(&ca, Kind::Leader, None, now()).unwrap());
    let both: [&(dyn Fn() + Sync); 2] = [&request, &renew];
    for ask in both {
        let busy = files::lock(&dir.path().join("certs")).unwrap();
        std::thread::scope(|scope| {
            let waiting = scope.spawn(ask);
            // Long enough for somebody who does not wait.
            std::thread::sleep(Duration::from_millis(200));
            assert!(!waiting.is_finished());
            drop(busy);
        });
    }
}

/// Somebody who has the CA of one cluster can take part in another one.
#[test]
fn a_ca_does_not_go_on_for_another() {
    let machine = Machine::new(Scope::Cluster, &[Kind::Leader]);
    let other = Machine::new(Scope::Cluster, &[]);
    let dir = &machine.dir;
    assert!(dir.ca_of(Kind::Leader).unwrap().is_some());
    assert!(dir.ca_of(Kind::Operator).unwrap().is_none());
    let own = fs::read(dir.trusted()).unwrap();
    let both = [own.clone(), fs::read(other.dir.trusted()).unwrap()].concat();

    // It is not trusted here any more.
    fs::copy(other.dir.trusted(), dir.trusted()).unwrap();
    assert!(dir.ca_of(Kind::Leader).unwrap().is_none());
    // Or it is, but the other one has signed the present certificate.
    fs::write(dir.trusted(), both).unwrap();
    assert!(dir.ca_of(Kind::Leader).unwrap().is_some());
    let next = dir.renew(Kind::Leader).unwrap();
    install(&machine, &[signed(&other, &next, "a")]).unwrap();
    assert!(dir.ca_of(Kind::Leader).unwrap().is_none());
}

/// The file has another name than its content.
#[test]
fn nobody_gets_the_next_certificate_of_another_kind() {
    let machine = Machine::new(Scope::ThisMachine, &[Kind::Agent, Kind::Leader]);
    let dir = &machine.dir;
    for (from, to) in [
        (dir.key(Kind::Leader), dir.key(Kind::Agent)),
        (dir.certificate(Kind::Leader), dir.certificate(Kind::Agent)),
    ] {
        fs::copy(from, to).unwrap();
    }
    let before = contents(dir.path());
    let error = dir.renew(Kind::Agent).unwrap_err().to_string();
    assert!(error.contains("has to be one of kind agent"), "{error}");
    assert_eq!(contents(dir.path()), before);
}

/// Somebody else could have changed what is there.
#[test]
fn nothing_is_renewed_in_a_directory_that_others_can_change() {
    let (_, machine) = agent_of_a_cluster();
    chmod(machine.dir.path(), 0o777);
    let error = machine.dir.renew(Kind::Agent).unwrap_err();
    assert!(matches!(error, Error::File { .. }), "{error}");
    chmod(machine.dir.path(), 0o700);
    machine.dir.renew(Kind::Agent).unwrap();
}
