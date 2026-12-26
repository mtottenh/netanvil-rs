//! Those who have logged in at a leader daemon. It is as if they had done that, but nobody
//! needs an SSH key.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use netanvil_certs::testing::machine;
use netanvil_certs::{files, Error, Files, Login, LoginDir, NewKey, Request, UserCa};
use netanvil_login::{roles, Proof, User, Users};
use netanvil_serve::{Kind, Mark, Name};

/// One user for each role, who is called like it.
pub struct Logins {
    /// Has a directory for each of them.
    dir: tempfile::TempDir,
    /// The directory of the daemon.
    results: PathBuf,
}

impl Logins {
    /// At the daemon with these results and the certificates of the running test, which must
    /// not have been started yet.
    pub fn at(results: &Path) -> Self {
        files::create_dir_all(results).unwrap();
        let now = SystemTime::now();
        let users = roles().map(|role| {
            let name: Name = role.as_str().parse().unwrap();
            let proof = Proof {
                method: "ssh-key".into(),
                subject: format!("that of {name}"),
            };
            User::new(name, role, proof, now).unwrap()
        });
        let users: Vec<_> = users.collect();
        let logins = Self {
            dir: tempfile::tempdir().unwrap(),
            results: results.into(),
        };
        Users::change(&logins.list(), SystemTime::now, |all| {
            all.extend(users);
            Ok(())
        })
        .unwrap();
        roles().for_each(|role| logins.log_in_again(role));
        logins
    }

    fn list(&self) -> PathBuf {
        self.results.join("users.json")
    }

    /// Where the login of this user is.
    pub fn dir(&self, name: Kind) -> PathBuf {
        self.dir.path().join(name.as_str())
    }

    /// What this user has got.
    pub fn files(&self, name: Kind) -> Files {
        LoginDir::at(self.dir(name)).files()
    }

    /// Change this user in the list, as `netanvil-cli users set` does.
    pub fn change(&self, name: Kind, change: impl FnOnce(&mut User) -> Result<(), Error>) {
        let changed = Users::change(&self.list(), SystemTime::now, |all| {
            let mut all = all.iter_mut();
            let user = all.find(|user| user.name.to_string() == name.as_str());
            change(user.unwrap())
        });
        changed.unwrap();
    }

    /// Remove this user from the list, as `netanvil-cli users remove` does.
    pub fn remove(&self, name: Kind) {
        let removed = Users::change(&self.list(), SystemTime::now, |all| {
            all.retain(|user| user.name.to_string() != name.as_str());
            Ok(())
        });
        removed.unwrap();
    }

    /// The next login of this user.
    pub fn log_in_again(&self, name: Kind) {
        let ca = machine().dir().trusted();
        let to = self.dir(name);
        log_in(name.as_str(), &self.results, &self.list(), &ca, to);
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
    let until = user.until.map(SystemTime::from);
    let certificate = user_ca.sign(mark, login, &request.key, until, now);
    let certificate = certificate.unwrap().record(|_| Ok::<_, ()>(())).unwrap();
    let ca = std::fs::read_to_string(ca).unwrap();
    let dir = LoginDir::at(to);
    dir.store(key, &certificate, &ca, String::new()).unwrap();
    dir.files()
}
