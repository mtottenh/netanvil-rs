//! How the network services of netanvil-rs listen, authenticate their clients
//! and limit what others can do.
//!
//! An agent runs whatever a leader sends it, and a leader passes on what its
//! clients submit. So all of them follow the same rules, which are explained in
//! the section on security in `docs/architecture.md`:
//!
//! - [`Access`] has the certificate of a service, and the CA whose clients it talks
//!   to. Nobody else gets an answer. A client is checked again for each request.
//! - A [`Mark`] in a certificate says who its owner is. [`Port`] says whose
//!   certificates count at a service: whoever controls an agent has no say in the
//!   API of a leader.
//! - [`Routes`] says which [`Permission`] each route needs. A route can neither
//!   be added without one nor without documentation, from which `GET /docs` is made.
//! - [`Kind::permissions`] is the only list of who may do what.
//! - [`Caller`] is a client as a handler sees it: a name, and what it may do.
//!   [`ClientAddress`] is where it comes from.
//! - [`Audit`] is the record of who has changed something.
//! - [`Service`] accepts connections and applies the limits. With the feature
//!   `testing`, it also has a way in for the tests of other crates that needs no
//!   socket: `Local`.
//! - [`Door`] is the way in for those who have no certificate yet. Nothing else can be
//!   reached through it.
//! - [`Routes::add_large`] and [`work_on`] keep something large from holding up others.
//! - [`ClientTls`] is the counterpart of [`ServerTls`] for those who use a service.
//!   [`Connector`] gets them their connections, also to one that has little time.
//! - [`OwnCertificate`] tells programs when somebody has to renew one.
//! - [`HealthPort`] is for those without a certificate who can restart a service. It
//!   says nothing else.
//! - [`JsonBody`], [`ApiResponse`] and [`Refused`] are the form of what they accept
//!   and answer.

mod access;
mod answer;
mod audit;
mod bodies;
mod changes;
mod door;
mod ends;
mod guard;
mod health;
mod limits;
#[cfg(any(test, feature = "testing"))]
mod local;
mod mark;
mod permission;
mod reach;
mod route;
mod server;
#[cfg(test)]
mod tests;

pub use access::{
    is_loopback, Access, Caller, Certificates, ClientAddress, ClientTls, Look, Port,
    RevocationList, ServerTls, Who,
};
pub use answer::{
    shortened, shortened_to, without_values, ApiResponse, Explain, JsonBody, Path, Query, Refused,
    MAX_ERROR_BYTES,
};
pub use audit::{timestamp, About, Audit, LoggedIn, AUDIT_TARGET};
#[cfg(any(test, feature = "testing"))]
pub use bodies::MEMORY_GIVEN_BACK;
pub use bodies::{
    elsewhere, work_on, JsonSize, LargeAnswers, Measurement, StillGood, MAX_BODY_BYTES,
    MAX_COMMAND_BYTES, MAX_VALUES,
};
pub use door::{connection, Answer, Door, Visit, LOGIN_PATH, LOGIN_PROTOCOL};
pub use ends::{unix_seconds, OwnCertificate};
pub use health::HealthPort;
pub use limits::network;
#[cfg(any(test, feature = "testing"))]
pub use local::Local;
pub use mark::{Kind, Mark, Name, Serial, Usage};
pub use permission::Permission;
pub use reach::{
    causes, is_closed, last_cause, Connector, NotOpen, Open, ShownCertificate, Silence,
};
pub use route::{Documented, Route, Routes};
pub use server::Service;
