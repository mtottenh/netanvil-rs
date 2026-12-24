//! Certificates of a netanvil cluster: who signs them, what they say and where
//! they are.
//!
//! - A [`Ca`] signs certificates. Whoever trusts it believes what they say.
//! - A certificate has a mark with the kind and the name of its owner, see
//!   [`Mark`](netanvil_serve::Mark). The CA decides about both. From the
//!   [`Request`] come only the public key and the addresses.
//! - A [`Lifetime`] can be shortened, but not extended.
//! - A [`Dir`] has all files of a machine. Nothing in it is ever replaced, and
//!   what others could have changed is not used.
//!
//! The time is a parameter everywhere, so that tests can choose it.

mod address;
mod ca;
mod certificate;
mod dir;
mod files;
mod keys;
mod lifetime;
mod request;

use std::path::PathBuf;

pub use address::Address;
pub use ca::{Ca, Scope};
pub use certificate::{utc, Details, Draft};
pub use dir::{Dir, Places};
pub use keys::{Fingerprint, PublicKey};
pub use lifetime::Lifetime;
pub use request::Request;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}: {source}", .path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// Nothing is replaced.
    #[error("{} exists already, so nothing was changed", .0.display())]
    Exists(PathBuf),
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
