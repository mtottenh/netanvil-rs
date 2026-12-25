//! Classification of OS errors.

use std::io;

use netanvil_types::{ClientError, ExecutionError, MORE_FILES};

/// Limits of this machine, as opposed to anything the target did.
fn client_limit(e: &io::Error) -> Option<ClientError> {
    match e.raw_os_error()? {
        libc::EADDRNOTAVAIL | libc::EADDRINUSE => Some(ClientError::PortsExhausted(e.to_string())),
        libc::EMFILE => Some(ClientError::FdsExhausted(format!("{e}. {MORE_FILES}"))),
        // That of the whole machine.
        libc::ENFILE => Some(ClientError::FdsExhausted(e.to_string())),
        libc::EMSGSIZE => Some(ClientError::InvalidRequest(e.to_string())),
        _ => None,
    }
}

/// The kernel gave up waiting for the target. That is different from a refusal:
/// the target is slow, or out of reach.
fn is_timeout(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::TimedOut
}

/// Classify an error from creating, binding or connecting a socket.
pub fn classify_connect(e: io::Error) -> ExecutionError {
    match client_limit(&e) {
        Some(limit) => limit.into(),
        None if is_timeout(&e) => ExecutionError::TimedOut(format!("connect: {e}")),
        None => ExecutionError::Connect(e.to_string()),
    }
}

/// Classify an error from I/O on an established connection. `what` names the
/// operation, e.g. `"write"`.
pub fn classify_io(what: &str, e: io::Error) -> ExecutionError {
    match client_limit(&e) {
        Some(limit) => limit.into(),
        None if is_timeout(&e) => ExecutionError::TimedOut(format!("{what}: {e}")),
        None => ExecutionError::Protocol(format!("{what}: {e}")),
    }
}

/// The request cannot be sent as specified.
pub fn invalid_request(why: impl Into<String>) -> ExecutionError {
    ClientError::InvalidRequest(why.into()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_limits_are_distinct_from_target_failures() {
        let connect = |errno| classify_connect(io::Error::from_raw_os_error(errno));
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

    /// People see the first error of a kind, at most 200 characters.
    #[test]
    fn a_lack_of_files_comes_with_advice() {
        let says = |errno| classify_connect(io::Error::from_raw_os_error(errno)).to_string();
        let error = says(libc::EMFILE);
        assert!(error.contains("Too many open files"), "{error}");
        assert!(
            error.ends_with(MORE_FILES)
                && error.len() <= netanvil_types::failure::MAX_MESSAGE_CHARS
        );
        assert!(!says(libc::ENFILE).contains(MORE_FILES), "of the machine");
    }

    #[test]
    fn a_target_that_does_not_react_did_not_refuse() {
        let error = || io::Error::from_raw_os_error(libc::ETIMEDOUT);
        assert!(classify_connect(error()).is_timeout());
        assert!(classify_io("write", error()).is_timeout());
    }

    #[test]
    fn io_errors_on_a_connection_count_as_sent() {
        let e = classify_io("read", io::Error::from_raw_os_error(libc::ECONNRESET));
        assert!(matches!(&e, ExecutionError::Protocol(m) if m.starts_with("read: ")));
    }
}
