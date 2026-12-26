//! Certificates for those who log in at a leader.

use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use netanvil_serve::Mark;
use rustls::pki_types::CertificateDer;

use crate::ca::Wanted;
use crate::certificate::Draft;
use crate::files::{self, Rule};
use crate::keys::{Id, PublicKey};
use crate::tls::parse;
use crate::{Ca, Error, Fingerprint, Lifetime};

/// 9999-12-31 23:59:59 UTC. In a certificate, this means that there is no end.
const NEVER: Duration = Duration::from_secs(253_402_300_799);

/// The CA for the users of one leader, on the leader's machine. Nothing but the
/// API of this leader may trust it: then its key is no use for an agent or another
/// leader. If it is replaced, everybody has to log in again, and that is all. So it
/// has no end.
///
/// Neither this one nor the [`Ca`] of a cluster can be used in place of the other.
pub struct UserCa(Ca);

impl UserCa {
    /// The usual name of its directory.
    pub const DIR: &str = "user-ca";

    /// Begins its name, by which it is recognised.
    const NAME: &str = "netanvil user CA";

    /// Whether this is the certificate of such a CA. One that cannot be read says nothing.
    pub(crate) fn is(certificate: &CertificateDer) -> bool {
        parse(certificate).is_ok_and(|ca| {
            let mut names = ca.subject().iter_common_name();
            names.any(|name| name.as_str().is_ok_and(|name| name.starts_with(Self::NAME)))
        })
    }

    fn new(now: SystemTime) -> Result<Self, Error> {
        Ca::self_signed(Self::NAME, None, now, UNIX_EPOCH + NEVER).map(Self)
    }

    /// The one in this directory. If the directory does not exist, it is created
    /// together with a new CA.
    pub fn open(dir: &Path, now: SystemTime) -> Result<Self, Error> {
        let above = files::above(dir);
        files::check_dir(above)?;
        if !files::exists(dir)? {
            let unfinished = files::unfinished_dir(above)?;
            Self::new(now)?.0.write(unfinished.path())?;
            match files::publish(unfinished.path(), dir) {
                // Another process was faster.
                Err(Error::Exists(_)) => {}
                published => published?,
            }
        }
        let ca = Ca::read_any(dir)?;
        match ca.is_for_users() {
            true => Ok(Self(ca)),
            false => Err(Error::file(dir)(NOT_FOR_USERS.into())),
        }
    }

    /// Put a new CA into this directory. Nothing counts any more that the old one has
    /// signed.
    ///
    /// There is no moment with half of a CA. If somebody opens it when there is none, that
    /// makes a new one as well.
    pub fn reset(dir: &Path, now: SystemTime) -> Result<Self, Error> {
        let above = files::above(dir);
        files::check_dir(above)?;
        // Nobody else takes away the one that is there now.
        let _until_the_end = files::lock(dir)?;
        if files::exists(dir)? {
            // It is deleted there.
            let old = files::unfinished_dir(above)?;
            files::publish(dir, old.path())?;
        }
        Self::open(dir, now)
    }

    /// The content of the file with its certificate. Whoever believes the users does not
    /// need the key.
    pub(crate) fn read_certificate(dir: &Path) -> Result<Vec<u8>, Error> {
        files::check_dir(dir)?;
        files::read(&dir.join("ca.crt"), Rule::Trusted)
    }

    /// What a service has to trust to accept those who have logged in.
    pub fn certificate(&self) -> &CertificateDer<'static> {
        self.0.certificate()
    }

    /// Sign a certificate for somebody who has logged in. It is valid for as long
    /// as [`Lifetime::by_login`] says, or until this time if that is earlier.
    pub fn sign(
        &self,
        mark: Mark,
        login: Login,
        key: &PublicKey,
        until: Option<SystemTime>,
        now: SystemTime,
    ) -> Result<Draft, Error> {
        let lifetime = Lifetime::by_login(mark.kind);
        let lifetime = lifetime.ok_or_else(|| format!("nobody can log in as {}", mark.kind))?;
        let longest = now + lifetime.as_duration();
        let wanted = Wanted {
            mark,
            login: Some(login),
            addresses: &[],
            key,
            until: until.map_or(longest, |until| until.min(longest)),
        };
        self.0.issue(wanted, now)
    }
}

pub(crate) const NOT_FOR_USERS: &str = "this is not a CA for the users of a leader";

/// How somebody has got a certificate: by this entry in the leader's list of users,
/// and by this one of the proofs in it. It is a URI in the certificate, beside the
/// mark. So the leader notices if one of them is not in the list any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    pub user: Id,
    pub proof: Fingerprint,
}

/// In front of it. A mark has another scheme.
const SCHEME: &str = "netanvil-login:";

impl Login {
    /// The one among the URIs of a certificate.
    pub(crate) fn find<'a>(uris: impl Iterator<Item = &'a str>) -> Result<Option<Self>, String> {
        let mut logins = uris.filter(|uri| uri.starts_with(SCHEME));
        match (logins.next(), logins.next()) {
            (None, _) => Ok(None),
            (Some(login), None) => login.parse().map(Some),
            (Some(_), Some(_)) => Err("the certificate names more than one login".into()),
        }
    }
}

impl fmt::Display for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{SCHEME}{}:{}", self.user, self.proof)
    }
}

impl FromStr for Login {
    type Err = String;

    fn from_str(login: &str) -> Result<Self, String> {
        let parts = login.strip_prefix(SCHEME).and_then(|l| l.split_once(':'));
        let (user, proof) = parts.ok_or("the login in the certificate is damaged")?;
        Ok(Self {
            user: user.parse()?,
            proof: proof.parse()?,
        })
    }
}
