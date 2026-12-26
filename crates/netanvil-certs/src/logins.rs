//! What somebody has got from the leaders at which he has logged in.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::files::{self, Rule, Step};
use crate::keys::PrivateKey;
use crate::{Details, Error, Files, Request};

/// The directory with what one leader has given to somebody. Each login replaces it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginDir(PathBuf);

impl LoginDir {
    /// Where the usual ones are, below the home directory.
    ///
    /// They are not in the directory for the certificates of a machine: it would exist from
    /// the first login on, and hide the one for services from every other command.
    pub const PLACE: &str = ".config/netanvil-logins";

    /// The directory with this path.
    pub fn at(path: PathBuf) -> Self {
        Self(path)
    }

    /// The usual one for a leader. The host can be an IPv6 address without its brackets.
    pub fn of_leader(host: &str, port: u16) -> Result<Self, Error> {
        let place = Self::usual_place().ok_or_else(|| {
            let why = "nobody knows where the home directory is, as HOME is not set. Name a \
                       directory for the login";
            Error::Refused(why.into())
        })?;
        Ok(Self(place.join(Self::name(host, port))))
    }

    /// Without a colon, which separates a password from the name of a file for some
    /// programs, such as curl.
    fn name(host: &str, port: u16) -> String {
        format!("{}_{port}", host.to_lowercase().replace(':', "-"))
    }

    /// The directory with all usual ones, if this user has a home.
    pub(crate) fn usual_place() -> Option<PathBuf> {
        Self::place(std::env::var_os("HOME"))
    }

    fn place(home: Option<OsString>) -> Option<PathBuf> {
        let home = home.filter(|home| !home.is_empty())?;
        Some(Path::new(&home).join(Self::PLACE))
    }

    /// All usual ones.
    pub fn all() -> Result<Vec<Self>, Error> {
        match Self::usual_place() {
            Some(place) => Self::all_in(&place),
            None => Ok(Vec::new()),
        }
    }

    /// All in this directory, if it exists.
    pub(crate) fn all_in(place: &Path) -> Result<Vec<Self>, Error> {
        if !files::exists(place)? {
            return Ok(Vec::new());
        }
        let entries = std::fs::read_dir(place).map_err(Error::io(place))?;
        let paths = entries.map(|entry| Ok(entry.map_err(Error::io(place))?.path()));
        let mut paths: Vec<PathBuf> = paths.collect::<Result<_, Error>>()?;
        paths.retain(|path| path.is_dir());
        paths.sort();
        Ok(paths.into_iter().map(Self).collect())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The CA of the leader, and the certificate and the key for it.
    pub fn files(&self) -> Files {
        let [trusted, certificate, key] =
            ["ca.crt", "client.crt", "client.key"].map(|name| self.0.join(name));
        Files {
            trusted,
            certificate,
            key,
        }
    }

    /// Whose certificate is in it.
    pub fn details(&self) -> Result<Details, Error> {
        files::check_dir(&self.0)?;
        let path = self.files().certificate;
        let pem = files::read(&path, Rule::Trusted)?;
        Details::from_pem(&pem).map_err(Error::file(&path))
    }

    /// What has been stored there with [`store`](Self::store) for the next login. `None` if
    /// there is nothing.
    pub fn memory(&self) -> Result<Option<Vec<u8>>, Error> {
        let path = self.memory_file();
        if !files::exists(&path)? {
            return Ok(None);
        }
        files::check_dir(&self.0)?;
        files::read(&path, Rule::Trusted).map(Some)
    }

    fn memory_file(&self) -> PathBuf {
        self.0.join("login.json")
    }

    /// Put a key, its certificate and the CA of the leader into this directory, which is
    /// created if it does not exist. All of it is in PEM form. The `memory` is for whoever
    /// logs in the next time.
    pub fn store(
        &self,
        key: NewKey,
        certificate: &str,
        ca: &str,
        memory: String,
    ) -> Result<Details, Error> {
        let details = Details::from_pem(certificate.as_bytes())?;
        if details.key != key.0.public()?.fingerprint() {
            return Err(Error::Refused(
                "the leader has sent a certificate for another key".into(),
            ));
        }
        files::create_dir_all(&self.0)?;
        files::check_dir(&self.0)?;
        let _lock = files::lock(&self.0.join(LOCK))?;
        let files = self.files();
        files::change(&[
            Step::Public(files.trusted, ca.into()),
            Step::Secret(files.key, key.0.pem().into_bytes()),
            Step::Public(files.certificate, certificate.into()),
            Step::Secret(self.memory_file(), memory.into_bytes()),
        ])?;
        Ok(details)
    }

    /// Delete what a login has put into this directory, and the directory itself if there
    /// is nothing else in it.
    pub fn delete(self) -> Result<(), Error> {
        let Files {
            trusted,
            certificate,
            key,
        } = self.files();
        let lock = self.0.join(LOCK).with_extension("lock");
        // The key is what matters.
        for path in [key, certificate, trusted, self.memory_file(), lock] {
            match std::fs::remove_file(&path) {
                Err(e) if !files::is_missing(&e) => return Err(Error::io(&path)(e)),
                _ => {}
            }
        }
        match std::fs::remove_dir(&self.0) {
            Err(e) if e.kind() != std::io::ErrorKind::DirectoryNotEmpty => {
                Err(Error::io(&self.0)(e))
            }
            _ => Ok(()),
        }
    }
}

/// See [`files::lock`].
const LOCK: &str = "login";

/// A new key for somebody who logs in. It is nowhere but here until there is a certificate
/// for it. It has no `Debug`, as somebody could show it by mistake.
pub struct NewKey(PrivateKey);

impl NewKey {
    pub fn new() -> Result<Self, Error> {
        Ok(Self(PrivateKey::new()?))
    }

    /// A request for its certificate, in PEM form.
    pub fn request(&self) -> Result<String, Error> {
        Ok(Request::create(&self.0, &[])?)
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use netanvil_serve::{Kind, Mark};

    use super::*;
    use crate::{Id, Login, UserCa};

    /// A certificate for the key.
    fn certificate(users: &UserCa, key: &NewKey) -> String {
        let request = Request::from_pem(key.request().unwrap().as_bytes()).unwrap();
        let login = Login {
            user: Id::new().unwrap(),
            proof: request.key.fingerprint(),
        };
        let mark = Mark {
            kind: Kind::Viewer,
            name: "ann".parse().unwrap(),
        };
        let signed = users.sign(mark, login, &request.key, None, SystemTime::now());
        signed.unwrap().record(|_| Ok::<_, ()>(())).unwrap()
    }

    #[test]
    fn a_login_replaces_the_one_before_and_leaves_nothing_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let users = UserCa::open(&tmp.path().join("users"), SystemTime::now()).unwrap();
        let dir = LoginDir::at(tmp.path().join("logins").join("leader_8080"));
        assert_eq!(dir.memory().unwrap(), None);
        let mut keys = Vec::new();
        for memory in ["first", "second"] {
            let key = NewKey::new().unwrap();
            let certificate = certificate(&users, &key);
            let stored = dir.store(key, &certificate, "the CA", memory.into());
            assert_eq!(stored.unwrap(), dir.details().unwrap());
            assert_eq!(dir.memory().unwrap().unwrap(), memory.as_bytes());
            keys.push(files::read(&dir.files().key, Rule::Secret).unwrap());
        }
        assert_ne!(keys[0], keys[1]);
        // For another key it is of no use.
        let other = certificate(&users, &NewKey::new().unwrap());
        let error = dir.store(NewKey::new().unwrap(), &other, "the CA", String::new());
        assert!(error.unwrap_err().to_string().contains("another key"));
        assert_eq!(
            files::read(&dir.files().key, Rule::Secret).unwrap(),
            keys[1]
        );

        dir.clone().delete().unwrap();
        assert!(!dir.path().exists());
        assert!(dir.delete().is_err());
    }

    /// Whoever names a directory can have other things in it.
    #[test]
    fn nothing_else_is_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let users = UserCa::open(&tmp.path().join("users"), SystemTime::now()).unwrap();
        let path = tmp.path().join("logins");
        let dir = LoginDir::at(path.clone());
        let key = NewKey::new().unwrap();
        let certificate = certificate(&users, &key);
        dir.store(key, &certificate, "the CA", String::new())
            .unwrap();
        std::fs::write(path.join("notes"), "something").unwrap();
        dir.clone().delete().unwrap();
        let left = std::fs::read_dir(&path).unwrap().map(|e| e.unwrap());
        let left: Vec<_> = left.map(|e| e.file_name()).collect();
        assert_eq!(left, ["notes"]);
    }

    #[test]
    fn each_leader_has_a_directory_of_its_own() {
        assert_eq!(
            LoginDir::name("Leader.Example", 8080),
            "leader.example_8080"
        );
        assert_eq!(LoginDir::name("fe80::1", 1), "fe80--1_1");
        assert_eq!(LoginDir::place(None), None);
        assert_eq!(LoginDir::place(Some("".into())), None);
        let place = LoginDir::place(Some("/home/ann".into())).unwrap();
        assert_eq!(place, Path::new("/home/ann/.config/netanvil-logins"));
        assert!(LoginDir::all_in(&place).unwrap().is_empty());
    }
}
