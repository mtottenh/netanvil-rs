//! The list of those who can log in at a leader.
//!
//! It is a file on the leader's machine that only its user can change. Nothing
//! that comes over the network changes it, so nobody can give himself more.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::time::SystemTime;

use netanvil_certs::{files, Details, Error, Fingerprint, Id, Lifetime, Login};
use netanvil_serve::{Kind, Mark, Name};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::start::with_lengths;

/// Of the form of the file.
const VERSION: u32 = 1;

/// For whoever has a certificate that does not count any more.
pub(crate) const LOG_IN_AGAIN: &str = "To log in again: netanvil-cli login";

/// The whole list. However it was changed, it follows the same rules: see
/// [`Users::change`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Users {
    version: u32,
    changed: Time,
    users: Vec<User>,
}

/// Somebody who can log in: a person or a program.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    /// Whoever gets the same name later has another one.
    #[serde(with = "text")]
    id: Id,
    #[serde(with = "text")]
    pub name: Name,
    #[serde(with = "text")]
    pub role: Kind,
    /// Each of them is enough.
    pub proofs: Vec<Registered>,
    /// The end of all this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Time>,
    /// When something in this entry was changed.
    changed: Time,
}

/// A proof with which a user can log in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registered {
    /// The same proof gets another one if it is added again, or if the logins with it are over
    /// for another reason.
    #[serde(with = "text")]
    id: Id,
    pub proof: Proof,
}

/// Who somebody is for a [`Method`](crate::Method).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    pub method: String,
    pub subject: String,
}

impl Users {
    /// The list as it is now. A damaged one is an error: with an older one,
    /// somebody could come back who was removed.
    pub fn read(path: &Path) -> Result<Self, Error> {
        files::check_dir(files::above(path))?;
        let list = files::read(path, files::Rule::Trusted)?;
        Self::from_json(&list).map_err(|problem| Error::File {
            path: path.into(),
            problem,
        })
    }

    fn from_json(list: &[u8]) -> Result<Self, String> {
        /// All that has to be the same in every version.
        #[derive(Deserialize)]
        struct Any {
            version: u32,
        }
        let damaged = |e| format!("the list of users is damaged: {e}");
        let Any { version } = serde_json::from_slice(list).map_err(damaged)?;
        if version != VERSION {
            return Err(format!(
                "the list of users has version {version}, but this program knows {VERSION}"
            ));
        }
        let list: Self = serde_json::from_slice(list).map_err(damaged)?;
        list.check()?;
        Ok(list)
    }

    /// Change the list in a file, which is created if it does not exist. Either
    /// the whole change is there afterwards, or none of it.
    ///
    /// Logins that are over stay so. No later change brings them back, not even one that
    /// undoes the first. `now` tells the time as soon as it is the turn of this change.
    pub fn change<T>(
        path: &Path,
        now: impl FnOnce() -> SystemTime,
        change: impl FnOnce(&mut Vec<User>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        files::check_dir(files::above(path))?;
        let _until_the_end = files::lock(path)?;
        // It may have taken a while until all others had finished.
        let now = now();
        let old = match files::exists(path)? {
            true => Self::read(path)?.users,
            false => Vec::new(),
        };
        let mut users = old.clone();
        let result = change(&mut users)?;
        let changed = Time::from(now);
        for user in users.iter_mut().filter(|user| !old.contains(user)) {
            user.changed = changed;
            let before = old.iter().find(|before| before.id == user.id);
            if before.is_some_and(|before| user.has_ended_logins(before, now)) {
                user.end_logins()?;
            }
        }
        let new = Self {
            version: VERSION,
            changed,
            users,
        };
        new.check()?;
        let mut json = serde_json::to_string_pretty(&new).map_err(|e| e.to_string())?;
        json.push('\n');
        files::replace(path, json)?;
        Ok(result)
    }

    /// The only place for these rules: for what a file says, and for what is
    /// written into one.
    fn check(&self) -> Result<(), String> {
        let (mut ids, mut names) = (HashSet::new(), HashSet::new());
        let mut owners: HashMap<&Proof, &Name> = HashMap::new();
        for user in &self.users {
            let User { name, role, .. } = user;
            if Lifetime::by_login(*role).is_none() {
                let roles: Vec<_> = roles().map(Kind::as_str).collect();
                return Err(format!(
                    "{name} cannot log in as {role}, only as one of {}",
                    roles.join(", ")
                ));
            }
            if user.proofs.is_empty() {
                return Err(format!("{name} has nothing to log in with"));
            }
            if !names.insert(name) {
                return Err(format!("there is already a user with the name {name}"));
            }
            for id in user.proofs.iter().map(|known| known.id).chain([user.id]) {
                if !ids.insert(id) {
                    return Err(format!("the number {id} of {name} is in the list twice"));
                }
            }
            // One proof with two entries would be two people.
            for Registered { proof, .. } in &user.proofs {
                match owners.insert(proof, name) {
                    Some(owner) if owner == name => {
                        return Err(format!("{proof} of {name} is in the list twice"));
                    }
                    Some(owner) => {
                        return Err(format!("{proof} cannot belong to both {owner} and {name}"));
                    }
                    None => {}
                }
            }
        }
        Ok(())
    }

    /// When something in the list was changed.
    pub fn changed(&self) -> Time {
        self.changed
    }

    pub fn iter(&self) -> impl Iterator<Item = &User> {
        self.users.iter()
    }

    /// Who has proven this, and what the certificate says about it.
    pub(crate) fn with_proof(&self, proof: &Proof) -> Option<(&User, Login)> {
        self.iter().find_map(|user| {
            let known = user.proofs.iter().find(|known| known.proof == *proof)?;
            let login = Login {
                user: user.id,
                proof: known.fingerprint(),
            };
            Some((user, login))
        })
    }

    /// Whose certificate this is. The list may have changed since it was signed,
    /// so everything in it is compared, or the reason is why it does not count
    /// any more.
    pub fn owner(&self, certificate: &Details, now: SystemTime) -> Result<&User, String> {
        let Mark { kind, name } = &certificate.mark;
        let login = certificate.login.as_ref();
        let Login { user, proof } = login.ok_or("this certificate does not come from a login")?;
        let user = self.iter().find(|entry| entry.id == *user);
        let user = user.ok_or_else(|| format!("{name} was removed from the list of users"))?;
        if (&user.name, user.role) != (name, *kind) {
            return Err(format!(
                "{kind} {name} is now {} {}. {LOG_IN_AGAIN}",
                user.role, user.name
            ));
        }
        if !user.proofs.iter().any(|p| p.fingerprint() == *proof) {
            return Err(format!(
                "a change in the list of users has ended this login of {name}. {LOG_IN_AGAIN}"
            ));
        }
        user.check_time(now)?;
        Ok(user)
    }
}

/// As what somebody can log in.
pub fn roles() -> impl Iterator<Item = Kind> {
    let all = Kind::ALL.iter().copied();
    all.filter(|kind| Lifetime::by_login(*kind).is_some())
}

impl User {
    pub fn new(name: Name, role: Kind, proof: Proof, now: SystemTime) -> Result<Self, Error> {
        Ok(Self {
            id: Id::new()?,
            name,
            role,
            proofs: vec![Registered::new(proof)?],
            until: None,
            changed: now.into(),
        })
    }

    /// Let this user log in with one more proof.
    pub fn add(&mut self, proof: Proof) -> Result<(), Error> {
        self.proofs.push(Registered::new(proof)?);
        Ok(())
    }

    /// End what the logins of this user have led to so far. The next one is possible at once.
    pub fn end_logins(&mut self) -> Result<(), Error> {
        for known in &mut self.proofs {
            known.id = Id::new()?;
        }
        Ok(())
    }

    pub fn id(&self) -> Id {
        self.id
    }

    /// When something in this entry was changed.
    pub fn changed(&self) -> Time {
        self.changed
    }

    /// Whether all logins are over that somebody had with the entry as it was `before`. Those
    /// with only one of the proofs are over if that is gone.
    fn has_ended_logins(&self, before: &Self, now: SystemTime) -> bool {
        // The daemon may have a clock that is ahead of this one.
        let soon = now + Lifetime::HEAD_START.as_duration();
        (&self.name, self.role) != (&before.name, before.role) || before.check_time(soon).is_err()
    }

    pub(crate) fn check_time(&self, now: SystemTime) -> Result<(), String> {
        match self.until {
            Some(until) if until <= now.into() => {
                Err(format!("{} could only log in until {until}", self.name))
            }
            _ => Ok(()),
        }
    }
}

impl Registered {
    fn new(proof: Proof) -> Result<Self, Error> {
        let id = Id::new()?;
        Ok(Self { id, proof })
    }

    /// It stands for this entry in a certificate.
    pub fn fingerprint(&self) -> Fingerprint {
        let Self { id, proof } = self;
        let (id, Proof { method, subject }) = (id.to_string(), proof);
        let parts = [&id, method, subject].map(|part| part.as_bytes());
        Fingerprint::of(&with_lengths(&parts))
    }
}

/// In one line, whatever a method has found out.
impl fmt::Display for Proof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {:?}", self.method.escape_debug(), self.subject)
    }
}

/// A second in time, written like `2027-03-24T14:03:00Z`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Time(OffsetDateTime);

impl From<SystemTime> for Time {
    fn from(time: SystemTime) -> Self {
        Self(OffsetDateTime::from(time).truncate_to_second())
    }
}

impl From<Time> for SystemTime {
    fn from(time: Time) -> Self {
        time.0.into()
    }
}

impl FromStr for Time {
    type Err = String;

    /// Always in UTC, so one can compare two of them by looking at them.
    fn from_str(time: &str) -> Result<Self, String> {
        match OffsetDateTime::parse(time, &Rfc3339) {
            Ok(read) if read.offset().is_utc() => Ok(Self(read.truncate_to_second())),
            _ => Err(format!(
                "{time:?} is not a time in UTC like 2027-03-24T14:03:00Z"
            )),
        }
    }
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.format(&Rfc3339).map_err(|_| fmt::Error)?)
    }
}

impl Serialize for Time {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        text::serialize(self, to)
    }
}

impl<'de> Deserialize<'de> for Time {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        text::deserialize(from)
    }
}

/// Written in the file as everywhere else, and with the same checks.
mod text {
    use super::*;

    pub fn serialize<T: fmt::Display, S: Serializer>(value: &T, to: S) -> Result<S::Ok, S::Error> {
        to.collect_str(value)
    }

    pub fn deserialize<'de, T, D>(from: D) -> Result<T, D::Error>
    where
        T: FromStr<Err = String>,
        D: Deserializer<'de>,
    {
        String::deserialize(from)?.parse().map_err(D::Error::custom)
    }
}
