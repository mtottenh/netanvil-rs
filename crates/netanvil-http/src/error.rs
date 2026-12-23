//! Turning failures into [`ExecutionError`]s, by where they happened and what
//! caused them rather than by the wording of a message.

use std::error::Error;
use std::fmt::Write;
use std::io;

use netanvil_types::{ClientError, ExecutionError};

/// The request cannot be sent as specified.
pub(crate) fn invalid_request(why: impl std::fmt::Display) -> ExecutionError {
    ClientError::InvalidRequest(why.to_string()).into()
}

/// Every connection the limit allows was busy.
pub(crate) fn pool_exhausted(limit: usize) -> ExecutionError {
    ClientError::PoolExhausted { limit }.into()
}

/// Opening a socket or connecting it failed.
pub(crate) fn connect(e: io::Error) -> ExecutionError {
    // This machine may have run out of ports or file descriptors.
    netanvil_net::classify_connect(e)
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

/// What an HTTP/2 server refused without processing it.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Declined {
    /// One stream, for example because there were too many.
    Stream,
    /// This and all later streams of the connection.
    Connection,
}

/// Whether the server promised that it did not act on the request.
pub(crate) fn declined(e: &hyper::Error) -> Option<Declined> {
    let e = causes(e).find_map(|e| e.downcast_ref::<h2::Error>())?;
    let reason = e.reason().filter(|_| e.is_remote())?;
    // Only streams above the last one the server processed end with its GOAWAY.
    // One that reports an error can also end the others.
    if e.is_go_away() && reason == h2::Reason::NO_ERROR {
        Some(Declined::Connection)
    } else if e.is_reset() && reason == h2::Reason::REFUSED_STREAM {
        Some(Declined::Stream)
    } else {
        None
    }
}

/// The server kept refusing to process the request.
pub(crate) fn declined_repeatedly(last: &ExecutionError) -> ExecutionError {
    ExecutionError::Http(format!(
        "the server declined the request repeatedly without processing it, last with: {last}"
    ))
}

/// The TLS handshake failed.
pub(crate) fn handshake(e: &io::Error) -> ExecutionError {
    if e.kind() == io::ErrorKind::TimedOut {
        return ExecutionError::TimedOut(format!("TLS handshake: {e}"));
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::ClientError;

    #[test]
    fn exhausted_resources_are_not_blamed_on_the_target() {
        let connect = |errno| connect(io::Error::from_raw_os_error(errno));
        assert!(matches!(
            connect(libc::EADDRNOTAVAIL),
            ExecutionError::Client(ClientError::PortsExhausted(_))
        ));
        assert!(matches!(
            connect(libc::EMFILE),
            ExecutionError::Client(ClientError::FdsExhausted(_))
        ));
        assert!(matches!(
            connect(libc::ECONNREFUSED),
            ExecutionError::Connect(_)
        ));
    }
}
