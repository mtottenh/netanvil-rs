//! Turning failures into [`ExecutionError`]s, by where they happened and what
//! caused them rather than by the wording of a message.

use std::error::Error;
use std::fmt::Write;
use std::io;

use netanvil_types::ExecutionError;

/// The request cannot be sent as specified.
pub(crate) fn invalid_request(why: impl std::fmt::Display) -> ExecutionError {
    ExecutionError::Other(format!("client-side failure: invalid request: {why}"))
}

/// Every connection the limit allows was busy.
pub(crate) fn pool_exhausted(limit: usize) -> ExecutionError {
    ExecutionError::Other(format!(
        "client-side failure: connection pool exhausted (limit of {limit} per core and target)"
    ))
}

/// Opening a socket or connecting it failed.
pub(crate) fn connect(e: &io::Error) -> ExecutionError {
    ExecutionError::Connect(e.to_string())
}

/// An established connection failed, or the response made no sense.
pub(crate) fn exchange(e: &hyper::Error) -> ExecutionError {
    // An alert that arrives after the handshake, for example because the
    // server wants a client certificate, first shows up as a failed read.
    match causes(e).find_map(tls_cause) {
        Some(tls) => ExecutionError::Tls(tls.to_string()),
        None => ExecutionError::Http(chain(e)),
    }
}

/// The TLS handshake failed.
pub(crate) fn handshake(e: &io::Error) -> ExecutionError {
    ExecutionError::Tls(match tls_cause(e) {
        Some(tls) => tls.to_string(),
        None => format!("connection failed during the handshake: {e}"),
    })
}

/// `io::Error` keeps the error it was made from apart from its `source()`.
fn tls_cause<'a>(e: &'a (dyn Error + 'static)) -> Option<&'a rustls::Error> {
    let e = match e.downcast_ref::<io::Error>().and_then(|io| io.get_ref()) {
        Some(inner) => inner as &(dyn Error + 'static),
        None => e,
    };
    e.downcast_ref()
}

fn causes<'a>(e: &'a (dyn Error + 'static)) -> impl Iterator<Item = &'a (dyn Error + 'static)> {
    std::iter::successors(Some(e), |&e| e.source())
}

/// An error with its causes. hyper's messages leave them out.
fn chain(e: &(dyn Error + 'static)) -> String {
    let mut message = e.to_string();
    for cause in causes(e).skip(1) {
        let _ = write!(message, ": {cause}");
    }
    message
}
