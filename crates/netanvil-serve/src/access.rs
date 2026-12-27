//! Who may use a service, and where it listens.

use std::future::{ready, Future};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::StatusCode;
use rustls::pki_types::CertificateDer;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::guard::Peer;
use crate::limits::Holder;
use crate::{Kind, Mark, Name, Permission, Refused, Serial, Service};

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
    pub const ALL: [Self; 3] = [Self::Agent, Self::Test, Self::LeaderServer];

    /// Whether its clients get their certificates by logging in there. Then the CA of the
    /// cluster signs nothing for them.
    pub const fn has_users(self) -> bool {
        match self {
            Self::LeaderServer => true,
            Self::Agent | Self::Test => false,
        }
    }

    /// Whose certificates count here. All others are of no use, even if the same
    /// CA has signed them.
    const fn kinds(self) -> &'static [Kind] {
        match self {
            // Everybody else goes through a leader.
            Self::Agent => &[Kind::Leader, Kind::Metrics],
            // Nobody can submit anything here.
            Self::Test => &[Kind::Metrics, Kind::Viewer, Kind::Signal, Kind::Operator],
            Self::LeaderServer => &[
                Kind::Metrics,
                Kind::Viewer,
                Kind::Signal,
                Kind::Submitter,
                Kind::Operator,
            ],
        }
    }

    /// What there is to do here. Nobody can do anything else.
    const fn offers(self) -> &'static [Permission] {
        use Permission::*;
        match self {
            Self::Agent => &[ReadMetrics, DriveAgent],
            Self::Test => &[ReadMetrics, ReadTests, PushSignal, ControlAnyTest],
            Self::LeaderServer => &[
                ReadMetrics,
                ReadTests,
                PushSignal,
                SubmitTest,
                SubmitPlugin,
                ControlOwnTests,
                ControlAnyTest,
            ],
        }
    }

    /// What the owner of a certificate of this kind may do here.
    pub fn permissions(self, kind: Kind) -> Vec<Permission> {
        let mut permissions = kind.permissions().to_vec();
        let counts = self.kinds().contains(&kind);
        permissions.retain(|permission| counts && self.offers().contains(permission));
        permissions
    }
}

/// What a service needs to know its clients. There is none without certificates.
#[derive(Clone)]
pub struct Access {
    pub tls: Arc<dyn ServerTls>,
    /// Host names of web sites whose pages may use the service.
    pub allowed_hosts: Vec<String>,
}

/// What somebody has shown at the beginning of a connection: a certificate, and those
/// between it and a CA.
pub type Certificates = Arc<[CertificateDer<'static>]>;

/// The certificate of a service, and the CAs whose clients it talks to. All of it can
/// change while the service runs.
pub trait ServerTls: Send + Sync {
    /// What the certificate of the service says that it is.
    fn kind(&self) -> Kind;

    /// For a new connection. It asks the client for a certificate, and there is no
    /// connection without a good one. What the client may do then depends on the mark
    /// in it.
    fn config(&self) -> Arc<rustls::ServerConfig>;

    /// Whether nobody looks at the files of the service any more because of an error in the
    /// program. Then it refuses everybody until it is started again.
    fn needs_restart(&self) -> bool;

    /// Whether the certificates that a client has shown at the beginning of its
    /// connection are still good, or the answer that says why not. This is asked for each
    /// request.
    fn check(&self, certificates: &[CertificateDer<'static>]) -> Result<(), Refused>;

    /// Read everything that [`check`](Self::check) goes by, which else happens from time to
    /// time. This comes before somebody begins what goes on without him, and [again](Look)
    /// when that is stored. Nobody else waits for it. An error is the answer to the client.
    ///
    /// Whoever has another way to end that needs nothing here.
    fn look(&self) -> Pin<Box<dyn Future<Output = Result<(), Refused>> + Send + '_>> {
        Box::pin(ready(Ok(())))
    }

    /// The ID of the user who has got this certificate by logging in here. `None` is one
    /// that somebody has signed in another way. It never changes for a certificate.
    fn user(&self, certificate: &CertificateDer<'static>) -> Option<String>;

    /// When the certificate of the service ends.
    fn until(&self) -> SystemTime;

    /// The newest list of revoked certificates of each CA that the service trusts, and of
    /// each CA between those and the certificate of a client, who has shown all of them.
    /// This and everything below is for agents, and others need not have it.
    fn revocation_lists(&self, _client: &[CertificateDer<'static>]) -> Vec<RevocationList> {
        Vec::new()
    }

    /// Refuse the certificates in these lists from now on, given in PEM form, if one of
    /// these CAs has signed them. Older ones than the present change nothing, and neither
    /// do those of other CAs. It does not matter which client has brought them.
    fn take_lists(&self, _lists: &str, _client: &[CertificateDer<'static>]) -> Result<(), String> {
        Err("this service only takes lists of revoked certificates from its own files".into())
    }

    /// Whether the service may run code of its clients. An error says why not: if that
    /// code broke out, it would find something that is worth more than the service.
    fn may_run_code(&self) -> Result<(), String> {
        Err("this service does not run code of its clients".into())
    }
}

/// The newest list of revoked certificates of a CA. Two of them are the same if all of
/// this is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevocationList {
    /// The name of the CA.
    pub ca: String,
    /// Each list of a CA has a higher one than the list before. Without a list, whatever
    /// the CA has revoked still counts.
    pub number: Option<String>,
    /// When the CA has signed the list, see [`timestamp`](crate::timestamp).
    pub issued: Option<String>,
}

/// The certificate of a client, and the services that it believes. All of it can
/// change while they are in use.
pub trait ClientTls: Send + Sync {
    /// For a new connection. As soon as this is another one than before, something is
    /// not good any more or has been replaced. Connections with the one before must
    /// not be used then.
    fn config(&self) -> Arc<rustls::ClientConfig>;

    /// Whether nobody looks at the files of the client any more because of an error in the
    /// program. Then it can start nothing until it is started again.
    fn needs_restart(&self) -> bool;

    /// When the certificate of the client ends.
    fn until(&self) -> SystemTime;

    /// By the clock that decides whether something has ended.
    fn now(&self) -> SystemTime;

    /// Whether the certificate of the client is still good after this time. An error
    /// says how to get one that is. If no certificate can last that long, there is
    /// only something to know, such as when to replace it.
    fn lasts(&self, time: Duration) -> Result<Option<String>, String>;

    /// The same about the certificate of a service, given as DER.
    fn server_lasts(&self, certificate: &[u8], time: Duration) -> Result<Option<String>, String>;

    /// When the certificate of a service ends, given as DER.
    fn server_until(&self, certificate: &[u8]) -> Result<SystemTime, String>;

    /// Who the client is for a service.
    fn name(&self) -> Name;

    /// The newest list of revoked certificates of each CA that the client trusts, and of
    /// those between them and its own certificate. Also all of these lists in PEM form.
    fn revocation_lists(&self) -> (Vec<RevocationList>, String);
}

/// What clients can do at a service.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rules {
    pub port: Port,
    /// If this is there, nobody can do anything else.
    pub only: Option<Permission>,
}

impl Rules {
    fn permissions(self, kind: Kind) -> impl Iterator<Item = Permission> {
        let all = self.port.permissions(kind).into_iter();
        all.filter(move |p| self.only.is_none_or(|only| *p == only))
    }

    /// Who has opened this connection with these certificates. The first one is that of
    /// the client, and a CA that the service trusts has signed it.
    pub fn client(self, address: SocketAddr, certificates: Certificates) -> Client {
        Client {
            address,
            serial: certificates.first().and_then(|der| Serial::read(der).ok()),
            caller: Caller::with(self, certificates.clone()),
            certificates,
        }
    }
}

/// Whoever is at the other end of a connection.
#[derive(Debug)]
pub(crate) struct Client {
    pub address: SocketAddr,
    /// Or why nobody knows who that is.
    pub caller: Result<Caller, String>,
    /// That of the certificate, also if it does not say whose it is.
    pub serial: Option<Serial>,
    pub certificates: Certificates,
}

impl Client {
    /// It has logged in as the user with this ID.
    pub fn of_user(mut self, user: Option<String>) -> Self {
        if let Ok(caller) = &mut self.caller {
            caller.who.user = user;
        }
        self
    }

    pub fn may(&self, permission: Permission) -> bool {
        self.can(|p| p == permission)
    }

    /// Whether it may do nothing at all.
    pub fn is_nobody(&self) -> bool {
        !self.can(|_| true)
    }

    /// Whether it may do more than look at something.
    pub fn can_change(&self) -> bool {
        self.can(|p| !p.only_reads())
    }

    /// Who takes a place with this connection. Somebody who may do nothing here takes none
    /// from others.
    pub fn holder(&self) -> Option<Holder> {
        let caller = self.caller.as_ref().ok().filter(|_| !self.is_nobody())?;
        let Who { user, serial, .. } = &caller.who;
        Some(Holder {
            // Whoever can log in gets as many certificates as he likes.
            id: user.clone().unwrap_or_else(|| serial.to_string()),
            comes_first: self.can(Permission::controls_everything),
        })
    }

    fn can(&self, is_that: impl Fn(Permission) -> bool) -> bool {
        let mut permissions = self.caller.iter().flat_map(Caller::permissions);
        permissions.any(is_that)
    }

    /// Why it may not do something. What it `needed` is unknown if nothing is
    /// there.
    pub fn refusal(&self, needed: Option<Permission>) -> String {
        match &self.caller {
            Ok(caller) => caller.refusal(needed),
            Err(why) => why.clone(),
        }
    }
}

/// Somebody, as records name them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Who {
    /// What the certificate says.
    #[schema(value_type = String)]
    pub name: Name,
    /// The ID in the list of users, as `netanvil-cli users list` shows it, if that
    /// certificate comes from a login. Whoever gets the same name later has another ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// The number of that certificate.
    #[schema(value_type = String)]
    pub serial: Serial,
}

/// Whom a limit for one person is about. That has to count for all their certificates.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Person {
    /// By the ID in the list of users.
    User(String),
    /// Without such a list.
    Named(Name),
}

impl Person {
    /// With the ID of the user, if there is a list of them.
    pub fn new(user: Option<&String>, name: &Name) -> Self {
        match user {
            Some(id) => Self::User(id.clone()),
            None => Self::Named(name.clone()),
        }
    }
}

impl Who {
    pub(crate) fn person(&self) -> Person {
        Person::new(self.user.as_ref(), &self.name)
    }

    /// Whether that is the same person or program, maybe with a newer certificate. The
    /// name says that only as long as there is no list of users.
    pub fn is(&self, other: &Self) -> bool {
        self.person() == other.person()
    }
}

/// Which permission a request needs. What its route needs is the least: a handler
/// can ask for another one, which depends on the test for example. The last one is
/// what the record of the request shows.
#[derive(Debug, Clone, Default)]
pub(crate) struct Needed(Arc<Mutex<Option<Permission>>>);

impl Needed {
    pub fn new(permission: Option<Permission>) -> Self {
        Self(Arc::new(Mutex::new(permission)))
    }

    pub fn get(&self) -> Option<Permission> {
        *self.0.lock().unwrap()
    }

    fn set(&self, permission: Permission) {
        *self.0.lock().unwrap() = Some(permission);
    }
}

/// Somebody who has proven who they are, and what they may do at this service. A
/// handler that needs to know takes it as an argument. Only the service itself makes
/// one, from the certificate of a connection.
#[derive(Debug, Clone)]
pub struct Caller {
    who: Who,
    certificates: Certificates,
    kind: Kind,
    rules: Rules,
    needed: Needed,
}

impl Caller {
    /// Somebody with these certificates, without a connection.
    #[cfg(any(test, feature = "testing"))]
    pub fn at(port: Port, certificates: Certificates) -> Result<Self, String> {
        Self::with(Rules { port, only: None }, certificates)
    }

    /// The same after a login as the user with this ID.
    #[cfg(any(test, feature = "testing"))]
    pub fn of_user(mut self, id: &str) -> Self {
        self.who.user = Some(id.into());
        self
    }

    fn with(rules: Rules, certificates: Certificates) -> Result<Self, String> {
        let certificate = certificates.first();
        let certificate = certificate.ok_or("a client certificate is required")?;
        let Mark { kind, name } = Mark::of_client(certificate)?;
        let serial = Serial::read(certificate)?;
        let user = None;
        Ok(Self {
            who: Who { name, user, serial },
            certificates,
            kind,
            rules,
            needed: Needed::default(),
        })
    }

    pub fn who(&self) -> &Who {
        &self.who
    }

    /// For [`ServerTls::check`], if something of this caller lasts longer than the request:
    /// it should not outlast the certificate.
    pub fn certificates(&self) -> &Certificates {
        &self.certificates
    }

    pub(crate) fn kind(&self) -> Kind {
        self.kind
    }

    pub fn may(&self, permission: Permission) -> bool {
        self.permissions().any(|p| p == permission)
    }

    /// Whether it may do this, or the answer that says why not. For what this
    /// request asks for: [`may`](Self::may) is for everything else.
    pub fn require(&self, permission: Permission) -> Result<(), Refused> {
        self.needed.set(permission);
        match self.may(permission) {
            true => Ok(()),
            false => {
                let why = self.refusal(Some(permission));
                Err(Refused::new(StatusCode::FORBIDDEN, why))
            }
        }
    }

    fn permissions(&self) -> impl Iterator<Item = Permission> {
        self.rules.permissions(self.kind)
    }

    fn refusal(&self, needed: Option<Permission>) -> String {
        let rules = self.rules;
        let may = |kind: &&Kind| {
            let mut permissions = rules.permissions(**kind);
            permissions.any(|p| needed.is_none_or(|needed| p == needed))
        };
        let kinds = rules.port.kinds().iter().filter(may);
        let kinds: Vec<_> = kinds.map(|kind| kind.as_str()).collect();
        if let (Some(needed), []) = (needed, &kinds[..]) {
            return format!("nobody can {} here", needed.what_for());
        }
        let advice = match kinds[..] {
            // Nobody should ask for the certificate of a leader to do its work by hand.
            _ if kinds.contains(&Kind::Leader.as_str()) => {
                "People use agents through a leader".into()
            }
            _ if rules.port.has_users() => {
                "The administrator of this leader can change that: netanvil-cli users set".into()
            }
            [one] => format!("To ask for one: netanvil-cli certs request --as {one}"),
            _ => "To ask for one: netanvil-cli certs request --as KIND".into(),
        };
        let what = match needed {
            Some(needed) => format!("to {} you need", needed.what_for()),
            None => "this needs".into(),
        };
        format!(
            "{what} a certificate of kind {}, and yours is of kind {} ({}). {advice}",
            kinds.join(" or "),
            self.kind,
            self.who.name
        )
    }
}

/// For a handler that begins something which goes on without its client: whether the client
/// may still do that. The guard has asked for it before, but whoever has taken the permission
/// away since then may also have looked already for what the client has begun.
pub struct Look(Peer);

impl Look {
    /// To be called when others can find what was begun. If this is an error, it has to go
    /// again. See [`ServerTls::look`].
    pub async fn again(&self) -> Result<(), Refused> {
        self.0.look_and_check().await
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Look {
    type Rejection = Refused;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Refused> {
        let peer = parts.extensions.get::<Peer>().cloned();
        peer.map(Self).ok_or_else(Refused::unknown_client)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = Refused;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Refused> {
        let peer = parts.extensions.get::<Peer>();
        let needed = parts.extensions.get::<Needed>();
        let (Some(peer), Some(needed)) = (peer, needed) else {
            return Err(Refused::unknown_client());
        };
        match peer.client.caller.clone() {
            Ok(caller) => Ok(Self {
                needed: needed.clone(),
                ..caller
            }),
            Err(why) => Err(Refused::new(StatusCode::FORBIDDEN, why)),
        }
    }
}

/// From where the client of a request has connected. A handler that needs to know takes
/// it as an argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientAddress(pub IpAddr);

impl<S: Send + Sync> FromRequestParts<S> for ClientAddress {
    type Rejection = Refused;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Refused> {
        let peer = parts.extensions.get::<Peer>();
        let peer = peer.ok_or_else(Refused::unknown_client)?;
        Ok(Self(peer.client.address.ip().to_canonical()))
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
    // The standard library lets 128 wait.
    let waiting = Service::WAITING_CONNECTIONS as libc::c_int;
    // SAFETY: it only gets numbers, and the descriptor is open as long as the listener is there.
    if unsafe { libc::listen(listener.as_raw_fd(), waiting) } != 0 {
        return Err(io::Error::last_os_error());
    }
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
    use std::net::TcpStream;

    use super::*;
    use crate::tests::Ca;

    /// The system ignores those for whom there is no room, so they try again until their own
    /// time is over.
    #[test]
    fn many_can_wait_until_they_are_accepted() {
        let listener = listen("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connect = |_| TcpStream::connect_timeout(&addr, Duration::from_secs(10));
        let waiting: Result<Vec<_>, _> = (0..500).map(connect).collect();
        waiting.unwrap();
    }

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

    const ADDRESS: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1);

    /// What somebody may do at each port.
    fn at_each_port(kind: &str) -> [Vec<Permission>; 3] {
        let ca = Ca::new();
        let mark = format!("netanvil:{kind}:x");
        let certificate = ca.client(&[&mark]).0;
        Port::ALL.map(|port| {
            let caller = Caller::at(port, [certificate.clone()].into()).ok();
            caller.iter().flat_map(Caller::permissions).collect()
        })
    }

    /// Written down once more: only these count, and only there.
    #[test]
    fn each_port_has_its_own_clients() {
        use Permission::*;
        // Nobody can submit anything to a test.
        let everything_of_a_test = vec![ReadMetrics, ReadTests, PushSignal, ControlAnyTest];
        let everything = vec![
            ReadMetrics,
            ReadTests,
            PushSignal,
            SubmitTest,
            SubmitPlugin,
            ControlOwnTests,
            ControlAnyTest,
        ];
        let look = || vec![ReadMetrics, ReadTests];
        let own = vec![ReadMetrics, ReadTests, SubmitTest, ControlOwnTests];
        for (kind, expected) in [
            ("agent", [vec![], vec![], vec![]]),
            ("server", [vec![], vec![], vec![]]),
            ("leader", [vec![DriveAgent], vec![], vec![]]),
            ("metrics", Port::ALL.map(|_| vec![ReadMetrics])),
            ("signal", [vec![], vec![PushSignal], vec![PushSignal]]),
            ("operator", [vec![], everything_of_a_test, everything]),
            ("viewer", [vec![], look(), look()]),
            ("submitter", [vec![], vec![], own]),
        ] {
            assert_eq!(at_each_port(kind), expected, "{kind}");
        }
    }

    #[test]
    fn a_service_for_metrics_has_nothing_else_for_anybody() {
        let ca = Ca::new();
        for port in Port::ALL {
            for kind in Kind::ALL {
                let rules = Rules {
                    port,
                    only: Some(Permission::ReadMetrics),
                };
                let certificate = ca.client(&[&format!("netanvil:{kind}:x")]).0;
                let client = rules.client(ADDRESS, [certificate].into());
                let reads = client.may(Permission::ReadMetrics);
                assert_eq!(client.is_nobody(), !reads, "{port:?} {kind}");
                assert!(!client.can_change());
                assert!(client.holder().is_none_or(|holder| !holder.comes_first));
                let expected = match kind {
                    Kind::Metrics => true,
                    Kind::Viewer | Kind::Operator => port != Port::Agent,
                    Kind::Submitter => port == Port::LeaderServer,
                    _ => false,
                };
                assert_eq!(reads, expected, "{port:?} {kind}");
            }
        }
    }

    #[test]
    fn a_refusal_says_whose_certificate_would_do() {
        let ca = Ca::new();
        let refusal = |port, only, mark: &str, needed| {
            let rules = Rules { port, only };
            let certificate = ca.client(&[mark]).0;
            rules.client(ADDRESS, [certificate].into()).refusal(needed)
        };
        let see = Some(Permission::ReadMetrics);
        for (said, expected) in [
            (
                refusal(Port::Agent, None, "netanvil:operator:ann", None),
                "this needs a certificate of kind leader or metrics, and yours is of kind operator \
                 (ann). People use agents through a leader",
            ),
            (
                refusal(Port::Agent, None, "netanvil:leader:l1", see),
                "to read metrics you need a certificate of kind metrics, and yours is of kind \
                 leader (l1). To ask for one: netanvil-cli certs request --as metrics",
            ),
            (
                refusal(Port::Agent, see, "netanvil:leader:l1", None),
                "this needs a certificate of kind metrics, and yours is of kind leader (l1). To \
                 ask for one: netanvil-cli certs request --as metrics",
            ),
            (
                refusal(Port::Test, None, "netanvil:leader:l1", None),
                "this needs a certificate of kind metrics or viewer or signal or operator, and \
                 yours is of kind leader (l1). To ask for one: netanvil-cli certs request --as KIND",
            ),
            (
                refusal(
                    Port::LeaderServer,
                    None,
                    "netanvil:submitter:ci",
                    Some(Permission::SubmitPlugin),
                ),
                "to submit plugins that all agents then run you need a certificate of kind \
                 operator, and yours is of kind submitter (ci). The administrator of this leader \
                 can change that: netanvil-cli users set",
            ),
            (
                refusal(
                    Port::LeaderServer,
                    None,
                    "netanvil:metrics:p1",
                    Some(Permission::SubmitTest),
                ),
                "to submit tests you need a certificate of kind submitter or operator, and yours \
                 is of kind metrics (p1). The administrator of this leader can change that: \
                 netanvil-cli users set",
            ),
        ] {
            assert_eq!(said, expected);
        }
    }
}
