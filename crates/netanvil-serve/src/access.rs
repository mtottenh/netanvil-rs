//! Who may use a service, and from where.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, ToSocketAddrs};
use std::sync::Arc;

use crate::identity::San;
use crate::Token;

/// What a client may do. Each role includes the ones before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Nobody,
    Metrics,
    Control,
}

/// Who may use a service. By default everybody who can reach it, which is only
/// possible on loopback.
#[derive(Clone, Default)]
pub struct Access {
    /// Requires clients to have a certificate of a certain CA.
    pub tls: Option<Arc<rustls::ServerConfig>>,
    /// Host names and IP addresses, one of which has to be in the certificate of
    /// whoever may control the service. Empty: every certificate will do.
    pub trusted_sans: Vec<String>,
    /// Required for control, in addition to a certificate if both are set.
    pub token: Option<Token>,
    /// Enough to read metrics.
    pub metrics_token: Option<Token>,
    /// More names by which clients may address the service.
    pub allowed_hosts: Vec<String>,
    /// Let anybody on the network control the service.
    pub allow_unauthenticated_remote_control: bool,
}

impl Access {
    /// Whether controlling the service takes credentials.
    pub fn is_protected(&self) -> bool {
        self.tls.is_some() || self.token.is_some()
    }

    /// The role of a client with this certificate and token.
    pub(crate) fn role(&self, sans: &[San], token: Option<&str>) -> Role {
        let is = |secret: &Token| token.is_some_and(|given| secret.matches(given));
        let trusted = self.tls.is_none()
            || self.trusted_sans.is_empty()
            || self
                .trusted_sans
                .iter()
                .any(|name| sans.contains(&San::parse(name)));
        if trusted && self.token.as_ref().map_or(true, is) {
            Role::Control
        } else if self.metrics_token.as_ref().is_some_and(is) {
            Role::Metrics
        } else {
            Role::Nobody
        }
    }

    /// Listen on an address, given as `port` or `address:port`. A port alone
    /// means all interfaces if that is safe or explicitly allowed, and loopback
    /// otherwise.
    ///
    /// Fails with [`io::ErrorKind::PermissionDenied`] if somebody else could
    /// control the service then.
    pub fn listen(&self, address: &str) -> io::Result<TcpListener> {
        if let (Some(control), Some(metrics)) = (&self.token, &self.metrics_token) {
            // Whoever reads metrics could control the service.
            if control.matches(metrics.reveal()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the token for metrics must not be the same as the one for control",
                ));
            }
        }
        let may_be_remote = self.is_protected() || self.allow_unauthenticated_remote_control;
        let any = match may_be_remote {
            true => Ipv4Addr::UNSPECIFIED,
            false => Ipv4Addr::LOCALHOST,
        };
        let addrs = resolve(address, any)?;
        if !may_be_remote {
            if let Some(open) = addrs.iter().find(|a| !is_loopback(a.ip())) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing to listen on {open} without authentication"),
                ));
            }
        }
        listen(&addrs)
    }
}

/// Listen for clients that may only read metrics. A port alone means all
/// interfaces.
pub fn listen_for_metrics(address: &str) -> io::Result<TcpListener> {
    listen(&resolve(address, Ipv4Addr::UNSPECIFIED)?)
}

fn resolve(address: &str, any: Ipv4Addr) -> io::Result<Vec<SocketAddr>> {
    if let Ok(port) = address.parse::<u16>() {
        return Ok(vec![(any, port).into()]);
    }
    let error = |e: String| io::Error::new(io::ErrorKind::InvalidInput, format!("{address}: {e}"));
    let addrs: Vec<_> = address
        .to_socket_addrs()
        .map_err(|e| error(e.to_string()))?
        .collect();
    match addrs.is_empty() {
        true => Err(error("no such address".into())),
        false => Ok(addrs),
    }
}

fn listen(addrs: &[SocketAddr]) -> io::Result<TcpListener> {
    let listener = TcpListener::bind(addrs)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Whether only this machine can use the address.
pub fn is_loopback(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(secret: &str) -> Option<Token> {
        Some(Token::new(secret).unwrap())
    }

    fn with_token() -> Access {
        Access {
            token: token("example-for-control"),
            metrics_token: token("example-for-metrics"),
            ..Default::default()
        }
    }

    #[test]
    fn open_services_are_only_for_this_machine() {
        let open = Access::default();
        for address in ["0", "127.0.0.1:0", "localhost:0", "[::1]:0"] {
            // There may be no IPv6.
            match open.listen(address) {
                Ok(listener) => assert!(is_loopback(listener.local_addr().unwrap().ip())),
                Err(e) => assert_ne!(e.kind(), io::ErrorKind::PermissionDenied, "{address}"),
            }
        }
        for address in ["0.0.0.0:0", "[::]:0", "192.0.2.1:0", "[::ffff:192.0.2.1]:0"] {
            let error = open.listen(address).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{address}");
        }
        for address in ["", "x", "70000", "127.0.0.1"] {
            assert!(open.listen(address).is_err(), "{address}");
        }
    }

    #[test]
    fn protected_and_explicitly_open_services_are_for_everybody() {
        let everybody = |access: Access, address| {
            let addr = access.listen(address).unwrap().local_addr().unwrap();
            addr.ip().is_unspecified()
        };
        assert!(everybody(with_token(), "0"));
        assert!(everybody(with_token(), "0.0.0.0:0"));
        let forced = Access {
            allow_unauthenticated_remote_control: true,
            ..Default::default()
        };
        assert!(everybody(forced.clone(), "0.0.0.0:0"));
        assert!(everybody(forced, "0"));
        // Enough for metrics is not enough for control.
        let metrics_only = Access {
            token: None,
            ..with_token()
        };
        assert!(metrics_only.listen("0.0.0.0:0").is_err());
    }

    #[test]
    fn one_token_cannot_be_for_both() {
        let same = Access {
            metrics_token: token("example-for-control"),
            ..with_token()
        };
        let error = same.listen("127.0.0.1:0").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn each_token_gives_its_role() {
        let access = with_token();
        let role = |token| access.role(&[], token);
        assert_eq!(role(Some("example-for-control")), Role::Control);
        assert_eq!(role(Some("example-for-metrics")), Role::Metrics);
        assert_eq!(role(Some("example-for-nothing")), Role::Nobody);
        assert_eq!(role(None), Role::Nobody);
        assert_eq!(Access::default().role(&[], None), Role::Control);
    }
}
