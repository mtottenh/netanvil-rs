//! Certificates for the tests of services and of those who use them, from the code
//! that makes those of a real cluster.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};

use netanvil_serve::{Access, Caller, ClientTls, Kind, Mark, Port, Serial, Usage};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, CertificateRevocationListParams, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyPair, RevokedCertParams, SanType, SerialNumber,
};
use rustls::{ClientConnection, StreamOwned};

use crate::beside::Elsewhere;
use crate::{files, Ca, ClientFiles, Clock, Dir, Files, Id, Lifetime, Scope, ServerFiles};

/// A CA of which a test has the key.
pub struct OpenCa {
    certificate: Certificate,
    key: KeyPair,
    /// What is shown with each certificate, unless everybody has this CA in a file.
    chain: String,
}

impl OpenCa {
    /// Its list with this number, in which these certificates are.
    pub fn list(&self, number: u64, revoked: &[Serial]) -> String {
        let now = SystemTime::now();
        let revoked = revoked.iter().map(|serial| RevokedCertParams {
            serial_number: SerialNumber::from_slice(serial.as_bytes()),
            revocation_time: now.into(),
            reason_code: None,
            invalidity_date: None,
        });
        let list = CertificateRevocationListParams {
            this_update: now.into(),
            next_update: (now + Lifetime::longest(Kind::Agent).as_duration()).into(),
            crl_number: number.into(),
            issuing_distribution_point: None,
            revoked_certs: revoked.collect(),
            key_identifier_method: self.certificate.params().key_identifier_method.clone(),
        };
        let list = list.signed_by(&self.certificate, &self.key).unwrap();
        list.pem().unwrap()
    }
}

/// A machine with certificates of all kinds. Its files are gone when it is
/// dropped.
pub struct Machine {
    dir: Dir,
    /// How many seconds its clock is ahead.
    ahead: Arc<AtomicU64>,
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
        Self {
            dir,
            ahead: Arc::default(),
            _tmp: tmp,
        }
    }

    pub fn dir(&self) -> &Dir {
        &self.dir
    }

    /// That of this machine, which only a test turns.
    pub fn clock(&self) -> Clock {
        let ahead = self.ahead.clone();
        Clock::new(move || SystemTime::now() + Duration::from_secs(ahead.load(Ordering::Relaxed)))
    }

    pub fn now(&self) -> SystemTime {
        self.clock().now()
    }

    /// Let this time pass, for everything on this machine.
    pub fn wait(&self, time: Duration) {
        self.ahead.fetch_add(time.as_secs(), Ordering::Relaxed);
    }

    /// For a service of this kind.
    pub fn access(&self, kind: Kind) -> Access {
        with(self.server(kind))
    }

    /// For a client of this kind that uses services of the kind `server`.
    pub fn client(&self, kind: Kind, server: Kind) -> Arc<ClientFiles> {
        let files = self.dir.files(kind);
        files.client(kind, server, self.clock()).unwrap()
    }

    pub fn server(&self, kind: Kind) -> Arc<ServerFiles> {
        self.server_beside(kind, &[])
    }

    /// The same if there are other certificates in these directories.
    pub fn server_beside(&self, kind: Kind, others: &[&Dir]) -> Arc<ServerFiles> {
        let files = self.dir.files(kind);
        let elsewhere = Elsewhere {
            dirs: others.iter().copied().cloned().collect(),
            users: None,
        };
        files.server_beside(kind, self.clock(), elsewhere).unwrap()
    }

    /// Let the CA of this machine take back the certificate of this kind. Whoever uses
    /// it learns that with the next look at the files.
    pub fn revoke(&self, kind: Kind) {
        let certificate = std::fs::read(self.dir.certificate(kind)).unwrap();
        let certificate = pem::parse(certificate).unwrap();
        let serial = Serial::read(certificate.contents()).unwrap();
        let ca = self.dir.ca().unwrap();
        self.dir.revoke(&ca, &[serial], self.now()).unwrap();
    }

    /// Give this machine another certificate of this kind, with a new key.
    pub fn renew(&self, kind: Kind, lifetime: Option<Lifetime>) {
        let ca = self.dir.ca().unwrap();
        let renewed = self.dir.renew_here(&ca, kind, lifetime, self.now());
        renewed.unwrap();
    }

    /// Somebody with a certificate of this kind and with this name: how they use such
    /// a service, and how it knows them.
    pub fn somebody(&self, port: Port, kind: Kind, name: &str) -> (Arc<ClientFiles>, Caller) {
        self.somebody_of(&self.ca(), port, kind, name)
    }

    /// The same with a certificate from this CA.
    pub fn somebody_of(
        &self,
        ca: &OpenCa,
        port: Port,
        kind: Kind,
        name: &str,
    ) -> (Arc<ClientFiles>, Caller) {
        let name = name.parse().unwrap();
        let mark = Mark { kind, name }.to_string();
        let id = Id::new().unwrap().to_string();
        let files = self.odd_of(ca, &id, &[&mark], Some(Usage::Client));
        let server = match port {
            Port::Agent => Kind::Agent,
            Port::Test | Port::LeaderServer => Kind::Server,
        };
        let client = files.client(kind, server, self.clock()).unwrap();
        let certificate = std::fs::read(files.certificate).unwrap();
        let certificate = pem::parse(certificate).unwrap();
        let certificate = certificate.into_contents().into();
        let caller = Caller::at(port, [certificate].into()).unwrap();
        (client, caller)
    }

    /// Same, for those who do not need a connection.
    pub fn caller(&self, port: Port, kind: Kind, name: &str) -> Caller {
        self.somebody(port, kind, name).1
    }

    /// The files of somebody whose certificate has these marks and is for this
    /// usage, if it says so. The CA has really signed it, but with another program:
    /// this one only makes some of them.
    pub fn odd(&self, name: &str, marks: &[&str], usage: Option<Usage>) -> Files {
        self.odd_of(&self.ca(), name, marks, usage)
    }

    /// The one that everybody trusts.
    fn ca(&self) -> OpenCa {
        let read = |name| std::fs::read_to_string(self.dir.of_ca().join(name)).unwrap();
        let key = KeyPair::from_pem(&read("ca.key")).unwrap();
        let ca = CertificateParams::from_ca_cert_pem(&read("ca.crt")).unwrap();
        OpenCa {
            certificate: ca.self_signed(&key).unwrap(),
            key,
            chain: String::new(),
        }
    }

    /// Another CA that this one has signed, as companies often have it. Nobody has it in a
    /// file, so it is shown with each certificate.
    pub fn ca_between(&self, name: &str) -> OpenCa {
        let above = self.ca();
        let mut ca = CertificateParams::default();
        ca.distinguished_name.push(DnType::CommonName, name);
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate().unwrap();
        let certificate = ca.signed_by(&key, &above.certificate, &above.key).unwrap();
        OpenCa {
            chain: certificate.pem(),
            certificate,
            key,
        }
    }

    fn odd_of(&self, ca: &OpenCa, name: &str, marks: &[&str], usage: Option<Usage>) -> Files {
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
        let certificate = params.signed_by(&key, &ca.certificate, &ca.key).unwrap();
        let odd = Files {
            trusted: self.dir.trusted(),
            certificate: self.dir.path().join(format!("{name}.crt")),
            key: self.dir.path().join(format!("{name}.key")),
        };
        files::create(&odd.certificate, certificate.pem() + &ca.chain).unwrap();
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

fn with(tls: Arc<ServerFiles>) -> Access {
    Access {
        tls,
        allowed_hosts: Vec::new(),
    }
}

/// Everybody in this process, who all trust the same CA. There are no files.
struct Process {
    servers: HashMap<Kind, Arc<ServerFiles>>,
    clients: HashMap<(Kind, Kind), Arc<ClientFiles>>,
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
pub fn client(kind: Kind, server: Kind) -> Arc<ClientFiles> {
    PROCESS.clients[&(kind, server)].clone()
}

/// A connection of such a client to a service on this machine. It waits this long
/// for each answer.
pub fn connect(
    addr: &str,
    client: &dyn ClientTls,
    patience: Duration,
) -> StreamOwned<ClientConnection, TcpStream> {
    let stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(patience)).unwrap();
    let name = "localhost".try_into().unwrap();
    let connection = ClientConnection::new(client.config(), name).unwrap();
    StreamOwned::new(connection, stream)
}

/// Begin with a request whose body has this length and does not come yet. The service has
/// let the client in when this returns, and waits.
pub fn begin(stream: &mut (impl Read + Write), request: &str, length: usize) {
    let head = format!(
        "{request} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Expect: 100-continue\r\nContent-Length: {length}\r\n\r\n"
    );
    let answer = ask(stream, &head);
    assert!(answer.starts_with("HTTP/1.1 100 "), "{answer}");
}

/// Send this, and return what comes back at once.
pub fn ask(stream: &mut (impl Read + Write), text: &str) -> String {
    stream.write_all(text.as_bytes()).unwrap();
    let mut answer = [0; 4096];
    let length = stream.read(&mut answer).unwrap();
    String::from_utf8_lossy(&answer[..length]).into()
}
