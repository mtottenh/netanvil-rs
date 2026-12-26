//! The CA for the users of a leader, and what it signs.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use common::*;
use netanvil_certs::{Ca, Details, Error, Fingerprint, Lifetime, Login, Request, Scope, UserCa};
use netanvil_serve::{Kind, Mark};
use rcgen::{CertificateParams, KeyPair, SanType};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;

/// A leader with its CA, in the directory `user-ca`.
struct Leader {
    tmp: tempfile::TempDir,
    ca: UserCa,
}

impl Leader {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let ca = UserCa::open(&tmp.path().join("user-ca"), now()).unwrap();
        Self { tmp, ca }
    }

    fn place(&self) -> PathBuf {
        self.tmp.path().join("user-ca")
    }

    /// What somebody gets who logs in as this.
    fn log_in(&self, kind: Kind, until: Option<SystemTime>) -> Result<String, Error> {
        let mark: Mark = format!("netanvil:{kind}:ann").parse().unwrap();
        let key = Request::from_pem(request(&[]).as_bytes()).unwrap().key;
        let draft = self.ca.sign(mark, login(), &key, until, now())?;
        draft.record(|_| Ok(()))
    }
}

fn login() -> Login {
    Login {
        user: "0123456789abcdef0123456789abcdef".parse().unwrap(),
        proof: Fingerprint::of(b"a proof"),
    }
}

fn der(pem: &str) -> CertificateDer<'static> {
    CertificateDer::from_pem_slice(pem.as_bytes()).unwrap()
}

fn details(pem: &str) -> Details {
    Details::from_pem(pem.as_bytes()).unwrap()
}

#[test]
fn only_users_get_certificates_from_it() {
    let leader = Leader::new();
    for kind in Kind::ALL {
        let Some(lifetime) = Lifetime::by_login(*kind) else {
            let error = leader.log_in(*kind, None).unwrap_err().to_string();
            assert!(error.contains(&format!("log in as {kind}")), "{error}");
            continue;
        };
        let pem = leader.log_in(*kind, None).unwrap();
        let certificate = details(&pem);
        assert_eq!(certificate.mark.to_string(), format!("netanvil:{kind}:ann"));
        assert_eq!(certificate.login, Some(login()));
        assert_eq!(certificate.until, now() + lifetime.as_duration());

        assert_eq!(client(leader.ca.certificate(), &der(&pem), &[]), Ok(()));
        for address in ["localhost", "127.0.0.1", "leader.example"] {
            let as_server = server(leader.ca.certificate(), &der(&pem), &[], address);
            assert!(as_server.is_err(), "{address}");
        }
    }
}

#[test]
fn a_certificate_can_end_earlier_but_not_later() {
    let leader = Leader::new();
    let until = |time| details(&leader.log_in(Kind::Operator, Some(time)).unwrap()).until;
    assert_eq!(until(now() + DAY / 2), now() + DAY / 2);
    assert_eq!(until(now() + 2 * DAY), now() + DAY);
    let past = now() - Duration::from_secs(1);
    assert!(leader.log_in(Kind::Operator, Some(past)).is_err());
}

/// Neither of the two can stand in for the other.
#[test]
fn a_cluster_has_nothing_to_do_with_it() {
    let leader = Leader::new();
    let cluster = Machine::new(Scope::Cluster, &[Kind::Leader]);
    let ann = der(&leader.log_in(Kind::Operator, None).unwrap());
    let users = leader.ca.certificate();
    for chain in [&[], std::slice::from_ref(users)] {
        assert!(client(&cluster.trusted(), &ann, chain).is_err());
        assert_eq!(client(users, &ann, chain), Ok(()));
    }
    let own = cluster.own(Kind::Leader);
    assert!(client(users, &own, &[]).is_err());
    assert!(client(users, &own, &[cluster.trusted()]).is_err());

    // Its CA in this place, with all files.
    let place = leader.tmp.path().join("other");
    fs::create_dir(&place).unwrap();
    for name in ["ca.crt", "ca.key"] {
        fs::copy(cluster.dir.of_ca().join(name), place.join(name)).unwrap();
    }
    let error = UserCa::open(&place, now()).err().unwrap().to_string();
    assert!(error.contains("not a CA for the users"), "{error}");
    assert!(Ca::take_over(&place).is_ok());
    // The other way round, it would be the CA of all agents and leaders.
    let error = Ca::take_over(&leader.place()).err().unwrap().to_string();
    assert!(error.contains("must not be that of a cluster"), "{error}");
}

#[test]
fn it_is_created_once() {
    let tmp = tempfile::tempdir().unwrap();
    let place = tmp.path().join("user-ca");
    // By several processes at the same time, too.
    let open = || UserCa::open(&place, now()).unwrap().certificate().clone();
    let all: Vec<_> = std::thread::scope(|scope| {
        let all: Vec<_> = (0..8).map(|_| scope.spawn(open)).collect();
        all.into_iter().map(|one| one.join().unwrap()).collect()
    });
    assert!(all.iter().all(|one| *one == open()), "several CAs");

    let modes: Vec<_> = contents(tmp.path())
        .into_iter()
        .skip(1)
        .map(|(path, (mode, _))| (path.file_name().unwrap().to_owned(), mode))
        .collect();
    let expected = [("user-ca", 0o700), ("ca.crt", 0o600), ("ca.key", 0o600)];
    assert_eq!(modes, expected.map(|(name, mode)| (name.into(), mode)));
}

#[test]
fn it_can_be_replaced_by_several_at_the_same_time() {
    let leader = Leader::new();
    let place = leader.place();
    let new: Vec<_> = std::thread::scope(|scope| {
        let reset =
            || [(); 5].map(|()| UserCa::reset(&place, now()).unwrap().certificate().clone());
        let all: Vec<_> = (0..8).map(|_| scope.spawn(reset)).collect();
        all.into_iter()
            .flat_map(|one| one.join().unwrap())
            .collect()
    });
    // Each time by another one.
    for (i, one) in new.iter().enumerate() {
        assert!(one != leader.ca.certificate() && !new[..i].contains(one));
    }
    let last = UserCa::open(&place, now()).unwrap();
    assert!(new.contains(last.certificate()));
    // Nothing is left of the others.
    let names = fs::read_dir(leader.tmp.path()).unwrap();
    let mut names: Vec<_> = names.map(|file| file.unwrap().file_name()).collect();
    names.sort();
    assert_eq!(names, ["user-ca", "user-ca.lock"]);
}

/// Whoever has its key can log in as anybody.
#[test]
fn one_that_others_can_read_or_replace_is_not_used() {
    let leader = Leader::new();
    let place = leader.place();
    for (path, good, bad) in [
        (place.join("ca.key"), 0o600, 0o604),
        (place.join("ca.crt"), 0o600, 0o620),
        (place.clone(), 0o700, 0o770),
        (leader.tmp.path().into(), 0o700, 0o777),
    ] {
        set_mode(&path, bad);
        assert!(UserCa::open(&place, now()).is_err(), "{path:?} {bad:o}");
        set_mode(&path, good);
        assert!(UserCa::open(&place, now()).is_ok());
    }
    // Half of it is not the same as none.
    fs::remove_file(place.join("ca.crt")).unwrap();
    assert!(UserCa::open(&place, now()).is_err());
}

#[test]
fn it_does_not_end() {
    let leader = Leader::new();
    let later = now() + 100 * 365 * DAY;
    let key = Request::from_pem(request(&[]).as_bytes()).unwrap().key;
    let mark = "netanvil:operator:ann".parse().unwrap();
    let draft = leader.ca.sign(mark, login(), &key, None, later);
    assert_eq!(draft.unwrap().details().until, later + DAY);
}

#[test]
fn openssl_agrees() {
    let leader = Leader::new();
    let path = leader.tmp.path().join("ann.crt");
    fs::write(&path, leader.log_in(Kind::Operator, None).unwrap()).unwrap();
    let ca = leader.place().join("ca.crt");
    openssl_verify(&ca, &path, &["-purpose", "sslclient"]).unwrap();
    openssl_verify(&ca, &path, &["-purpose", "sslserver"]).unwrap_err();
    let cluster = Machine::new(Scope::Cluster, &[]);
    openssl_verify(&cluster.dir.trusted(), &path, &[]).unwrap_err();
}

/// Nobody could find out later who has got it.
#[test]
fn without_a_record_there_is_no_certificate() {
    let leader = Leader::new();
    let key = Request::from_pem(request(&[]).as_bytes()).unwrap().key;
    let mark: Mark = "netanvil:operator:ann".parse().unwrap();
    let draft = leader.ca.sign(mark, login(), &key, None, now()).unwrap();
    let expected = draft.details().clone();
    let given = draft.record(|details| {
        assert_eq!(*details, expected);
        Err("the disk is full")
    });
    assert_eq!(given, Err("the disk is full"));
}

#[test]
fn a_login_is_written_in_one_way() {
    let text = login().to_string();
    assert!(text.starts_with("netanvil-login:0123456789abcdef0123456789abcdef:sha256:"));
    assert_eq!(text.parse(), Ok(login()));
    let proof = Fingerprint::of(b"a proof").to_string();
    for bad in [
        String::new(),
        text.to_uppercase(),
        text.replace("-login", ""),
        text[..text.len() - 1].into(),
        text.clone() + "0",
        text.replace("sha256:", ""),
        format!("netanvil-login:0123456789abcdef:{proof}"),
        format!("netanvil-login:0123456789ABCDEF0123456789ABCDEF:{proof}"),
        format!("netanvil-login:{proof}"),
        "netanvil-login:".into(),
    ] {
        assert!(bad.parse::<Login>().is_err(), "{bad}");
    }
}

/// Whatever the CA has signed: it is clear whose certificate it is, or it is an
/// error.
#[test]
fn a_certificate_names_one_login() {
    let leader = Leader::new();
    let (ca, ca_key) = stolen(&leader.place());
    let with = |uris: &[&str]| {
        let mut params = CertificateParams::default();
        let uris = uris
            .iter()
            .map(|uri| SanType::URI((*uri).try_into().unwrap()));
        params.subject_alt_names = uris.collect();
        let key = KeyPair::generate().unwrap();
        let certificate = params.signed_by(&key, &ca, &ca_key).unwrap();
        Details::from_pem(certificate.pem().as_bytes())
    };
    let (mark, login) = ("netanvil:operator:ann", login().to_string());
    let other = login.replace("0123", "4567");
    // Something in another URI is not a login.
    let link = format!("https://example.com/?{other}");
    let good = with(&[&link, &login, mark]).unwrap();
    assert_eq!(good.login.unwrap().to_string(), login);
    assert_eq!(with(&[&link, mark]).unwrap().login, None);
    for (uris, reason) in [
        (&[mark, &login, &other][..], "more than one login"),
        (&[mark, &login, &login], "more than one login"),
        (&[mark, &login[..40]], "damaged"),
        (&[mark, &login[..100]], "not a fingerprint"),
        (&[mark, &login.replace("0123", "012")], "not an ID"),
        (&[&login], "no mark"),
    ] {
        let error = with(uris).unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
}

fn set_mode(path: &Path, mode: u32) {
    let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
    fs::set_permissions(path, mode).unwrap();
}
