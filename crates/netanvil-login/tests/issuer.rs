//! Who gets which certificate at login.

mod common;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use common::*;
use netanvil_login::{roles, Failure, Prover, Start};
use netanvil_serve::Kind;
use rcgen::{CertificateParams, DnType, SanType};

/// All of them look the same to the client.
fn is_refused(failure: &Failure, reason: &str) {
    assert!(matches!(failure, Failure::Refused(_)), "{failure:?}");
    let other = Failure::Refused("something else".into());
    assert_eq!(failure.answer(), other.answer());
    assert!(failure.reason().contains(reason), "{}", failure.reason());
}

#[tokio::test]
async fn the_list_decides_about_the_certificate() {
    let leader = Leader::new();
    let key = SshKeyPair::ed25519();
    let own = |role| {
        leader.change(|users| users.clear());
        leader.add("ann", role, key.proof());
    };
    for (role, lifetime) in [
        (Kind::Viewer, DAY),
        (Kind::Operator, DAY),
        (Kind::Submitter, 8 * HOUR),
        (Kind::Metrics, 30 * DAY),
        (Kind::Signal, 30 * DAY),
    ] {
        own(role);
        let certificate = leader.log_in(start("ann", &key)).await;
        assert_eq!(certificate.mark.to_string(), format!("netanvil:{role}:ann"));
        assert_eq!(certificate.addresses, []);
        assert_eq!(certificate.until, now() + lifetime);
        let users = leader.users();
        let owner = users.owner(&certificate, now()).unwrap();
        assert_eq!((owner.name.as_str(), owner.role), ("ann", role));
    }
    assert_eq!(roles().count(), 5);
}

/// The key, and nothing else.
#[tokio::test]
async fn a_client_only_brings_its_key() {
    let leader = Leader::new();
    let key = SshKeyPair::ed25519();
    leader.add("ann", Kind::Viewer, key.proof());
    let plain = leader.log_in(start("ann", &key)).await;

    let mut params = CertificateParams::new(["leader.example".to_string()]).unwrap();
    params
        .distinguished_name
        .push(DnType::CommonName, "netanvil operator root");
    for name in ["netanvil:operator:root", "netanvil-login:00:00"] {
        params
            .subject_alt_names
            .push(SanType::URI(name.try_into().unwrap()));
    }
    let mut prover = Signs(&key, Parts::default());
    let greedy = Start::new("ann", request(params), CONNECTION, &mut prover).unwrap();
    let certificate = leader.log_in(greedy).await;
    assert_eq!(certificate.mark, plain.mark);
    assert_eq!(certificate.login, plain.login);
    assert_eq!(certificate.addresses, []);
    assert_ne!(certificate.key, plain.key);
    assert_ne!(certificate.serial, plain.serial);

    // There is no place for more.
    let more = |field: &str| {
        let mut message = serde_json::to_value(start("ann", &key)).unwrap();
        message[field] = "operator".into();
        serde_json::from_value::<Start>(message)
    };
    assert!(more("name").is_ok());
    for field in ["role", "until", "lifetime"] {
        assert!(more(field).is_err(), "{field}");
    }
}

#[tokio::test]
async fn nobody_learns_who_is_in_the_list() {
    let leader = Leader::new();
    let [ann, bob, eve] = [(); 3].map(|()| SshKeyPair::ed25519());
    leader.add("ann", Kind::Operator, ann.proof());
    leader.add("bob", Kind::Viewer, bob.proof());
    leader.change(|users| users[1].until = Some(now().into()));

    let mut wrong_key = start("ann", &eve);
    // Her own signature, on another connection.
    wrong_key.message = Signs(&ann, Parts::default())
        .first(&wrong_key.binding([8; 32]))
        .unwrap();
    for (start, reason) in [
        (start("ann", &eve), "nobody is registered"),
        (start("carol", &eve), "nobody is registered"),
        (start("bob", &ann), "belongs to ann"),
        (start("carol", &ann), "belongs to ann"),
        (start("bob", &bob), "only log in until"),
        (wrong_key, "signature is wrong"),
    ] {
        is_refused(&leader.refusal(start).await, reason);
    }
    assert!(leader.record().is_empty());
    leader.log_in(start("ann", &ann)).await;
}

/// Whoever cannot prove anything does not even find out that there is no list.
#[tokio::test]
async fn the_proof_comes_before_the_list() {
    let leader = Leader::new();
    let good = start("ann", &SshKeyPair::ed25519());
    let mut bad = good.clone();
    bad.name = "bob".into();
    is_refused(&leader.refusal(bad).await, "signature is wrong");
    let failure = leader.refusal(good).await;
    assert!(matches!(failure, Failure::Unavailable(_)), "{failure:?}");
}

/// The proof is for exactly this request on this connection.
#[tokio::test]
async fn a_proof_is_no_use_to_anybody_else() {
    let leader = Leader::new();
    let key = SshKeyPair::ed25519();
    leader.add("ann", Kind::Operator, key.proof());
    let good = start("ann", &key);
    let mut other_name = good.clone();
    other_name.name = "bob".into();
    let mut other_key = good.clone();
    other_key.request = request(CertificateParams::default());
    let mut other_connection = good.clone();
    let mut prover = Signs(&key, Parts::default());
    other_connection.message = prover.first(&good.binding([8; 32])).unwrap();
    for start in [other_name, other_key, other_connection] {
        is_refused(&leader.refusal(start).await, "signature is wrong");
    }
    leader.log_in(good).await;
}

#[tokio::test]
async fn a_message_that_nobody_could_accept_is_explained() {
    let leader = Leader::new();
    let key = SshKeyPair::ed25519();
    leader.add("ann", Kind::Operator, key.proof());
    let good = start("ann", &key);
    let with = |change: &dyn Fn(&mut Start)| {
        let mut start = good.clone();
        change(&mut start);
        start
    };
    for (start, reason) in [
        (with(&|s| s.version = 2), "version 1"),
        (with(&|s| s.method = "password".into()), "ssh-key"),
        (with(&|s| s.name = "Ann".into()), "\"Ann\""),
        (
            with(&|s| s.request = "nothing".into()),
            "certificate request",
        ),
        (
            with(&|s| s.request.replace_range(100..101, "?")),
            "certificate request",
        ),
    ] {
        let failure = leader.refusal(start).await;
        assert!(matches!(failure, Failure::Unusable(_)), "{failure:?}");
        assert!(failure.answer().contains(reason), "{}", failure.answer());
    }
}

/// Otherwise nobody could find out later who has used it.
#[tokio::test]
async fn a_login_that_is_not_recorded_does_not_happen() {
    let leader = Leader::new();
    let key = SshKeyPair::ed25519();
    leader.add("ann", Kind::Operator, key.proof());
    leader.disk_is_full.store(true, Ordering::Relaxed);
    let failure = leader.refusal(start("ann", &key)).await;
    assert!(matches!(failure, Failure::Unavailable(_)), "{failure:?}");
    assert!(failure.reason().contains("the disk is full"));
    assert!(!failure.answer().contains("disk"));

    leader.disk_is_full.store(false, Ordering::Relaxed);
    let certificate = leader.log_in(start("ann", &key)).await;
    let proof = key.proof().subject;
    let line = format!("operator ann ssh-key \"{proof}\" {}", certificate.serial);
    assert_eq!(leader.record(), [line]);
}

/// Going on with an older one could let somebody in who was removed.
#[tokio::test]
async fn without_a_proper_list_nobody_gets_in() {
    let leader = Leader::new();
    let key = SshKeyPair::ed25519();
    leader.add("ann", Kind::Operator, key.proof());
    leader.log_in(start("ann", &key)).await;
    let good = std::fs::read(leader.list()).unwrap();
    let half = &good[..good.len() / 2];
    for damaged in [Some(half), Some(&[]), None] {
        std::fs::remove_file(leader.list()).unwrap_or_default();
        if let Some(damaged) = damaged {
            std::fs::write(leader.list(), damaged).unwrap();
        }
        let failure = leader.refusal(start("ann", &key)).await;
        assert!(matches!(failure, Failure::Unavailable(_)), "{failure:?}");
        assert!(
            failure.reason().contains("users.json"),
            "{}",
            failure.reason()
        );
        assert!(!failure.answer().contains("users.json"));
    }
    std::fs::write(leader.list(), good).unwrap();
    leader.log_in(start("ann", &key)).await;
    assert_eq!(leader.record().len(), 2);
}

#[tokio::test]
async fn an_end_in_the_list_is_the_end_of_the_certificate() {
    let leader = Leader::new();
    let key = SshKeyPair::ed25519();
    leader.add("ann", Kind::Operator, key.proof());
    let until = |time| leader.change(|users| users[0].until = Some(time));
    until((now() + HOUR).into());
    let certificate = leader.log_in(start("ann", &key)).await;
    assert_eq!(certificate.until, now() + HOUR);
    until((now() + 100 * DAY).into());
    let certificate = leader.log_in(start("ann", &key)).await;
    assert_eq!(certificate.until, now() + DAY);
}

/// The threads of a service share one.
#[tokio::test]
async fn several_can_log_in_at_the_same_time() {
    let leader = Arc::new(Leader::new());
    let names: Vec<_> = (0..8).map(|i| format!("user{i}")).collect();
    let logins: Vec<_> = names
        .iter()
        .map(|name| {
            let key = SshKeyPair::ed25519();
            leader.add(name, Kind::Viewer, key.proof());
            let (leader, start) = (leader.clone(), start(name, &key));
            tokio::spawn(async move { leader.start(start).await })
        })
        .collect();
    for (login, name) in logins.into_iter().zip(names) {
        let certificate = details(login.await.unwrap().unwrap());
        assert_eq!(certificate.mark.name.as_str(), name);
    }
    assert_eq!(leader.record().len(), 8);
}
