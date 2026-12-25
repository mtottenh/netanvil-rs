//! Certificates for the tests of services and of those who use them, from the code
//! that makes those of a real cluster.

use std::collections::HashMap;
use std::net::TcpStream;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};

use netanvil_serve::{Access, Caller, Credentials, Kind, Mark, Port, Usage};
use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair, SanType};
use rustls::{ClientConnection, ServerConfig, StreamOwned};

use crate::{files, Ca, Dir, Files, Id, Scope};

/// A machine with certificates of all kinds. Its files are gone when it is
/// dropped.
pub struct Machine {
    dir: Dir,
    _tmp: tempfile::TempDir,
}

impl Machine {
    #[allow(clippy::new_without_default, reason = "it makes files")]
    pub fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Dir::at(tmp.path().join("certs"));
        let now = SystemTime::now();
        let ca = Ca::new(Scope::ThisMachine, now).unwrap();
        dir.init(&ca, Kind::ALL, now).unwrap();
        Self { dir, _tmp: tmp }
    }

    pub fn dir(&self) -> &Dir {
        &self.dir
    }

    /// For a service of this kind.
    pub fn access(&self, kind: Kind) -> Access {
        with(self.server(kind))
    }

    /// For a client of this kind that uses services of the kind `server`.
    pub fn client(&self, kind: Kind, server: Kind) -> Credentials {
        let files = self.dir.files(kind);
        files.client(kind, server, SystemTime::now()).unwrap()
    }

    fn server(&self, kind: Kind) -> Arc<ServerConfig> {
        let files = self.dir.files(kind);
        files.server(kind, SystemTime::now()).unwrap()
    }

    /// Somebody with a certificate of this kind and with this name: how they use such
    /// a service, and how it knows them.
    pub fn somebody(&self, port: Port, kind: Kind, name: &str) -> (Credentials, Caller) {
        let name = name.parse().unwrap();
        let mark = Mark { kind, name }.to_string();
        let id = Id::new().unwrap().to_string();
        let files = self.odd(&id, &[&mark], Some(Usage::Client));
        let server = match port {
            Port::Agent => Kind::Agent,
            Port::Test | Port::LeaderServer => Kind::Server,
        };
        let credentials = files.client(kind, server, SystemTime::now()).unwrap();
        let certificate = std::fs::read(files.certificate).unwrap();
        let certificate = pem::parse(certificate).unwrap();
        let caller = Caller::at(port, certificate.contents()).unwrap();
        (credentials, caller)
    }

    /// Same, for those who do not need a connection.
    pub fn caller(&self, port: Port, kind: Kind, name: &str) -> Caller {
        self.somebody(port, kind, name).1
    }

    /// The files of somebody whose certificate has these marks and is for this
    /// usage, if it says so. The CA has really signed it, but with another program:
    /// this one only makes some of them.
    pub fn odd(&self, name: &str, marks: &[&str], usage: Option<Usage>) -> Files {
        let read = |name| std::fs::read_to_string(self.dir.of_ca().join(name)).unwrap();
        let ca_key = KeyPair::from_pem(&read("ca.key")).unwrap();
        let ca = CertificateParams::from_ca_cert_pem(&read("ca.crt")).unwrap();
        let ca = ca.self_signed(&ca_key).unwrap();

        let addresses = ["localhost", "127.0.0.1"].map(String::from);
        let mut params = CertificateParams::new(addresses).unwrap();
        let marks = marks.iter().map(|mark| (*mark).try_into().unwrap());
        params.subject_alt_names.extend(marks.map(SanType::URI));
        params.extended_key_usages = usage
            .map(|usage| match usage {
                Usage::Client => ExtendedKeyUsagePurpose::ClientAuth,
                Usage::Server => ExtendedKeyUsagePurpose::ServerAuth,
            })
            .into_iter()
            .collect();
        let key = KeyPair::generate().unwrap();
        let certificate = params.signed_by(&key, &ca, &ca_key).unwrap();
        let odd = Files {
            trusted: self.dir.trusted(),
            certificate: self.dir.path().join(format!("{name}.crt")),
            key: self.dir.path().join(format!("{name}.key")),
        };
        files::create(&odd.certificate, certificate.pem()).unwrap();
        files::create(&odd.key, key.serialize_pem()).unwrap();
        odd
    }
}

thread_local! {
    static OF_THIS_TEST: Rc<Machine> = Rc::new(Machine::new());
}

/// The machine of the running test, which has a thread of its own. Its files are
/// gone when the test ends.
pub fn machine() -> Rc<Machine> {
    OF_THIS_TEST.with(Rc::clone)
}

fn with(tls: Arc<ServerConfig>) -> Access {
    Access {
        tls,
        allowed_hosts: Vec::new(),
    }
}

/// Everybody in this process, who all trust the same CA. There are no files.
struct Process {
    servers: HashMap<Kind, Arc<ServerConfig>>,
    clients: HashMap<(Kind, Kind), Credentials>,
}

static PROCESS: LazyLock<Process> = LazyLock::new(|| {
    let machine = Machine::new();
    let of = |usage| {
        Kind::ALL
            .iter()
            .copied()
            .filter(move |k| k.usage() == usage)
    };
    let pairs = of(Usage::Client).flat_map(|client| of(Usage::Server).map(move |s| (client, s)));
    Process {
        servers: of(Usage::Server).map(|k| (k, machine.server(k))).collect(),
        clients: pairs.map(|(k, s)| ((k, s), machine.client(k, s))).collect(),
    }
});

/// For a service of this kind in this process.
pub fn access(kind: Kind) -> Access {
    with(PROCESS.servers[&kind].clone())
}

/// For a client of this kind in this process that uses services of the kind
/// `server` in this process.
pub fn client(kind: Kind, server: Kind) -> Credentials {
    PROCESS.clients[&(kind, server)].clone()
}

/// A connection of such a client to a service on this machine. It waits this long
/// for each answer.
pub fn connect(
    addr: &str,
    credentials: Credentials,
    patience: Duration,
) -> StreamOwned<ClientConnection, TcpStream> {
    let stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(patience)).unwrap();
    let name = "localhost".try_into().unwrap();
    let connection = ClientConnection::new(credentials.tls, name).unwrap();
    StreamOwned::new(connection, stream)
}
