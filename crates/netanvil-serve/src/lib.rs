//! How the network services of netanvil-rs listen, authenticate their clients
//! and limit what others can do.
//!
//! An agent runs whatever a leader sends it, and a leader passes on what its
//! clients submit. So all of them follow the same rules, which are explained in
//! the section on security in `docs/architecture.md`:
//!
//! - [`Access`] decides where a service may listen and who a client is. That
//!   depends on the [`Port`], too: whoever controls an agent has no say in the API
//!   of a leader.
//! - [`Routes`] says which [`Permission`] each route needs. A route without one
//!   cannot be added.
//! - [`Kind::permissions`] is the only list of who may do what.
//! - [`Service`] accepts connections and applies the limits.
//! - A [`Mark`] in a certificate says who its owner is.
//! - [`JsonBody`], [`ApiResponse`] and [`Refused`] are the form of what they accept
//!   and answer.

mod access;
mod answer;
mod guard;
mod identity;
mod limits;
mod mark;
mod permission;
mod server;
#[cfg(test)]
mod tests;
mod token;

pub use access::{is_loopback, listen_for_metrics, Access, Port};
pub use answer::{without_texts, ApiResponse, JsonBody, Refused};
pub use guard::MAX_BODY_BYTES;
pub use mark::{Kind, Mark, Name, Serial, Usage};
pub use permission::Permission;
pub use server::{Route, Routes, Service};
pub use token::Token;
