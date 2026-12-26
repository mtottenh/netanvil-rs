//! Those who have logged in at a leader daemon. It is as if they had done that, but nobody
//! needs an SSH key.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use netanvil_certs::testing::machine;
use netanvil_certs::{files, Files, Login, LoginDir, NewKey, Request, UserCa};
use netanvil_login::{roles, Proof, User, Users};
use netanvil_serve::{Kind, Mark, Name};

/// One user for each role, who is called like it.
pub struct Logins(tempfile::TempDir);

impl Logins {
    /// At the daemon with these results and the certificates of the running test, which must
    /// not have been started yet.
    pub fn at(results: &Path) -> Self {
        files::create_dir_all(results).unwrap();
        let (list, now) = (results.join("users.json"), SystemTime::now());
        let users = roles().map(|role| {
            let name: Name = role.as_str().parse().unwrap();
            let proof = Proof {
                method: "ssh-key".into(),
                subject: format!("that of {name}"),
            };
            User::new(name, role, proof, now).unwrap()
        });
        let users: Vec<_> = users.collect();
        Users::change(&list, SystemTime::now, |all| {
            all.extend(users);
            Ok(())
        })
        .unwrap();
        let logins = Self(tempfile::tempdir().unwrap());
        for role in roles() {
            let to = logins.dir(role);
            log_in(
                role.as_str(),
                results,
                &list,
                &machine().dir().trusted(),
                to,
            );
        }
        logins
    }

    fn dir(&self, role: Kind) -> PathBuf {
        self.0.path().join(role.as_str())
    }

    /// What this user has got.
    pub fn files(&self, role: Kind) -> Files {
        LoginDir::at(self.dir(role)).files()
    }
}

/// Give somebody in a list of users a certificate for the daemon with these results. `ca` has
/// signed that of the daemon.
pub fn log_in(name: &str, results: &Path, list: &Path, ca: &Path, to: PathBuf) -> Files {
    let now = SystemTime::now();
    let users = Users::read(list).unwrap();
    let user = users.iter().find(|user| user.name.to_string() == name);
    let user = user.unwrap();
    let login = Login {
        user: user.id(),
        proof: user.proofs[0].fingerprint(),
    };
    let mark = Mark {
        kind: user.role,
        name: user.name.clone(),
    };
    let key = NewKey::new().unwrap();
    let request = Request::from_pem(key.request().unwrap().as_bytes()).unwrap();
    let user_ca = UserCa::open(&results.join(UserCa::DIR), now).unwrap();
    let certificate = user_ca.sign(mark, login, &request.key, None, now).unwrap();
    let certificate = certificate.record(|_| Ok::<_, ()>(())).unwrap();
    let ca = std::fs::read_to_string(ca).unwrap();
    let dir = LoginDir::at(to);
    dir.store(key, &certificate, &ca, String::new()).unwrap();
    dir.files()
}
