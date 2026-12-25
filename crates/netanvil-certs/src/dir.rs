//! Where the certificates of a machine are.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use netanvil_serve::{Kind, Mark, Serial, Usage};

use crate::ca::is_same_ca;
use crate::certificate::{Details, Draft};
use crate::files::{self, Rule, Step};
use crate::keys::{one, PrivateKey};
use crate::tls::{
    certificates, is_of_another_ca, parse, without_mark, Trust, TrustedCa, LISTS, LOCK,
};
use crate::{Address, Ca, Error, Files, List, Number, Revoked};

/// Where the directory can be. The first one that exists is used, never several
/// of them together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Places(Vec<PathBuf>);

impl Places {
    /// The variable that names the directory if no option does.
    pub const VARIABLE: &str = "NETANVIL_CERTS";

    /// The usual directory of a user, below the home directory.
    pub const OF_THE_USER: &str = ".config/netanvil";

    /// The usual directory for services.
    pub const OF_THE_MACHINE: &str = "/etc/netanvil";

    /// The directory of an option, or of the variable, or else the usual ones.
    pub fn new(named: Option<PathBuf>) -> Result<Self, Error> {
        Self::from(
            named,
            std::env::var_os(Self::VARIABLE),
            std::env::var_os("HOME"),
        )
    }

    fn from(
        named: Option<PathBuf>,
        variable: Option<OsString>,
        home: Option<OsString>,
    ) -> Result<Self, Error> {
        if let Some(dir) = named.or_else(|| variable.map(PathBuf::from)) {
            return match dir.as_os_str().is_empty() {
                // It was meant to be something.
                true => Err(Error::Refused(format!(
                    "the directory for certificates (--certs or {}) has no name",
                    Self::VARIABLE
                ))),
                false => Ok(Self(vec![dir])),
            };
        }
        Ok(Self(Self::usual_ones(home)))
    }

    /// All places where certificates of this machine can be, whichever of them is used.
    pub(crate) fn usual() -> Vec<Dir> {
        Self::all_usual_ones(std::env::var_os(Self::VARIABLE), std::env::var_os("HOME"))
    }

    fn all_usual_ones(variable: Option<OsString>, home: Option<OsString>) -> Vec<Dir> {
        let named = variable.filter(|dir| !dir.is_empty());
        let mut all = Self::usual_ones(home);
        all.extend(named.map(PathBuf::from));
        all.into_iter().map(Dir).collect()
    }

    fn usual_ones(home: Option<OsString>) -> Vec<PathBuf> {
        let home = home.filter(|home| !home.is_empty());
        let user = home.map(|home| Path::new(&home).join(Self::OF_THE_USER));
        let places = user.into_iter().chain([Self::OF_THE_MACHINE.into()]);
        places.collect()
    }

    /// The directory with the certificates, or `None` if none of them exists.
    pub fn existing(&self) -> Result<Option<Dir>, Error> {
        for path in &self.0 {
            // One that cannot be read, or a link that leads nowhere, is not the
            // same as none.
            if files::exists(path)? {
                return Ok(Some(Dir(path.clone())));
            }
        }
        Ok(None)
    }

    /// The directory for new certificates, which may not exist yet.
    pub fn for_new_files(&self) -> Result<Dir, Error> {
        let existing = self.existing()?;
        Ok(existing.unwrap_or_else(|| Dir(self.0[0].clone())))
    }

    /// The directory with a CA.
    pub fn with_ca(&self) -> Result<Dir, Error> {
        match self.existing()? {
            Some(dir) if files::exists(&dir.of_ca())? => Ok(dir),
            Some(dir) => Err(no_ca(dir.path().display())),
            None => Err(no_ca(self)),
        }
    }
}

fn no_ca(place: impl std::fmt::Display) -> Error {
    Error::Refused(format!(
        "there is no CA in {place}. Use --certs if it is in another directory. To make one: \
         netanvil-cli certs init"
    ))
}

impl std::fmt::Display for Places {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let places: Vec<_> = self.0.iter().map(|p| p.display().to_string()).collect();
        f.write_str(&places.join(" or "))
    }
}

/// The directory with a copy of each certificate that a CA has signed.
const ISSUED: &str = "issued";

/// The directory with the certificates of a machine. If the CA is there as well,
/// it is in the directory `ca` below it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dir(PathBuf);

impl Dir {
    /// The directory with this path, whether it exists or not.
    pub(crate) fn at(path: PathBuf) -> Self {
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The CAs that this machine trusts.
    pub fn trusted(&self) -> PathBuf {
        self.0.join("ca.crt")
    }

    /// The lists of the certificates that they have revoked.
    pub fn revoked(&self) -> PathBuf {
        self.0.join(LISTS)
    }

    pub fn certificate(&self, kind: Kind) -> PathBuf {
        self.0.join(format!("{kind}.crt"))
    }

    pub fn key(&self, kind: Kind) -> PathBuf {
        self.0.join(format!("{kind}.key"))
    }

    /// Who this machine is: what is said by the certificate of each key in this
    /// directory. One that is missing or cannot be read is an error, and so is one that
    /// does not say whose it is.
    pub fn own(&self) -> Result<Vec<Result<Details, Error>>, Error> {
        files::check_dir(&self.0)?;
        let mut own = Vec::new();
        for kind in Kind::ALL {
            let certificate = self.certificate(*kind);
            let mut waiting = vec![self.next_key(*kind)];
            match files::exists(&certificate)? {
                true => own.push(self.read_own(&certificate, *kind)),
                false => waiting.insert(0, self.key(*kind)),
            }
            for key in waiting {
                if files::exists(&key)? {
                    let missing = "there is no certificate for it yet";
                    own.push(Err(Error::file(&key)(missing.into())));
                }
            }
        }
        Ok(own)
    }

    fn read_own(&self, path: &Path, kind: Kind) -> Result<Details, Error> {
        let pem = files::read(path, Rule::Trusted)?;
        let details = certificates(&pem).and_then(|chain| match Mark::read(&chain[0])? {
            None => Err(without_mark(&chain[0], kind, Some(&self.0))),
            Some(_) => Details::read(&chain[0]),
        });
        details.map_err(Error::file(path))
    }

    /// The certificates of this machine that none of the CAs has signed which it
    /// trusts. Whoever trusts the same ones does not accept them.
    pub fn of_another_ca(&self) -> Result<Vec<Kind>, Error> {
        match self.trust()? {
            Some(trust) => self.not_signed_by(&trust, None),
            None => Ok(Vec::new()),
        }
    }

    /// The same for these CAs, and without the certificate of one kind.
    pub(crate) fn not_signed_by(
        &self,
        trust: &Trust,
        without: Option<Kind>,
    ) -> Result<Vec<Kind>, Error> {
        let mut found = Vec::new();
        for kind in Kind::ALL.iter().filter(|kind| Some(**kind) != without) {
            let path = self.certificate(*kind);
            if !files::exists(&path)? {
                continue;
            }
            // One that cannot be read is of no use either, but for another reason.
            let chain = files::read(&path, Rule::Trusted).map(|pem| certificates(&pem));
            if matches!(chain, Ok(Ok(chain)) if is_of_another_ca(trust, &chain, *kind)) {
                found.push(*kind);
            }
        }
        Ok(found)
    }

    /// The CAs that this machine trusts, each with its newest list.
    pub fn trusted_cas(&self) -> Result<Vec<TrustedCa>, Error> {
        Ok(self.trust()?.map_or_else(Vec::new, |trust| trust.cas))
    }

    /// Whom this machine trusts, if there is something that says so.
    pub(crate) fn trust(&self) -> Result<Option<Trust>, Error> {
        if !files::exists(&self.0)? {
            return Ok(None);
        }
        files::check_dir(&self.0)?;
        if !files::exists(&self.trusted())? {
            return Ok(None);
        }
        // This is the same for all kinds.
        let files = self.files(Kind::Agent);
        files.trust(&files.read_trust()?).map(Some)
    }

    /// What a server or client of this kind needs for its connections.
    pub fn files(&self, kind: Kind) -> Files {
        Files {
            trusted: self.trusted(),
            certificate: self.certificate(kind),
            key: self.key(kind),
        }
    }

    pub fn request(&self, kind: Kind) -> PathBuf {
        self.0.join(format!("{kind}.csr"))
    }

    /// The key for the next certificate of this kind, until that is there.
    pub fn next_key(&self, kind: Kind) -> PathBuf {
        self.0.join(format!("{kind}.new.key"))
    }

    pub fn next_request(&self, kind: Kind) -> PathBuf {
        self.0.join(format!("{kind}.new.csr"))
    }

    /// Where the next certificate is if its request was signed on this machine.
    pub fn next_certificate(&self, kind: Kind) -> PathBuf {
        self.0.join(format!("{kind}.new.crt"))
    }

    /// The last key of this kind. Until its certificate ends, it is as good as the
    /// present one.
    pub fn old_key(&self, kind: Kind) -> PathBuf {
        files::old(&self.key(kind))
    }

    /// A key in this directory that this process can read, although it is worth more than
    /// anything that an agent needs: with that of a leader or of the CA, somebody controls
    /// every agent, and an operator can have plugins run on all of them.
    ///
    /// Those from a try-out do not count, as they are of no use for other machines. This
    /// goes by what the CAs can sign.
    pub(crate) fn key_to_other_machines(&self) -> Result<Option<PathBuf>, Error> {
        let names = [Self::key, Self::next_key, Self::old_key];
        let keys = [Kind::Leader, Kind::Operator].map(|kind| names.map(|name| name(self, kind)));
        let [ca, key_of_ca] = Ca::files(&self.of_ca());
        for (cas, keys) in [(self.trusted(), keys.concat()), (ca, vec![key_of_ca])] {
            if are_for_this_machine(&cas) {
                continue;
            }
            for key in keys {
                if files::is_open_to_us(&key)? {
                    return Ok(Some(key));
                }
            }
        }
        Ok(None)
    }

    /// The directory of the CA, which is on one machine only.
    pub fn of_ca(&self) -> PathBuf {
        self.0.join("ca")
    }

    /// Read the CA of this directory.
    pub fn ca(&self) -> Result<Ca, Error> {
        files::check_dir(&self.0)?;
        Ca::read(&self.of_ca())
    }

    /// Put a CA into this directory, together with certificates of these kinds
    /// for this machine. Either all of it is there afterwards, or nothing has
    /// changed.
    pub fn init(&self, ca: &Ca, kinds: &[Kind], now: SystemTime) -> Result<(), Error> {
        ca.try_out(now)?;
        let place = match files::exists(&self.0)? {
            true => {
                files::check_dir(&self.0)?;
                for path in self.names(kinds) {
                    if files::exists(&path)? {
                        return Err(Error::Exists(path));
                    }
                }
                self.path()
            }
            false => {
                files::create_dir_all(files::above(&self.0))?;
                files::above(&self.0)
            }
        };
        let unfinished = files::unfinished_dir(place)?;
        let new = Self(unfinished.path().into());
        new.fill(ca, kinds, now)?;

        // The directory with all that is in it, or one by one if it is there.
        // Both fail if somebody else was faster.
        match place == self.path() {
            false => files::publish(new.path(), self.path()),
            true => files::publish_all(&new.names(kinds), &self.names(kinds)),
        }
    }

    /// What `init` creates, always in the same order. So only one of two at the
    /// same time gets further than the first.
    fn names(&self, kinds: &[Kind]) -> Vec<PathBuf> {
        let own = kinds
            .iter()
            .flat_map(|kind| [self.key(*kind), self.certificate(*kind)]);
        let mut names = vec![self.of_ca(), self.trusted(), self.revoked()];
        names.extend(own);
        names
    }

    fn fill(&self, ca: &Ca, kinds: &[Kind], now: SystemTime) -> Result<(), Error> {
        files::create_dir(&self.of_ca())?;
        files::create_dir(&self.issued_dir())?;
        ca.write(&self.of_ca())?;
        files::create(&self.trusted(), ca.certificate_pem())?;
        self.write_list(ca, &ca.list(&Number::from(1), &[], now)?)?;
        for kind in kinds {
            let mark = Mark {
                kind: *kind,
                name: "localhost".parse()?,
            };
            let addresses = match kind.usage() {
                Usage::Server => Address::this_machine(),
                Usage::Client => Vec::new(),
            };
            let key = PrivateKey::new()?;
            let certificate = ca.sign(mark, &addresses, &key.public()?, None, now)?;
            files::create(&self.key(*kind), key.pem())?;
            self.keep_copy(&certificate)?;
            files::create(&self.certificate(*kind), &certificate.pem)?;
        }
        Ok(())
    }

    /// Replace the CA in this directory by the same one with another life, and tell this
    /// machine.
    pub fn renew_ca(&self, ca: &Ca) -> Result<(), Error> {
        let _lock = self.lock()?;
        let pem = ca.certificate_pem();
        let mut trusted = String::new();
        for old in self.trusted_cas()? {
            let is_same = is_same_ca(&old.der, ca.certificate());
            if !is_same.map_err(Error::file(&self.trusted()))? {
                trusted += &old.pem();
            }
        }
        trusted += &pem;
        let [certificate, _] = Ca::files(&self.of_ca());
        files::change(&[
            Step::Public(certificate, pem.into_bytes()),
            Step::Public(self.trusted(), trusted.into_bytes()),
        ])
    }

    /// Give a certificate of the CA in this directory to its owner. The list of revoked
    /// ones gets a new date. So whoever brings a new certificate to its owner can bring
    /// along a list that is as new.
    pub fn issue(
        &self,
        ca: &Ca,
        certificate: Draft,
        to: &Path,
        now: SystemTime,
    ) -> Result<(), Error> {
        let _lock = self.lock()?;
        self.give_out(ca, certificate, to, now)
    }

    /// The same while the directory is locked.
    pub(crate) fn give_out(
        &self,
        ca: &Ca,
        certificate: Draft,
        to: &Path,
        now: SystemTime,
    ) -> Result<(), Error> {
        if files::exists(to)? {
            return Err(Error::Exists(to.into()));
        }
        let list = self.list()?;
        let list = ca.list(&list.number().next(), list.revoked(), now)?;
        self.keep_copy(&certificate)?;
        self.write_list(ca, &list)?;
        files::create(to, &certificate.pem)
    }

    /// The CA has a copy of all that it signs, before the owner has it: what is not
    /// recorded could not be revoked.
    fn keep_copy(&self, certificate: &Draft) -> Result<(), Error> {
        let copies = self.issued_dir();
        files::check_dir(&copies)?;
        let copy = format!("{}.crt", certificate.details().serial);
        files::create(&copies.join(copy), &certificate.pem)
    }

    /// Revoke the certificates with these numbers. Returns the new list. All others have
    /// to get it.
    pub fn revoke(&self, ca: &Ca, serials: &[Serial], now: SystemTime) -> Result<List, Error> {
        let _lock = self.lock()?;
        let old = self.list()?;
        let mut revoked = old.revoked().to_vec();
        for serial in serials {
            if !revoked.iter().any(|one| one.serial == *serial) {
                let serial = serial.clone();
                revoked.push(Revoked { serial, since: now });
            }
        }
        let new = ca.list(&old.number().next(), &revoked, now)?;
        self.write_list(ca, &new)?;
        Ok(new)
    }

    /// What the CA in this directory has revoked so far.
    pub fn list(&self) -> Result<List, Error> {
        let dir = self.of_ca();
        files::check_dir(&dir)?;
        let [certificate, _] = Ca::files(&dir);
        let ca = files::read(&certificate, Rule::Trusted)?;
        let ca = one(&ca, "certificate").and_then(TrustedCa::read);
        let mut ca = ca.map_err(Error::file(&certificate))?;
        let path = self.list_of_ca();
        let missing = "without it, nobody knows what this CA has revoked. Put the newest crl.pem \
                       of an agent or a leader there, or that of a backup";
        if !files::exists(&path)? {
            return Err(Error::file(&path)(format!(
                "this is missing, and {missing}"
            )));
        }
        let lists = List::all(&files::read(&path, Rule::Trusted)?).map_err(Error::file(&path))?;
        for list in &lists {
            ca.take(list).map_err(Error::file(&path))?;
        }
        let of_another = || Error::file(&path)(format!("this is of another CA, and {missing}"));
        ca.list.ok_or_else(of_another)
    }

    /// Write a new list of the CA in this directory, for the CA and for this machine.
    fn write_list(&self, ca: &Ca, list: &List) -> Result<(), Error> {
        let of_machine = self.revoked();
        let mut all = vec![list.clone()];
        if files::exists(&of_machine)? {
            // This machine can trust other CAs as well.
            let ca = parse(ca.certificate())?;
            let present = List::all(&files::read(&of_machine, Rule::Trusted)?);
            for other in present.map_err(Error::file(&of_machine))? {
                if !other.is_signed_by(&ca).map_err(Error::file(&of_machine))? {
                    all.push(other);
                }
            }
        }
        files::change(&[
            Step::Public(self.list_of_ca(), list.pem().into_bytes()),
            Step::Public(of_machine, List::to_pem(&all).into_bytes()),
        ])
    }

    fn list_of_ca(&self) -> PathBuf {
        self.of_ca().join(LISTS)
    }

    /// Nobody else changes anything in this directory until the result is dropped.
    pub(crate) fn lock(&self) -> Result<std::fs::File, Error> {
        files::lock(&self.0.join(LOCK))
    }

    /// The certificates that the CA in this directory has signed, the oldest
    /// first. Those of the same second are sorted by kind and name.
    pub fn issued(&self) -> Result<Vec<Details>, Error> {
        let dir = self.issued_dir();
        for dir in [&self.0, &self.of_ca(), &dir] {
            files::check_dir(dir)?;
        }
        let entries = std::fs::read_dir(&dir).map_err(Error::io(&dir))?;
        let mut issued = Vec::new();
        for entry in entries {
            let path = entry.map_err(Error::io(&dir))?.path();
            // Others were not finished.
            if path.extension().is_some_and(|extension| extension == "crt") {
                let pem = files::read(&path, Rule::Trusted)?;
                issued.push(Details::from_pem(&pem).map_err(Error::file(&path))?);
            }
        }
        issued.sort_by_cached_key(|details| {
            let (mark, serial) = (details.mark.to_string(), details.serial.to_string());
            (details.from, mark, serial)
        });
        Ok(issued)
    }

    fn issued_dir(&self) -> PathBuf {
        self.of_ca().join(ISSUED)
    }
}

/// Whether the CAs in a file can only vouch for servers on this machine. If the file
/// cannot be read, nobody says so.
fn are_for_this_machine(cas: &Path) -> bool {
    let Ok(Ok(cas)) = files::read(cas, Rule::Trusted).map(|pem| certificates(&pem)) else {
        return false;
    };
    let is_for_this_machine = |ca| TrustedCa::read(ca).is_ok_and(|ca| ca.is_for_this_machine());
    cas.into_iter().all(is_for_this_machine)
}

impl Ca {
    /// Read the CA in a directory that is not one of ours, to go on with it:
    /// `ca.crt` and `ca.key`.
    pub fn take_over(dir: &Path) -> Result<Self, Error> {
        // Its new list would be empty, and nobody would notice what is missing.
        for record in [LISTS, ISSUED].map(|name| dir.join(name)) {
            if files::exists(&record)? {
                return Err(Error::file(&record)(
                    "this shows what the CA has signed or revoked, and would be missing in the \
                     new directory. If 'netanvil-cli certs init' has made the CA, copy the whole \
                     directory that has ca/ in it instead, and name the copy with --certs. \
                     Otherwise make a new CA: netanvil-cli certs init --cluster"
                        .into(),
                ));
            }
        }
        Self::read(dir)
    }

    fn read(dir: &Path) -> Result<Self, Error> {
        let ca = Self::read_any(dir)?;
        match ca.is_for_users() {
            // Its key is on a machine that many can reach.
            true => Err(Error::file(dir)(
                "this CA is only for the users of a leader, and must not be that of a cluster"
                    .into(),
            )),
            false => Ok(ca),
        }
    }

    pub(crate) fn read_any(dir: &Path) -> Result<Self, Error> {
        files::check_dir(dir)?;
        let [certificate, key] = Self::files(dir);
        let secret = files::read(&key, Rule::Secret)?;
        let public = files::read(&certificate, Rule::Trusted)?;
        Self::from_pem(&public, &secret).map_err(Error::file(dir))
    }

    /// Write what `read` reads.
    pub(crate) fn write(&self, dir: &Path) -> Result<(), Error> {
        let [certificate, key] = Self::files(dir);
        files::create(&key, self.key_pem())?;
        files::create(&certificate, self.certificate_pem())
    }

    fn files(dir: &Path) -> [PathBuf; 2] {
        ["ca.crt", "ca.key"].map(|name| dir.join(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Scope;

    fn places(named: Option<&str>, variable: Option<&str>, home: Option<&str>) -> Vec<PathBuf> {
        let os = |text: Option<&str>| text.map(OsString::from);
        Places::from(named.map(PathBuf::from), os(variable), os(home))
            .unwrap()
            .0
    }

    #[test]
    fn one_directory_is_named_or_there_are_two_usual_ones() {
        let paths = |all: &[&str]| all.iter().map(PathBuf::from).collect::<Vec<_>>();
        let home = Some("/home/ann");
        assert_eq!(places(Some("a"), Some("b"), home), paths(&["a"]));
        assert_eq!(places(None, Some("b"), home), paths(&["b"]));
        let usual = ["/home/ann/.config/netanvil", "/etc/netanvil"];
        assert!(Path::new(usual[0]).ends_with(Places::OF_THE_USER));
        assert_eq!(places(None, None, home), paths(&usual));
        for nowhere in [None, Some("")] {
            assert_eq!(places(None, None, nowhere), paths(&usual[1..]));
        }
        // Set to nothing is not the same as not set.
        let empty = Some(OsString::new());
        assert!(Places::from(None, empty, Some("/home/ann".into())).is_err());
        assert!(Places::from(Some(PathBuf::new()), None, None).is_err());

        let all = |variable: &str| {
            let all = Places::all_usual_ones(Some(variable.into()), home.map(OsString::from));
            all.into_iter().map(|dir| dir.0).collect::<Vec<_>>()
        };
        assert_eq!(all("b"), paths(&[usual[0], usual[1], "b"]));
        assert_eq!(all(""), paths(&usual));
    }

    /// Whatever its name is, it is still good. Only those of a try-out are of no use
    /// elsewhere, and only as long as nobody trusts another CA as well.
    #[test]
    fn a_key_to_other_machines_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let [cluster, try_out] = [Scope::Cluster, Scope::ThisMachine].map(|scope| {
            let dir = Dir(tmp.path().join(format!("{scope:?}")));
            dir.init(&Ca::new(scope, now).unwrap(), Kind::ALL, now)
                .unwrap();
            dir
        });
        assert_eq!(try_out.key_to_other_machines().unwrap(), None);
        let key = std::fs::read(cluster.key(Kind::Leader)).unwrap();
        let of_ca = cluster.of_ca().join("ca.key");
        let mut keys = vec![of_ca.clone()];
        for kind in [Kind::Leader, Kind::Operator] {
            keys.extend([
                cluster.key(kind),
                cluster.next_key(kind),
                cluster.old_key(kind),
            ]);
        }
        for path in &keys {
            let _ = std::fs::remove_file(path);
        }
        // All others are still there.
        assert!(cluster.key(Kind::Agent).exists() && cluster.key(Kind::Submitter).exists());
        assert_eq!(cluster.key_to_other_machines().unwrap(), None);
        for path in &keys {
            std::fs::write(path, &key).unwrap();
            let found = cluster.key_to_other_machines().unwrap();
            assert_eq!(found.as_ref(), Some(path));
            std::fs::remove_file(path).unwrap();
        }

        let both = [&try_out, &cluster].map(|dir| std::fs::read(dir.trusted()).unwrap());
        let leader = Some(try_out.key(Kind::Leader));
        std::fs::write(try_out.trusted(), both.concat()).unwrap();
        assert_eq!(try_out.key_to_other_machines().unwrap(), leader);
        // Then nobody knows which CA it is.
        std::fs::remove_file(try_out.trusted()).unwrap();
        assert_eq!(try_out.key_to_other_machines().unwrap(), leader);
        std::fs::remove_file(try_out.key(Kind::Leader)).unwrap();
        std::fs::remove_file(try_out.key(Kind::Operator)).unwrap();
        assert_eq!(try_out.key_to_other_machines().unwrap(), None);
        std::fs::remove_file(try_out.of_ca().join("ca.crt")).unwrap();
        let of_ca = Some(try_out.of_ca().join("ca.key"));
        assert_eq!(try_out.key_to_other_machines().unwrap(), of_ca);
    }

    #[test]
    fn a_ca_is_not_looked_for_in_the_other_directory() {
        let dir = tempfile::tempdir().unwrap();
        let [first, second] = ["first", "second"].map(|name| dir.path().join(name));
        let places = Places(vec![first.clone(), second.clone()]);
        let error = places.with_ca().unwrap_err().to_string();
        for part in [&first, &second].map(|path| path.to_str().unwrap()) {
            assert!(error.contains(part), "{error}");
        }
        assert!(error.contains("certs init"), "{error}");
        std::fs::create_dir_all(second.join("ca")).unwrap();
        assert_eq!(places.with_ca().unwrap(), Dir(second.clone()));
        std::fs::create_dir(&first).unwrap();
        let error = places.with_ca().unwrap_err().to_string();
        assert!(!error.contains(second.to_str().unwrap()), "{error}");
    }

    #[test]
    fn the_first_directory_that_exists_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let [first, second] = ["first", "second"].map(|name| dir.path().join(name));
        let places = Places(vec![first.clone(), second.clone()]);
        assert_eq!(places.existing().unwrap(), None);
        assert_eq!(places.for_new_files().unwrap(), Dir(first.clone()));
        std::fs::create_dir(&second).unwrap();
        assert_eq!(places.existing().unwrap(), Some(Dir(second.clone())));
        assert_eq!(places.for_new_files().unwrap(), Dir(second));
        std::fs::create_dir(&first).unwrap();
        assert_eq!(places.existing().unwrap(), Some(Dir(first.clone())));

        // The home of a user that has none.
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        let places = Places(vec![file.join(Places::OF_THE_USER), first.clone()]);
        assert_eq!(places.existing().unwrap(), Some(Dir(first)));
        // One that cannot be looked at is not passed over, nor one that is
        // elsewhere at the moment.
        let long = dir.path().join("x".repeat(300));
        let error = Places(vec![long, file.clone()]).existing().unwrap_err();
        assert!(matches!(error, Error::Io { .. }), "{error}");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &link).unwrap();
        let places = Places(vec![link.clone(), file]);
        assert_eq!(places.existing().unwrap(), Some(Dir(link)));
    }
}
