//! Certificates of a netanvil cluster: who signs them, what they say and where
//! they are.
//!
//! - A [`Ca`] signs certificates. Whoever trusts it believes what they say.
//! - A certificate has a mark with the kind and the name of its owner, see
//!   [`Mark`](netanvil_serve::Mark). The CA decides about both. From the
//!   [`Request`] come only the public key and the addresses.
//! - A [`Lifetime`] can be shortened, but not extended.
//! - A [`Dir`] has all files of a machine. What others could have changed is not used.
//! - An [`Unsigned`] request needs a certificate. Until that comes, the present one
//!   stays in use.
//! - A [`Delivery`] brings a certificate back to its key, and says whom the machine
//!   is to trust. Only this replaces something, and keeps the old one.
//! - [`Files`] are what one side of a connection needs. Each side only talks to
//!   the other if a CA that it trusts has signed that one's certificate.
//! - A service or a client has its [`ServerFiles`] or [`ClientFiles`] read again while
//!   it runs. So a renewed certificate counts without a restart.
//! - A [`List`] has the certificates that a CA has revoked. Each new one replaces the
//!   one before.
//! - A [`UserCa`] signs for those who log in at a leader. It has nothing to do
//!   with the CA of the cluster. [`LeaderFiles`] are for that leader, a [`Visitor`] is
//!   somebody who wants to log in, and a [`LoginDir`] has what he gets.
//!
//! The time is a parameter everywhere, so that tests can choose it.

mod address;
mod beside;
mod ca;
mod certificate;
mod dir;
mod door;
pub mod files;
mod install;
mod keys;
mod lifetime;
mod list;
mod live;
mod logins;
mod renewal;
mod request;
#[cfg(feature = "testing")]
pub mod testing;
mod tls;
mod user_ca;

use std::path::PathBuf;

pub use address::Address;
pub use ca::{Ca, Scope};
pub use certificate::{utc, Details, Draft};
pub use dir::{Dir, Places};
pub use door::{LeaderCa, LeaderFiles, Visitor};
pub use install::{Delivery, RenewedCa};
pub use keys::{Fingerprint, Id, PublicKey};
pub use lifetime::Lifetime;
pub use list::{List, Number, Revoked};
pub use live::{keep_fresh, log, ClientFiles, Clock, Looks, Notice, ServerFiles};
pub use logins::{LoginDir, NewKey};
pub use renewal::Unsigned;
pub use request::Request;
pub use tls::{Files, TrustedCa};
pub use user_ca::{Login, UserCa};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}: {error}", .path.display())]
    Io {
        path: PathBuf,
        /// Not called `source`, or it would be shown twice.
        error: std::io::Error,
    },
    /// Nothing is replaced.
    #[error("{} exists already, so nothing was changed", .0.display())]
    Exists(PathBuf),
    /// Somebody has begun with this before.
    #[error("{} still waits for its certificate, so nothing was changed", .0.request.display())]
    Waiting(Box<Unsigned>),
    /// It is not what it has to be, or others have access to it.
    #[error("{}: {problem}", .path.display())]
    File { path: PathBuf, problem: String },
    /// This cannot be signed.
    #[error("{0}")]
    Refused(String),
}

impl From<String> for Error {
    fn from(why: String) -> Self {
        Self::Refused(why)
    }
}

/// Several things in one line.
pub(crate) fn list(all: &[Address]) -> String {
    let all: Vec<_> = all.iter().map(Address::to_string).collect();
    all.join(", ")
}
