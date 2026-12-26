//! How somebody proves who they are.
//!
//! What a method finds out is a [`Subject`]: a text that stands for one person or
//! program. It cannot say what they may do, because these types have no words for
//! that, and it sees neither the list of users nor a certificate. So a mistake in
//! a method cannot give anybody another role. This has to stay as it is: a
//! [`Step`] or a [`Subject`] must never have a name, a role or a date.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde_json::Value;

use crate::Binding;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The side of the leader.
///
/// Its code, and that of an [`Exchange`], runs on threads that do nothing else. If it panics
/// or waits for something, only this login fails or takes longer. Nobody waits for it longer
/// than [`Issuer::PATIENCE`]. It should wait with `await`, as that ends then. Otherwise it keeps
/// its thread, and there are only [`Issuer::THREADS`] for each method.
///
/// Nothing keeps one client from having all of these threads at the same time. That does not
/// matter for a method that only computes something, such as [`SshKey`](crate::SshKey). One that
/// has to ask another service, which can take seconds, needs a limit for each client before
/// it is used: otherwise nobody else could log in with it meanwhile.
///
/// [`Issuer::PATIENCE`]: crate::Issuer::PATIENCE
/// [`Issuer::THREADS`]: crate::Issuer::THREADS
pub trait Method: Send + Sync {
    /// What it is called in the list of users and in the first message.
    fn id(&self) -> &'static str;

    /// Look at the first message.
    fn start(&self, message: Value, to: Binding) -> BoxFuture<'_, Result<Step, Unproven>>;
}

/// What a message has led to.
pub enum Step {
    /// It is clear who this is.
    Proven(Subject),
    /// It is not clear yet. The client gets this reply, and can send the next
    /// message after this time. That has to be before the login ends, see
    /// [`Issuer`](crate::Issuer).
    Ask {
        reply: Value,
        not_before: Duration,
        then: Box<dyn Exchange>,
    },
}

/// The rest of a proof that needs more than one message.
pub trait Exchange: Send {
    /// Look at the next message, which has come on another connection.
    fn next(
        self: Box<Self>,
        message: Value,
        to: Binding,
    ) -> BoxFuture<'static, Result<Step, Unproven>>;
}

/// Who somebody is. It is the same each time, and never belongs to anybody else.
/// So it is not an e-mail address, for example, which can get a new owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subject(pub String);

/// Why it is not clear who somebody is. The text is for the log of the leader, not
/// for the client. What comes from the client has to be quoted in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unproven {
    /// The proof is wrong.
    Refused(String),
    /// Nobody can prove anything at the moment, for example because a service that
    /// this method has to ask does not answer.
    Unavailable(String),
}

/// The side of the client.
pub trait Prover {
    /// The same as that of the [`Method`].
    fn id(&self) -> &'static str;

    /// The first message.
    fn first(&mut self, to: &Binding) -> Result<Value, String>;

    /// Deal with a reply. This can show somebody what to do, so it is called at once. What
    /// it returns makes the next message, when the wait is over and there is a new
    /// connection for it.
    fn answer(&mut self, reply: Value) -> Result<Answer, String>;
}

/// See [`Prover::answer`].
pub type Answer = Box<dyn FnOnce(&Binding) -> Result<Value, String>>;
