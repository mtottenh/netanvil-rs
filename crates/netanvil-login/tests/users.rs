//! The list of users: what can be in it, and which certificates still count.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, SystemTime};

use common::*;
use netanvil_certs::{Details, Error};
use netanvil_login::{Proof, Time, User, Users};
use netanvil_serve::Kind;
use serde_json::{json, Value};

fn proof(subject: &str) -> Proof {
    Proof {
        method: "ssh-key".into(),
        subject: subject.into(),
    }
}

fn user(name: &str, role: Kind, subject: &str) -> User {
    User::new(name.parse().unwrap(), role, proof(subject), now()).unwrap()
}

/// A leader with two users.
fn leader() -> Leader {
    let leader = Leader::new();
    leader.add("ann", Kind::Operator, proof("a"));
    leader.add("bob", Kind::Viewer, proof("b"));
    leader
}

fn json(leader: &Leader) -> Value {
    serde_json::from_slice(&std::fs::read(leader.list()).unwrap()).unwrap()
}

#[test]
fn the_file_is_for_people_as_well() {
    let leader = leader();
    let until: Time = "2027-03-31T00:00:00Z".parse().unwrap();
    leader.change(|users| users[1].until = Some(until));
    let users = leader.users();
    let [ann, bob] = [0, 1].map(|i| users.iter().nth(i).unwrap());
    let changed = Time::from(now()).to_string();
    // Of an entry for a proof. Nothing else has to know it.
    let list = json(&leader);
    let id = |user: usize| list["users"][user]["proofs"][0]["id"].clone();
    for id in [id(0), id(1)] {
        assert_eq!(id.as_str().map(str::len), Some(32), "{id}");
    }
    let expected = json!({
        "version": 1,
        "changed": changed,
        "users": [
            {
                "id": ann.id().to_string(),
                "name": "ann",
                "role": "operator",
                "proofs": [
                    { "id": id(0), "proof": { "method": "ssh-key", "subject": "a" } },
                ],
                "changed": changed,
            },
            {
                "id": bob.id().to_string(),
                "name": "bob",
                "role": "viewer",
                "proofs": [
                    { "id": id(1), "proof": { "method": "ssh-key", "subject": "b" } },
                ],
                "until": "2027-03-31T00:00:00Z",
                "changed": changed,
            },
        ],
    });
    assert_eq!(list, expected);
    let text = std::fs::read_to_string(leader.list()).unwrap();
    assert!(text.lines().count() > 20 && text.ends_with("}\n"), "{text}");
    let mode = leader.list().metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o600);
}

/// Whatever is wrong with it: nobody gets in, instead of somebody else.
#[test]
fn a_damaged_list_is_an_error() {
    let leader = leader();
    leader.change(|users| users[1].until = Some((now() + DAY).into()));
    let good = json(&leader);
    let with = |path: &str, value: Value| {
        let mut list = good.clone();
        *list.pointer_mut(path).unwrap() = value;
        list
    };
    let more = |path: &str, field: &str| {
        let mut list = good.clone();
        list.pointer_mut(path).unwrap()[field] = "x".into();
        list
    };
    let without = |path: &str, field: &str| {
        let mut list = good.clone();
        let object = list.pointer_mut(path).unwrap().as_object_mut().unwrap();
        object.remove(field).unwrap();
        list
    };
    let id = good["users"][1]["id"].clone();
    let known = good["users"][1]["proofs"][0].clone();
    let (known_id, proof) = (known["id"].clone(), known["proof"].clone());
    let twice = json!([{ "id": "0".repeat(32), "proof": proof }, known]);
    let of_bob = |id: &Value| format!("the number {} of bob", id.as_str().unwrap());
    for (list, reason) in [
        (with("/version", 2.into()), "version 2"),
        (more("", "groups"), "unknown field `groups`"),
        (
            more("/users/0", "permissions"),
            "unknown field `permissions`",
        ),
        (more("/users/0/proofs/0", "role"), "unknown field `role`"),
        (
            more("/users/0/proofs/0/proof", "role"),
            "unknown field `role`",
        ),
        (without("/users/0/proofs/0", "id"), "missing field `id`"),
        (without("", "users"), "missing field `users`"),
        (without("/users/0", "id"), "missing field `id`"),
        (without("/users/0", "role"), "missing field `role`"),
        (with("/users/0/id", "1234".into()), "\"1234\""),
        (with("/users/0/name", "Ann".into()), "\"Ann\""),
        (with("/users/1/until", "soon".into()), "\"soon\""),
        (with("/users/1/until", "2027-03-31".into()), "in UTC"),
        (
            with("/users/1/until", "2027-03-31T00:00:00+01:00".into()),
            "in UTC",
        ),
        (
            with("/users/1/until", "9999-12-31T23:59:59-01:00".into()),
            "in UTC",
        ),
        (with("/changed", "yesterday".into()), "\"yesterday\""),
        // As these, nobody can log in.
        (with("/users/0/role", "root".into()), "\"root\""),
        (
            with("/users/0/role", "leader".into()),
            "cannot log in as leader",
        ),
        (
            with("/users/0/role", "agent".into()),
            "cannot log in as agent",
        ),
        (
            with("/users/0/role", "server".into()),
            "cannot log in as server",
        ),
        // Whose certificate is it?
        (with("/users/0/name", "bob".into()), "the name bob"),
        (with("/users/0/id", id.clone()), &*of_bob(&id)),
        (
            with("/users/0/proofs/0/id", known_id.clone()),
            &*of_bob(&known_id),
        ),
        (
            with("/users/0/proofs/0/proof", proof),
            "ssh-key \"b\" cannot belong to both ann and bob",
        ),
        (
            with("/users/1/proofs", twice),
            "ssh-key \"b\" of bob is in the list twice",
        ),
        (with("/users/0/proofs", json!([])), "nothing to log in with"),
    ] {
        std::fs::write(leader.list(), list.to_string()).unwrap();
        let error = Users::read(&leader.list()).unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
        assert!(error.contains("users.json"), "{error}");
        // Nor can it be changed.
        let changed = Users::change(&leader.list(), now, |users| {
            users.clear();
            Ok(())
        });
        assert!(changed.is_err(), "{reason}");
        let after = std::fs::read_to_string(leader.list()).unwrap();
        assert_eq!(after, list.to_string());
    }
    std::fs::write(leader.list(), good.to_string()).unwrap();
    assert_eq!(leader.users().iter().count(), 2);
}

#[test]
fn a_proof_is_shown_in_one_line() {
    let proof = Proof {
        method: "a\nb".into(),
        subject: "c\nd \"e\"".into(),
    };
    assert_eq!(proof.to_string(), r#"a\nb "c\nd \"e\"""#);
}

#[test]
fn a_mistake_changes_nothing() {
    let leader = leader();
    let before = std::fs::read(leader.list()).unwrap();
    for (user, reason) in [
        (user("ann", Kind::Viewer, "c"), "the name ann"),
        (user("carol", Kind::Viewer, "a"), "ssh-key \"a\""),
        (
            user("carol", Kind::Leader, "c"),
            "metrics, viewer, signal, submitter, operator",
        ),
    ] {
        let changed = Users::change(&leader.list(), now, |users| {
            users.push(user);
            Ok(())
        });
        let error = changed.unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
        assert_eq!(std::fs::read(leader.list()).unwrap(), before);
    }
    let refused = Users::change(&leader.list(), now, |users| {
        users.clear();
        Err::<(), _>(Error::Refused("changed my mind".into()))
    });
    assert!(refused.is_err());
    assert_eq!(std::fs::read(leader.list()).unwrap(), before);
    // So large that nobody could read it again.
    let too_many = Users::change(&leader.list(), now, |users| {
        (0..10_000).try_for_each(|i| users[0].add(proof(&i.to_string())))
    });
    let error = too_many.unwrap_err().to_string();
    assert!(error.contains("too large"), "{error}");
    assert_eq!(std::fs::read(leader.list()).unwrap(), before);
}

#[test]
fn it_shows_what_has_changed_when() {
    let leader = leader();
    let later = || now() + DAY;
    let changed = |leader: &Leader| {
        let users = leader.users();
        let each: Vec<_> = users.iter().map(User::changed).collect();
        (users.changed(), each)
    };
    let (first, second) = (Time::from(now()), Time::from(later()));
    assert_eq!(Time::from(now() + Duration::from_millis(500)), first);
    assert_eq!(changed(&leader), (first, vec![first, first]));
    let ids: Vec<_> = leader.users().iter().map(User::id).collect();

    Users::change(&leader.list(), later, |users| {
        users[1].role = Kind::Submitter;
        Ok(())
    })
    .unwrap();
    assert_eq!(changed(&leader), (second, vec![first, second]));
    // It is still the same person.
    let after: Vec<_> = leader.users().iter().map(User::id).collect();
    assert_eq!(after, ids);
    assert_ne!(ids[0], ids[1]);

    Users::change(&leader.list(), later, |users| {
        users.remove(1);
        Ok(())
    })
    .unwrap();
    assert_eq!(changed(&leader), (second, vec![first]));
}

/// None of them is lost.
#[test]
fn changes_at_the_same_time_wait_for_each_other() {
    let leader = Leader::new();
    let list = leader.list();
    std::thread::scope(|scope| {
        for i in 0..8 {
            let list = &list;
            scope.spawn(move || {
                let user = user(&format!("user{i}"), Kind::Viewer, &i.to_string());
                Users::change(list, now, |users| {
                    users.push(user);
                    Ok(())
                })
                .unwrap();
            });
        }
    });
    assert_eq!(leader.users().iter().count(), 8);
}

/// What is over does not depend on how long a change has waited for another one.
#[test]
fn a_change_happens_at_the_time_when_nobody_else_changes_the_list() {
    let leader = leader();
    let lock = leader.list().with_extension("lock");
    let is_locked = || {
        let lock = std::fs::File::options().write(true).open(&lock);
        lock.unwrap().try_lock().is_err()
    };
    assert!(!is_locked());
    let later = || {
        assert!(is_locked());
        now() + DAY
    };
    Users::change(&leader.list(), later, |_| Ok(())).unwrap();
    assert_eq!(leader.users().changed(), Time::from(now() + DAY));
    assert!(!is_locked());
}

/// Whoever can write into it can log in with every role.
#[test]
fn a_list_that_others_can_change_is_not_used() {
    let leader = leader();
    let list = leader.list();
    let dir = list.parent().unwrap();
    for (path, good, bad) in [
        (&*list, 0o600, 0o620),
        (&*list, 0o600, 0o602),
        (dir, 0o700, 0o777),
    ] {
        let set = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(path, mode).unwrap()
        };
        set(bad);
        assert!(Users::read(&list).is_err(), "{path:?} {bad:o}");
        let changed = Users::change(&list, now, |_| Ok(()));
        assert!(changed.is_err(), "{path:?} {bad:o}");
        if path == dir {
            // Nor is there a new one.
            let files = || std::fs::read_dir(dir).unwrap().count();
            let before = files();
            let created = Users::change(&dir.join("new.json"), now, |_| Ok(()));
            assert!(created.is_err());
            assert_eq!(files(), before);
        }
        set(good);
        assert!(Users::read(&list).is_ok());
    }
}

/// Somebody who had to go does not come back with a certificate from before.
#[tokio::test]
async fn only_what_is_still_in_the_list_counts() {
    let leader = Leader::new();
    let (key, other_key) = (SshKeyPair::ed25519(), SshKeyPair::p256());
    leader.add("ann", Kind::Operator, key.proof());
    leader.change(|users| users[0].add(other_key.proof()).unwrap());
    let old = leader.log_in(start("ann", &key)).await;
    let owner = |time: SystemTime| {
        let users = leader.users();
        users.owner(&old, time).map(|user| user.name.to_string())
    };
    assert_eq!(owner(now()), Ok("ann".into()));
    let before = std::fs::read(leader.list()).unwrap();

    type Change = Box<dyn Fn(&mut Vec<User>)>;
    let changes: [(Change, &str); 8] = [
        (Box::new(|users| users.clear()), "removed"),
        // Even if she comes back, with the same key.
        (
            Box::new(|users| {
                let ann = users.remove(0);
                let proof = ann.proofs[0].proof.clone();
                let new = User::new(ann.name, ann.role, proof, now());
                users.push(new.unwrap());
            }),
            "removed",
        ),
        (Box::new(|users| users[0].role = Kind::Viewer), "viewer ann"),
        (
            Box::new(|users| users[0].name = "ann2".parse().unwrap()),
            "operator ann2",
        ),
        // The laptop with this key is lost.
        (
            Box::new(|users| drop(users[0].proofs.remove(0))),
            "ended this login of ann",
        ),
        // For another method, the same text can stand for somebody else.
        (
            Box::new(|users| users[0].proofs[0].proof.method = "other".into()),
            "ended this login of ann",
        ),
        (
            Box::new(|users| users[0].end_logins().unwrap()),
            "ended this login of ann",
        ),
        (
            Box::new(|users| users[0].until = Some(now().into())),
            "only log in until",
        ),
    ];
    for (change, reason) in changes {
        leader.change(|users| change(users));
        let error = owner(now()).unwrap_err();
        assert!(error.contains(reason), "{error}");
        std::fs::write(leader.list(), &before).unwrap();
        assert_eq!(owner(now()), Ok("ann".into()));
    }

    // The end comes by itself.
    leader.change(|users| users[0].until = Some((now() + HOUR).into()));
    assert!(owner(now()).is_ok());
    assert!(owner(now() + HOUR).is_err());

    // One that the administrator has signed says nothing about a login.
    let mut signed = old.clone();
    signed.login = None;
    let error = leader.users().owner(&signed, now()).map(drop).unwrap_err();
    assert!(error.contains("does not come from a login"), "{error}");
}

/// Another key for the same person does not end what the first one has led to.
#[tokio::test]
async fn each_proof_has_its_own_certificates() {
    let leader = Leader::new();
    let (laptop, desk) = (SshKeyPair::ed25519(), SshKeyPair::ed25519());
    leader.add("ann", Kind::Operator, laptop.proof());
    leader.change(|users| users[0].add(desk.proof()).unwrap());
    let from_laptop = leader.log_in(start("ann", &laptop)).await;
    let from_desk = leader.log_in(start("ann", &desk)).await;
    let without = |key: &SshKeyPair| {
        let proof = key.proof();
        leader.change(|users| users[0].proofs.retain(|known| known.proof != proof))
    };
    without(&laptop);
    let count = |certificate: &Details| leader.users().owner(certificate, now()).is_ok();
    assert!(!count(&from_laptop) && count(&from_desk));
    // The laptop is back, but somebody else could have a copy of what was on it.
    leader.change(|users| users[0].add(laptop.proof()).unwrap());
    assert!(!count(&from_laptop) && count(&from_desk));
    let again = leader.log_in(start("ann", &laptop)).await;
    assert!(count(&again) && count(&from_desk));
    // Nobody knows which of them somebody has a copy of.
    leader.change(|users| users[0].end_logins().unwrap());
    assert!(!count(&again) && !count(&from_desk));
    assert!(count(&leader.log_in(start("ann", &laptop)).await));
}

/// Whoever undoes a change does not mean the certificates from before.
#[tokio::test]
async fn a_login_that_is_over_does_not_come_back() {
    type Change = fn(&mut User);
    let key = SshKeyPair::ed25519();
    let changes: [(Change, Change); 4] = [
        (
            |ann| ann.role = Kind::Viewer,
            |ann| ann.role = Kind::Operator,
        ),
        (
            |ann| ann.name = "ann2".parse().unwrap(),
            |ann| ann.name = "ann".parse().unwrap(),
        ),
        // The end passes before the second change.
        (
            |ann| ann.until = Some((now() + HOUR).into()),
            |ann| ann.until = None,
        ),
        (
            |ann| ann.until = Some((now() + HOUR).into()),
            |ann| ann.until = Some((now() + 3 * DAY).into()),
        ),
    ];
    for (i, (change, undo)) in changes.into_iter().enumerate() {
        let leader = Leader::new();
        leader.add("ann", Kind::Operator, key.proof());
        let old = leader.log_in(start("ann", &key)).await;
        let later = || now() + 2 * HOUR;
        let owner = |details: &Details| {
            let users = leader.users();
            users.owner(details, later()).map(|user| user.name.clone())
        };
        assert!(owner(&old).is_ok());
        leader.change(|users| change(&mut users[0]));
        assert!(owner(&old).is_err(), "{i}");
        let change_later = |change: Change| {
            Users::change(&leader.list(), later, |users| {
                change(&mut users[0]);
                Ok(())
            })
            .unwrap()
        };
        change_later(undo);
        let error = owner(&old).unwrap_err();
        assert!(error.contains("ended this login of ann"), "{i}: {error}");
        assert!(error.contains("netanvil-cli login"), "{error}");
        // Nor with any other change after that.
        change_later(|ann| ann.until = None);
        change_later(|ann| ann.until = Some((now() + 5 * DAY).into()));
        assert!(owner(&old).is_err(), "{i}");
        // She has to log in, and can.
        let new = leader.log_in(start("ann", &key)).await;
        assert_eq!(owner(&new).unwrap().to_string(), "ann");
    }
}

/// Programs log in once a week, and would have to wait for that.
#[tokio::test]
async fn other_changes_end_no_login() {
    let leader = Leader::new();
    let key = SshKeyPair::ed25519();
    leader.add("ann", Kind::Metrics, key.proof());
    let certificate = leader.log_in(start("ann", &key)).await;
    fn end(by: Duration) -> Option<Time> {
        Some(Time::from(now() + by))
    }
    type Change = fn(&mut Vec<User>);
    let changes: [Change; 8] = [
        |users| users[0].add(proof("a")).unwrap(),
        |users| drop(users[0].proofs.pop()),
        // An end that comes later than now ends nothing yet, even if it comes nearer.
        |users| users[0].until = end(10 * DAY),
        |users| users[0].until = end(DAY),
        |users| users[0].until = end(20 * DAY),
        |users| users[0].until = None,
        |users| users.push(user("bob", Kind::Viewer, "b")),
        |users| drop(users.remove(1)),
    ];
    for (i, change) in changes.into_iter().enumerate() {
        leader.change(change);
        let users = leader.users();
        let owner = users.owner(&certificate, now());
        assert_eq!(
            owner.map(User::id),
            Ok(users.iter().next().unwrap().id()),
            "{i}"
        );
    }
}

/// So whatever the daemon has refused stays refused.
#[tokio::test]
async fn the_clock_of_the_daemon_can_be_ahead_of_that_of_a_command() {
    let key = SshKeyPair::ed25519();
    for (left, is_over) in [(4 * MINUTE, true), (6 * MINUTE, false)] {
        let leader = Leader::new();
        leader.add("ann", Kind::Operator, key.proof());
        let old = leader.log_in(start("ann", &key)).await;
        leader.change(|users| users[0].until = Some((now() + left).into()));
        leader.change(|users| users[0].until = None);
        let users = leader.users();
        assert_eq!(users.owner(&old, now()).is_err(), is_over, "{left:?}");
    }
}
