//! Keys that a plugin must not find on the machine where it runs.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use netanvil_serve::Kind;

use crate::dir::are_for_this_machine;
use crate::files::{self, if_open};
use crate::{Ca, Dir, Error, Files, LoginDir, Places, UserCa};

impl Files {
    /// The most files and directories that a search for other keys looks at. The
    /// documentation gives this, and is tested with it.
    pub const MAX_SEARCHED: usize = 1000;
}

/// Where a machine can have keys besides those that a service of it has been told.
#[derive(Debug, Clone, Default)]
pub(crate) struct Elsewhere {
    /// Directories with certificates.
    pub dirs: Vec<Dir>,
    /// The CA for the users of a leader daemon.
    pub users: Option<PathBuf>,
}

impl Elsewhere {
    /// The usual places, whichever of them is used.
    pub fn usual() -> Self {
        let logins = LoginDir::usual_place().map(Dir::at);
        Self {
            dirs: Places::usual().into_iter().chain(logins).collect(),
            users: Some(PathBuf::from(Places::OF_THE_DAEMON).join(UserCa::DIR)),
        }
    }

    /// A private key that this process can read, except that of an agent. It is searched for
    /// in the directories of the agent's own files, in these others, and in all below them.
    ///
    /// Those from a try-out do not count, as they are of no use for other machines. This goes
    /// by what the CAs beside a key can sign.
    pub fn key_to_other_machines(&self, own: &Files) -> Result<Option<PathBuf>, Error> {
        let dirs = [&own.trusted, &own.certificate, &own.key];
        let mut dirs: Vec<_> = dirs.map(|path| Dir::at(files::above(path).into())).into();
        dirs.extend_from_slice(&self.dirs);
        // Under these names, one is found even if the directory does not say what is in it.
        for dir in &dirs {
            let kinds = Kind::ALL.iter().filter(|kind| **kind != Kind::Agent);
            let [ca, key_of_ca] = Ca::files(&dir.of_ca());
            for (cas, keys) in [
                (
                    dir.trusted(),
                    kinds.flat_map(|kind| dir.keys(*kind)).collect(),
                ),
                (ca, vec![key_of_ca]),
            ] {
                if are_for_this_machine(&cas) {
                    continue;
                }
                for key in keys {
                    if files::is_open_to_us(&key)? {
                        return Ok(Some(key));
                    }
                }
            }
        }
        if let Some(key) = self.key_for_users(own, &dirs)? {
            return Ok(Some(key));
        }
        let mut search = Search {
            own: fs::canonicalize(&own.key).ok(),
            seen: BTreeSet::new(),
            left: Files::MAX_SEARCHED,
        };
        for dir in &dirs {
            if let Some(key) = search.key_below(dir.path())? {
                return Ok(Some(key));
            }
        }
        Ok(None)
    }

    /// Whoever can sign for the users of a leader can be an operator there, and have plugins
    /// run on all its agents.
    fn key_for_users(&self, own: &Files, dirs: &[Dir]) -> Result<Option<PathBuf>, Error> {
        let Some(users) = &self.users else {
            return Ok(None);
        };
        let [_, key] = Ca::files(users);
        // The CA does not say to which cluster its leader belongs. That is one of those on
        // this machine.
        let mut cas = vec![own.trusted.clone()];
        cas.extend(dirs.iter().map(Dir::trusted));
        let mut is_for_others = false;
        for ca in &cas {
            is_for_others |= files::exists(ca)? && !are_for_this_machine(ca);
        }
        Ok((is_for_others && files::is_open_to_us(&key)?).then_some(key))
    }
}

fn too_many(top: &Path) -> Error {
    // It can be the current one.
    let top = fs::canonicalize(top).unwrap_or_else(|_| top.into());
    let error = format!(
        "there are more than {} files in this directory and in those below it. The files of an \
         agent need one of their own",
        Files::MAX_SEARCHED
    );
    let about = Error::file(&top);
    about(error)
}

struct Search {
    /// The key of the agent, whatever its name is.
    own: Option<PathBuf>,
    /// Directories, without links: there can be several ways to one, or a way without an end.
    seen: BTreeSet<PathBuf>,
    left: usize,
}

impl Search {
    fn key_below(&mut self, top: &Path) -> Result<Option<PathBuf>, Error> {
        let mut dirs = vec![top.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            let Some(place) = if_open(fs::canonicalize(&dir), &dir)? else {
                continue;
            };
            let Some(entries) = if_open(fs::read_dir(&dir), &dir)? else {
                continue;
            };
            if !self.seen.insert(place) {
                continue;
            }
            let is_try_out = are_for_this_machine(&Dir::at(dir.clone()).trusted());
            for entry in entries {
                let path = entry.map_err(Error::io(&dir))?.path();
                self.left = self.left.checked_sub(1).ok_or_else(|| too_many(top))?;
                let Some(metadata) = if_open(fs::metadata(&path), &path)? else {
                    continue;
                };
                if metadata.is_dir() {
                    dirs.push(path);
                } else if metadata.is_file()
                    && !is_try_out
                    && !self.is_of_an_agent(&path)
                    && files::has_key(&path)?
                {
                    return Ok(Some(path));
                }
            }
        }
        Ok(None)
    }

    /// Whether it is that of this agent, or of another one on this machine.
    fn is_of_an_agent(&self, path: &Path) -> bool {
        let names = Dir::at(files::above(path).into()).keys(Kind::Agent);
        names.iter().any(|name| name == path)
            || self.own.is_some() && fs::canonicalize(path).ok() == self.own
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::time::SystemTime;

    use netanvil_serve::Mark;

    use super::*;
    use crate::{Id, Login, NewKey, Request, Scope};

    const KEY: &str = "-----BEGIN PRIVATE KEY-----\nnot really one\n";

    fn dir(path: PathBuf, scope: Scope, kinds: &[Kind]) -> Dir {
        let now = SystemTime::now();
        let dir = Dir::at(path);
        dir.init(&Ca::new(scope, now).unwrap(), kinds, now).unwrap();
        dir
    }

    /// The directory of an agent, whose CA is on another machine.
    fn of_an_agent(tmp: &tempfile::TempDir) -> Dir {
        let dir = dir(tmp.path().join("agent"), Scope::Cluster, &[Kind::Agent]);
        fs::remove_dir_all(dir.of_ca()).unwrap();
        assert_eq!(found(&dir, &[]), None);
        dir
    }

    /// What an agent with the files in the first directory finds.
    fn found(own: &Dir, others: &[&Dir]) -> Option<PathBuf> {
        elsewhere(others)
            .key_to_other_machines(&own.files(Kind::Agent))
            .unwrap()
    }

    fn elsewhere(dirs: &[&Dir]) -> Elsewhere {
        Elsewhere {
            dirs: dirs.iter().copied().cloned().collect(),
            users: None,
        }
    }

    /// Whether it can be read decides, not what is in it. So this also works where nobody
    /// can see which files there are.
    #[test]
    fn a_key_to_other_machines_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let own = of_an_agent(&tmp);
        let other = Dir::at(tmp.path().join("other"));
        fs::create_dir_all(other.of_ca()).unwrap();
        let mut keys = vec![other.of_ca().join("ca.key")];
        for kind in Kind::ALL {
            keys.extend(other.keys(*kind));
        }
        for path in other.keys(Kind::Agent) {
            fs::write(&path, KEY).unwrap();
            keys.retain(|key| *key != path);
        }
        assert_eq!(keys.len(), 1 + 3 * (Kind::ALL.len() - 1));
        assert_eq!(found(&own, &[&other]), None);
        for path in &keys {
            fs::write(path, "").unwrap();
            assert_eq!(found(&own, &[&other]).as_ref(), Some(path));
            assert_eq!(found(&other, &[]).as_ref(), Some(path));
            assert_eq!(found(&own, &[]), None);
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn a_key_is_found_whatever_its_name_is() {
        let tmp = tempfile::tempdir().unwrap();
        let own = of_an_agent(&tmp);
        let encrypted = KEY.replace("PRIVATE", "ENCRYPTED PRIVATE");
        let of_a_person = KEY.replace("PRIVATE", "OPENSSH PRIVATE");
        let last = format!("{}{KEY}", "-----BEGIN CERTIFICATE-----\n".repeat(100));
        let large = format!("{KEY}{}", "x".repeat(2 << 20));
        for (name, content) in [
            ("leader1.key", KEY),
            ("leader.new.key.old", KEY),
            ("agent2.key", KEY),
            ("leader.pem", &last),
            ("large", &large),
            ("id", &of_a_person),
            ("deep/in/it/operator.key", &encrypted),
            (".netanvil-new-abc/ca/ca.key", KEY),
            ("ca/ca.key.old", KEY),
            ("operator.p12", "?"),
            ("OPERATOR.PFX", ""),
        ] {
            let path = own.path().join(name);
            fs::create_dir_all(files::above(&path)).unwrap();
            fs::write(&path, content).unwrap();
            assert_eq!(found(&own, &[]).as_ref(), Some(&path));
            fs::write(&path, "nothing").unwrap();
            if !name.to_lowercase().contains("operator.p") {
                assert_eq!(found(&own, &[]), None);
            }
            fs::remove_file(&path).unwrap();
        }

        // Links lead to it as well.
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("key"), KEY).unwrap();
        let link = own.path().join("link");
        symlink(elsewhere.join("key"), &link).unwrap();
        assert_eq!(found(&own, &[]).as_ref(), Some(&link));
        fs::remove_file(&link).unwrap();
        symlink(&elsewhere, &link).unwrap();
        assert_eq!(found(&own, &[]), Some(link.join("key")));
    }

    /// Like the files that Kubernetes puts into a container.
    #[test]
    fn the_key_of_an_agent_is_no_other_key() {
        let tmp = tempfile::tempdir().unwrap();
        let own = of_an_agent(&tmp);
        let mount = tmp.path().join("mount");
        let version = mount.join("..2027_01_01");
        fs::create_dir_all(&version).unwrap();
        symlink("..2027_01_01", mount.join("..data")).unwrap();
        for (from, name) in [
            (own.trusted(), "ca.crt"),
            (own.certificate(Kind::Agent), "tls.crt"),
            (own.key(Kind::Agent), "tls.key"),
        ] {
            fs::copy(from, version.join(name)).unwrap();
            symlink(Path::new("..data").join(name), mount.join(name)).unwrap();
        }
        let files = Files {
            trusted: mount.join("ca.crt"),
            certificate: mount.join("tls.crt"),
            key: mount.join("tls.key"),
        };
        let found = |files: &Files| elsewhere(&[]).key_to_other_machines(files).unwrap();
        assert_eq!(found(&files), None);
        fs::write(version.join("agent.key"), KEY).unwrap();
        assert_eq!(found(&files), None);
        // For an agent with other files, it is that of somebody else.
        let another = Files {
            key: mount.join("agent.key"),
            ..files
        };
        let name = |path: PathBuf| path.file_name().unwrap().to_owned();
        assert_eq!(found(&another).map(name).unwrap(), "tls.key");
    }

    /// Only as long as nobody trusts another CA as well.
    #[test]
    fn keys_of_a_try_out_are_of_no_use_elsewhere() {
        let tmp = tempfile::tempdir().unwrap();
        let try_out = dir(tmp.path().join("try"), Scope::ThisMachine, Kind::ALL);
        let own = of_an_agent(&tmp);
        assert_eq!(found(&try_out, &[]), None);
        assert_eq!(found(&own, &[&try_out]), None);

        // What is below it can be for something else.
        let below = try_out.path().join("below");
        fs::create_dir(&below).unwrap();
        fs::write(below.join("a.pem"), KEY).unwrap();
        assert_eq!(found(&try_out, &[]), Some(below.join("a.pem")));
        fs::remove_dir_all(&below).unwrap();

        let trusted = fs::read(try_out.trusted()).unwrap();
        let both = [trusted.clone(), fs::read(own.trusted()).unwrap()].concat();
        fs::write(try_out.trusted(), both).unwrap();
        assert!(found(&try_out, &[]).is_some());
        // Then nobody knows which CA it is.
        fs::remove_file(try_out.trusted()).unwrap();
        assert!(found(&try_out, &[]).is_some());
        fs::write(try_out.trusted(), trusted).unwrap();
        assert_eq!(found(&try_out, &[]), None);
        fs::remove_file(try_out.of_ca().join("ca.crt")).unwrap();
        assert_eq!(found(&try_out, &[]), Some(try_out.of_ca().join("ca.key")));
    }

    /// Such as a home directory, or one that leads to itself.
    #[test]
    fn a_search_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let own = of_an_agent(&tmp);
        symlink(own.path(), own.path().join("itself")).unwrap();
        // Nothing ever comes from it.
        let pipe = own.path().join("pipe");
        let name = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        // SAFETY: the path is a string that lives until then.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let _open = fs::File::options()
            .read(true)
            .write(true)
            .open(pipe)
            .unwrap();
        assert_eq!(found(&own, &[]), None);

        let more = tmp.path().join("more");
        fs::create_dir(&more).unwrap();
        let there = fs::read_dir(own.path()).unwrap().count();
        for i in there..Files::MAX_SEARCHED {
            fs::write(more.join(i.to_string()), "").unwrap();
        }
        let more = Dir::at(more);
        assert_eq!(found(&own, &[&more]), None);
        // The same directory again takes nothing from the limit.
        assert_eq!(found(&own, &[&more, &more]), None);
        fs::write(more.path().join("last"), "").unwrap();
        let error = elsewhere(&[&more]).key_to_other_machines(&own.files(Kind::Agent));
        let error = error.unwrap_err().to_string();
        assert!(error.contains(more.path().to_str().unwrap()), "{error}");
        assert!(error.contains("more than 1000 files"), "{error}");
        // What is found before counts for more.
        fs::write(more.key(Kind::Leader), "").unwrap();
        assert_eq!(found(&own, &[&more]), Some(more.key(Kind::Leader)));
    }

    /// Somebody who has logged in as one of this kind at a leader with this CA.
    fn login(place: &Dir, users: &UserCa, kind: Kind, ca: &Dir) -> LoginDir {
        let key = NewKey::new().unwrap();
        let request = Request::from_pem(key.request().unwrap().as_bytes()).unwrap();
        let login = Login {
            user: Id::new().unwrap(),
            proof: request.key.fingerprint(),
        };
        let name = kind.to_string().parse().unwrap();
        let mark = Mark { kind, name };
        let certificate = users.sign(mark, login, &request.key, None, SystemTime::now());
        let certificate = certificate.unwrap().record(|_| Ok::<_, ()>(())).unwrap();
        let dir = LoginDir::at(place.path().join(kind.to_string()));
        let ca = fs::read_to_string(ca.trusted()).unwrap();
        dir.store(key, &certificate, &ca, String::new()).unwrap();
        dir
    }

    #[test]
    fn a_login_can_be_a_key_to_other_machines() {
        let tmp = tempfile::tempdir().unwrap();
        let users = UserCa::open(&tmp.path().join("users"), SystemTime::now()).unwrap();
        let own = of_an_agent(&tmp);
        let try_out = dir(tmp.path().join("try"), Scope::ThisMachine, Kind::ALL);
        let place = Dir::at(tmp.path().join("logins"));
        let kinds = Kind::ALL.iter().copied();
        for kind in kinds.filter(|kind| crate::Lifetime::by_login(*kind).is_some()) {
            // Nobody has logged in yet.
            assert_eq!(found(&own, &[&place]), None);
            let of_try_out = login(&place, &users, kind, &try_out);
            assert_eq!(found(&own, &[&place]), None);
            of_try_out.delete().unwrap();
            let of_cluster = login(&place, &users, kind, &own);
            assert_eq!(found(&own, &[&place]), Some(of_cluster.files().key));
            of_cluster.delete().unwrap();
        }
    }

    /// Whatever an agent was told to use itself.
    #[test]
    fn the_usual_places_can_have_other_keys() {
        let Elsewhere { dirs, users } = Elsewhere::usual();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let of_home = home.iter().flat_map(|home| {
            let names = [".config/netanvil", ".config/netanvil-logins"];
            names.map(|name| home.join(name))
        });
        for expected in of_home.chain(["/etc/netanvil".into()]) {
            assert!(dirs.contains(&Dir::at(expected.clone())), "{expected:?}");
        }
        let expected = "/opt/netanvil-rs/results/user-ca";
        assert_eq!(users, Some(expected.into()));
    }

    #[test]
    fn whoever_signs_for_users_has_a_key_to_other_machines() {
        let tmp = tempfile::tempdir().unwrap();
        let users = tmp.path().join("users");
        UserCa::open(&users, SystemTime::now()).unwrap();
        let cluster = of_an_agent(&tmp);
        let try_out = dir(tmp.path().join("try"), Scope::ThisMachine, Kind::ALL);
        let missing = Dir::at(tmp.path().join("missing"));
        let key = Some(users.join("ca.key"));
        for (own, other, expected) in [
            (&try_out, &missing, &None),
            (&cluster, &missing, &key),
            // Its leader can belong to either of them.
            (&try_out, &cluster, &key),
        ] {
            let elsewhere = Elsewhere {
                users: Some(users.clone()),
                ..elsewhere(&[other])
            };
            let found = elsewhere.key_to_other_machines(&own.files(Kind::Agent));
            assert_eq!(found.unwrap(), *expected);
        }
    }
}
