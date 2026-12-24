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
pub trait Method: Send + Sync {
    /// What it is called in the list of users and in the first message.
    fn id(&self) -> &'static str;

    /// Look at the first message.
    fn start(&self, message: Value, to: Binding) -> BoxFuture<'_, Result<Step, Refused>>;
}

/// What a message has led to.
pub enum Step {
    /// It is clear who this is.
    Proven(Subject),
    /// It is not clear yet. The client gets this reply, and can send the next
    /// message after this time.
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
    ) -> BoxFuture<'static, Result<Step, Refused>>;
}

/// Who somebody is. It is the same each time, and never belongs to anybody else.
/// So it is not an e-mail address, for example, which can get a new owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subject(pub String);

/// Why a proof was not accepted. This is for the log of the leader, not for the
/// client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub String);

/// The side of the client.
pub trait Prover {
    /// The same as that of the [`Method`].
    fn id(&self) -> &'static str;

    /// The first message.
    fn first(&mut self, to: &Binding) -> Result<Value, String>;

    /// The next message, which is sent after the wait. This can show somebody
    /// what to do.
    fn answer(&mut self, reply: Value, to: &Binding) -> Result<Value, String>;
}
