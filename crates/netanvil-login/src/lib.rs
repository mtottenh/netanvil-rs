//! Login at a leader: people and programs prove who they are and get a
//! certificate for a short time.
//!
//! - [`Users`] is the list of those who can log in, with their roles. The
//!   administrator of the leader keeps it.
//! - A [`Method`] finds out who somebody is, and a [`Prover`] is the other side
//!   of it. There is one: the SSH key, with [`SshKey`] and [`SshKeygen`].
//! - The [`Issuer`] compares that with the list and has the
//!   [`UserCa`](netanvil_certs::UserCa) sign. So no method can give anybody a
//!   role.
//!
//! No service uses this yet.

mod issuer;
mod method;
mod ssh;
mod start;
mod users;

pub use issuer::{Failure, Granted, Issuer, Outcome, Unfinished};
pub use method::{BoxFuture, Exchange, Method, Prover, Step, Subject, Unproven};
pub use ssh::{SshKey, SshKeygen};
pub use start::{Binding, Start};
pub use users::{roles, Proof, Time, User, Users};
