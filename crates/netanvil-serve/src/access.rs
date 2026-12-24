//! Who may use a service, and where it listens.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, ToSocketAddrs};
use std::sync::Arc;
use std::time::SystemTime;

use crate::{Kind, Mark, Permission};

/// What a service is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Port {
    /// An agent.
    Agent,
    /// A test that somebody runs and waits for.
    Test,
    /// A leader with a list of tests.
    LeaderServer,
}

impl Port {
    /// Whose certificates count here. All others are of no use, even if the same
    /// CA has signed them.
    const fn kinds(self) -> &'static [Kind] {
        match self {
            // Everybody else goes through a leader, which records it.
            Self::Agent => &[Kind::Leader, Kind::Metrics],
            // A viewer would see the credentials in a test, and a submitter could
            // stop the tests of others. So neither of them counts.
            Self::Test | Self::LeaderServer => &[Kind::Metrics, Kind::Signal, Kind::Operator],
        }
    }

    /// What the owner of a certificate of this kind may do here.
    pub fn permissions(self, kind: Kind) -> &'static [Permission] {
        match self.kinds().contains(&kind) {
            true => kind.permissions(),
            false => &[],
        }
    }
}

/// What a service needs to know its clients. There is none without certificates.
#[derive(Clone)]
pub struct Access {
    /// Asks each client for a certificate of a CA that the service trusts. What the
    /// client may do then depends on the mark in it.
    pub tls: Arc<rustls::ServerConfig>,
    /// Host names of web sites whose pages may use the service.
    pub allowed_hosts: Vec<String>,
}

/// What a client needs to use a service.
#[derive(Clone)]
pub struct Credentials {
    /// Shows the certificate of the client, and knows who is such a service.
    pub tls: Arc<rustls::ClientConfig>,
    /// When that certificate ends.
    pub until: SystemTime,
}

/// What clients can do at a service.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rules {
    pub port: Port,
    /// Nothing but this, whoever they are.
    pub only_metrics: bool,
}

impl Rules {
    fn permissions(self, kind: Kind) -> impl Iterator<Item = Permission> {
        let all = self.port.permissions(kind).iter().copied();
        all.filter(move |p| !self.only_metrics || *p == Permission::ReadMetrics)
    }

    /// Who a client with this certificate is. A CA that the service trusts has
    /// signed it.
    pub fn caller(self, certificate: Option<&[u8]>) -> Caller {
        let certificate = certificate.ok_or_else(|| "a client certificate is required".into());
        let who = certificate.and_then(Mark::of_client);
        let permissions = who.iter().flat_map(|mark| self.permissions(mark.kind));
        Caller {
            permissions: permissions.collect(),
            who,
        }
    }

    /// Why a client may not do something. What it `needed` is unknown if nothing is
    /// there.
    pub fn refusal(self, caller: &Caller, needed: Option<Permission>) -> String {
        let mark = match &caller.who {
            Ok(mark) => mark,
            Err(why) => return why.clone(),
        };
        let may = |kind: &&Kind| {
            let mut permissions = self.permissions(**kind);
            permissions.any(|p| needed.is_none_or(|needed| p == needed))
        };
        let kinds = self.port.kinds().iter().filter(may);
        let kinds: Vec<_> = kinds.map(|kind| kind.as_str()).collect();
        let advice = match kinds[..] {
            // That records what they do.
            _ if kinds.contains(&Kind::Leader.as_str()) => {
                "People use agents through a leader".into()
            }
            [one] => format!("To ask for one: netanvil-cli certs request --as {one}"),
            _ => "To ask for one: netanvil-cli certs request --as KIND".into(),
        };
        format!(
            "this needs a certificate of kind {}, and yours is of kind {} ({}). {advice}",
            kinds.join(" or "),
            mark.kind,
            mark.name
        )
    }
}

/// Who has sent a request, and what it may do here.
#[derive(Debug)]
pub(crate) struct Caller {
    /// Or why nobody knows.
    who: Result<Mark, String>,
    permissions: Vec<Permission>,
}

impl Default for Caller {
    fn default() -> Self {
        Self {
            who: Err("nobody has looked at the certificate".into()),
            permissions: Vec::new(),
        }
    }
}

impl Caller {
    pub fn may(&self, permission: Permission) -> bool {
        self.permissions.contains(&permission)
    }

    /// Whether it may do nothing at all.
    pub fn is_nobody(&self) -> bool {
        self.permissions.is_empty()
    }

    /// Whether it may do more than look at something.
    pub fn can_change(&self) -> bool {
        self.permissions.iter().any(|p| !p.only_reads())
    }
}

/// Listen on an address, given as `port` or `address:port`. A port alone means all
/// interfaces.
pub(crate) fn listen(address: &str) -> io::Result<TcpListener> {
    let addrs = match address.parse::<u16>() {
        Ok(port) => vec![(Ipv4Addr::UNSPECIFIED, port).into()],
        Err(_) => resolve(address)?,
    };
    let listener = TcpListener::bind(&addrs[..])?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn resolve(address: &str) -> io::Result<Vec<SocketAddr>> {
    let error = |e: String| io::Error::new(io::ErrorKind::InvalidInput, format!("{address}: {e}"));
    let addrs = address.to_socket_addrs();
    let addrs: Vec<_> = addrs.map_err(|e| error(e.to_string()))?.collect();
    match addrs.is_empty() {
        true => Err(error("no such address".into())),
        false => Ok(addrs),
    }
}

/// Whether only this machine can use the address.
pub fn is_loopback(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Ca;

    #[test]
    fn a_port_alone_is_for_everybody() {
        let ip = |address| listen(address).unwrap().local_addr().unwrap().ip();
        assert!(ip("0").is_unspecified());
        for local in ["127.0.0.1:0", "localhost:0"] {
            assert!(is_loopback(ip(local)), "{local}");
        }
        for wrong in ["", "x", "70000", "127.0.0.1", ":0"] {
            assert!(listen(wrong).is_err(), "{wrong}");
        }
    }

    const PORTS: [Port; 3] = [Port::Agent, Port::Test, Port::LeaderServer];

    /// What somebody may do at each of `PORTS`.
    fn at_each_port(kind: &str) -> [Vec<Permission>; 3] {
        let ca = Ca::new();
        let mark = format!("netanvil:{kind}:x");
        let certificate = ca.client(&[&mark]).0;
        PORTS.map(|port| {
            let rules = Rules {
                port,
                only_metrics: false,
            };
            rules.caller(Some(certificate.as_ref())).permissions
        })
    }

    /// Written down once more: only these count, and only there.
    #[test]
    fn each_port_has_its_own_clients() {
        use Permission::*;
        let everything = || {
            vec![
                ReadMetrics,
                ReadTests,
                PushSignal,
                SubmitTest,
                ControlAnyTest,
            ]
        };
        for (kind, expected) in [
            ("agent", [vec![], vec![], vec![]]),
            ("server", [vec![], vec![], vec![]]),
            ("leader", [vec![DriveAgent], vec![], vec![]]),
            ("metrics", PORTS.map(|_| vec![ReadMetrics])),
            ("signal", [vec![], vec![PushSignal], vec![PushSignal]]),
            ("operator", [vec![], everything(), everything()]),
            // Not yet.
            ("viewer", [vec![], vec![], vec![]]),
            ("submitter", [vec![], vec![], vec![]]),
        ] {
            assert_eq!(at_each_port(kind), expected, "{kind}");
        }
    }

    #[test]
    fn a_service_for_metrics_has_nothing_else_for_anybody() {
        let ca = Ca::new();
        for port in PORTS {
            for kind in Kind::ALL {
                let rules = Rules {
                    port,
                    only_metrics: true,
                };
                let certificate = ca.client(&[&format!("netanvil:{kind}:x")]).0;
                let caller = rules.caller(Some(certificate.as_ref()));
                let reads = caller.may(Permission::ReadMetrics);
                assert_eq!(caller.is_nobody(), !reads, "{port:?} {kind}");
                assert!(!caller.can_change());
                let expected = match kind {
                    Kind::Metrics => true,
                    Kind::Operator => port != Port::Agent,
                    _ => false,
                };
                assert_eq!(reads, expected, "{port:?} {kind}");
            }
        }
    }

    #[test]
    fn a_refusal_says_whose_certificate_would_do() {
        let ca = Ca::new();
        let refusal = |port, only_metrics, mark: &str, needed| {
            let rules = Rules { port, only_metrics };
            let certificate = ca.client(&[mark]).0;
            rules.refusal(&rules.caller(Some(certificate.as_ref())), needed)
        };
        let see = Some(Permission::ReadMetrics);
        for (said, expected) in [
            (
                refusal(Port::Agent, false, "netanvil:operator:ann", None),
                "kind leader or metrics, and yours is of kind operator (ann). People use agents \
                 through a leader",
            ),
            (
                refusal(Port::Agent, false, "netanvil:leader:l1", see),
                "kind metrics, and yours is of kind leader (l1). To ask for one: netanvil-cli \
                 certs request --as metrics",
            ),
            (
                refusal(Port::Agent, true, "netanvil:leader:l1", None),
                "kind metrics, and yours is of kind leader (l1). To ask for one: netanvil-cli \
                 certs request --as metrics",
            ),
            (
                refusal(Port::Test, false, "netanvil:leader:l1", None),
                "kind metrics or signal or operator, and yours is of kind leader (l1). To ask for \
                 one: netanvil-cli certs request --as KIND",
            ),
            (
                refusal(
                    Port::LeaderServer,
                    false,
                    "netanvil:metrics:p1",
                    Some(Permission::SubmitTest),
                ),
                "kind operator, and yours is of kind metrics (p1). To ask for one: netanvil-cli \
                 certs request --as operator",
            ),
        ] {
            assert_eq!(said, format!("this needs a certificate of {expected}"));
        }
    }
}
