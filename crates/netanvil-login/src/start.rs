//! The first message of a client, and what a proof is tied to.

use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Failure, Prover};

/// What is signed begins with this. If its form changes, so does this text.
const FORM: &str = "netanvil-login-v1";

/// What a client asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    pub version: u32,
    /// As whom it wants to log in. What that means is up to the list of users.
    pub name: String,
    /// How it proves that, see [`Method::id`](crate::Method::id).
    pub method: String,
    /// A certificate request in PEM form. Only its key counts.
    pub request: String,
    /// For the method.
    pub message: Value,
}

impl Start {
    /// The one that this program knows.
    pub const VERSION: u32 = 1;

    /// All messages of a client begin with the version.
    pub(crate) fn check_version(version: u32) -> Result<(), Failure> {
        match version == Self::VERSION {
            true => Ok(()),
            false => Err(Failure::Unusable(format!(
                "this leader knows version {} of the login, not {version}",
                Self::VERSION
            ))),
        }
    }

    /// Ask for a certificate, on this connection (see [`Binding::connection`]).
    pub fn new(
        name: &str,
        request: String,
        connection: [u8; 32],
        prover: &mut dyn Prover,
    ) -> Result<Self, String> {
        let mut start = Self {
            version: Self::VERSION,
            name: name.into(),
            method: prover.id().into(),
            request,
            message: Value::Null,
        };
        start.message = prover.first(&start.binding(connection))?;
        Ok(start)
    }

    /// What the proof in the message has to be tied to. Both sides find this out
    /// for themselves.
    pub fn binding(&self, connection: [u8; 32]) -> Binding {
        let Self {
            version,
            name,
            method,
            request,
            // The proof is in it.
            message: _,
        } = self;
        let asked = with_lengths(&[
            &version.to_be_bytes(),
            name.as_bytes(),
            method.as_bytes(),
            request.as_bytes(),
        ]);
        Binding {
            connection,
            request: sha256(&asked),
        }
    }
}

/// What a proof is tied to, if the method can do that. Nobody can use such a
/// proof again, or for something else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    /// Only the two ends of a TLS connection know this, and every connection has
    /// another one.
    pub connection: [u8; 32],
    /// The SHA-256 of what the client asks for, its name and key included.
    pub request: [u8; 32],
}

impl Binding {
    /// Something to sign, for methods that do that.
    pub fn statement(&self) -> Vec<u8> {
        with_lengths(&[FORM.as_bytes(), &self.connection, &self.request])
    }
}

/// Several parts in one. Each has its length in front, so nobody can move the
/// borders between them.
pub(crate) fn with_lengths(parts: &[&[u8]]) -> Vec<u8> {
    let mut all = Vec::new();
    for part in parts {
        all.extend((part.len() as u64).to_be_bytes());
        all.extend(*part);
    }
    all
}

pub(crate) fn sha256(bytes: &[u8]) -> [u8; 32] {
    let hash = digest(&SHA256, bytes);
    hash.as_ref().try_into().expect("32 bytes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_can_move_the_borders_between_parts() {
        let together = |parts: &[&str]| {
            let parts: Vec<_> = parts.iter().map(|part| part.as_bytes()).collect();
            with_lengths(&parts)
        };
        assert_ne!(together(&["ab", "c"]), together(&["a", "bc"]));
        assert_ne!(together(&["abc", ""]), together(&["abc"]));
        assert_ne!(together(&["", "abc"]), together(&["abc", ""]));
    }

    /// Every part of it is in the binding, except the proof itself.
    #[test]
    fn a_proof_is_only_good_for_one_request() {
        let start = Start {
            version: 1,
            name: "ann".into(),
            method: "ssh-key".into(),
            request: "the request".into(),
            message: Value::Null,
        };
        let connection = [7; 32];
        let binding = start.binding(connection);
        let mut same = start.clone();
        same.message = "a proof".into();
        assert_eq!(same.binding(connection), binding);

        let mut others = vec![start.clone(); 4];
        others[0].version = 2;
        others[1].name = "bob".into();
        others[2].method = "other".into();
        others[3].request = "another request".into();
        let mut bindings: Vec<_> = others.iter().map(|o| o.binding(connection)).collect();
        bindings.push(start.binding([8; 32]));
        for other in bindings {
            assert_ne!(other, binding);
            assert_ne!(other.statement(), binding.statement());
        }
    }
}
