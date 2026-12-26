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
//! - The [`Entrance`] connects this with the API of a leader: how people log in there, and
//!   whether those who have done that are still in the list.
//! - At a [`Leader`], somebody gets a certificate for his key.

mod client;
mod desk;
mod entrance;
mod issuer;
mod messages;
mod method;
mod ssh;
mod start;
mod threads;
mod users;

pub use client::{about_clocks, Leader, LoginError};
pub use entrance::Entrance;
pub use issuer::{Failure, Granted, Issuer, Outcome, Proven, Unfinished};
pub use method::{Answer, BoxFuture, Exchange, Method, Prover, Step, Subject, Unproven};
pub use ssh::{SshKey, SshKeygen};
pub use start::{Binding, Start};
pub use users::{roles, Proof, Registered, Time, User, Users};
