//! How the network services of netanvil-rs listen, authenticate their clients
//! and limit what others can do.
//!
//! An agent runs whatever a leader sends it, and a leader passes on what its
//! clients submit. So all of them follow the same rules, which are explained in
//! the section on security in `docs/architecture.md`:
//!
//! - [`Access`] decides where a service may listen and which [`Role`] a client
//!   has.
//! - [`Routes`] says which role each route needs. That is the highest one unless
//!   it is stated otherwise.
//! - [`Service`] accepts connections and applies the limits.
//! - [`JsonBody`], [`ApiResponse`] and [`Refused`] are the form of what they accept
//!   and answer.
//! - A [`Mark`] in a certificate says who its owner is.

mod access;
mod answer;
mod guard;
mod identity;
mod limits;
mod mark;
mod server;
#[cfg(test)]
mod tests;
mod token;

pub use access::{is_loopback, listen_for_metrics, Access, Role};
pub use answer::{ApiResponse, JsonBody, Refused};
pub use guard::MAX_BODY_BYTES;
pub use mark::{Kind, Mark, Name, Serial, Usage};
pub use server::{Route, Routes, Service};
pub use token::Token;
