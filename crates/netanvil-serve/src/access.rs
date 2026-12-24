//! Who may use a service, and from where.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, ToSocketAddrs};
use std::sync::Arc;

use crate::identity::San;
use crate::{Kind, Permission, Token};

/// What a service is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Port {
    /// An agent.
    Agent,
    /// The API of a test, or of a leader with all its tests.
    Api,
    /// Nothing but metrics.
    Metrics,
}

impl Port {
    /// Whom the credentials for control stand for.
    const fn control(self) -> Caller {
        Caller::of(match self {
            // They are good for its metrics as well.
            Self::Agent => &[Kind::Leader, Kind::Metrics],
            Self::Api => &[Kind::Operator],
            Self::Metrics => &[Kind::Metrics],
        })
    }
}

/// Who has sent a request, as far as its credentials tell. By default nobody.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Caller(&'static [Kind]);

impl Caller {
    pub const fn of(kinds: &'static [Kind]) -> Self {
        Self(kinds)
    }

    fn permissions(self) -> impl Iterator<Item = Permission> {
        self.0.iter().flat_map(|kind| kind.permissions()).copied()
    }

    pub fn may(self, permission: Permission) -> bool {
        self.permissions().any(|p| p == permission)
    }

    /// Whether it may do nothing at all.
    pub fn is_nobody(self) -> bool {
        self.permissions().next().is_none()
    }

    /// Whether it may do more than look at something.
    pub fn can_change(self) -> bool {
        self.permissions().any(|p| !p.only_reads())
    }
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

    /// Whom a client with this certificate and token stands for at a port.
    pub(crate) fn caller(&self, port: Port, sans: &[San], token: Option<&str>) -> Caller {
        let is = |secret: &Token| token.is_some_and(|given| secret.matches(given));
        let trusted = self.tls.is_none()
            || self.trusted_sans.is_empty()
            || self
                .trusted_sans
                .iter()
                .any(|name| sans.contains(&San::parse(name)));
        if trusted && self.token.as_ref().is_none_or(is) {
            port.control()
        } else if self.metrics_token.as_ref().is_some_and(is) {
            Caller::of(&[Kind::Metrics])
        } else {
            Caller::default()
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
    fn each_token_stands_for_somebody() {
        let access = with_token();
        for (port, control) in [
            (Port::Agent, &[Kind::Leader, Kind::Metrics][..]),
            (Port::Api, &[Kind::Operator]),
            (Port::Metrics, &[Kind::Metrics]),
        ] {
            let caller = |token| access.caller(port, &[], token);
            assert_eq!(caller(Some("example-for-control")), Caller::of(control));
            let metrics = Caller::of(&[Kind::Metrics]);
            assert_eq!(caller(Some("example-for-metrics")), metrics);
            for wrong in [None, Some("example-for-nothing")] {
                assert!(caller(wrong).is_nobody());
            }
            let open = Access::default().caller(port, &[], None);
            assert_eq!(open, Caller::of(control));
        }
    }

    /// Whoever controls one of them cannot do the same with the other.
    #[test]
    fn a_caller_has_the_permissions_of_its_kinds() {
        let (agent, api) = (Port::Agent.control(), Port::Api.control());
        for (permission, by_agent, by_api) in [
            (Permission::ReadMetrics, true, true),
            (Permission::ReadTests, false, true),
            (Permission::PushSignal, false, true),
            (Permission::SubmitTest, false, true),
            (Permission::ControlAnyTest, false, true),
            (Permission::DriveAgent, true, false),
        ] {
            assert_eq!(agent.may(permission), by_agent, "{permission:?}");
            assert_eq!(api.may(permission), by_api, "{permission:?}");
            assert!(!Caller::default().may(permission));
        }
        // The certificate of a server is good for no request.
        assert!(Caller::of(&[Kind::Agent, Kind::Server]).is_nobody());
        assert!(agent.can_change() && api.can_change());
        assert!(!Caller::of(&[Kind::Metrics, Kind::Viewer]).can_change());
    }
}
