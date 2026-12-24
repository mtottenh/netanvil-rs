//! Certificates for the tests of services and of those who use them, from the code
//! that makes those of a real cluster.

use std::collections::HashMap;
use std::net::TcpStream;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};

use netanvil_serve::{Access, Kind, Usage};
use rustls::{ClientConfig, ClientConnection, ServerConfig, StreamOwned};

use crate::{Ca, Dir, Scope};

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
    pub fn client(&self, kind: Kind, server: Kind) -> Arc<ClientConfig> {
        let files = self.dir.files(kind);
        files.client(kind, server, SystemTime::now()).unwrap()
    }

    fn server(&self, kind: Kind) -> Arc<ServerConfig> {
        let files = self.dir.files(kind);
        files.server(kind, SystemTime::now()).unwrap()
    }
}

fn with(tls: Arc<ServerConfig>) -> Access {
    Access {
        tls: Some(tls),
        ..Default::default()
    }
}

/// Everybody in this process, who all trust the same CA. There are no files.
struct Process {
    servers: HashMap<Kind, Arc<ServerConfig>>,
    clients: HashMap<(Kind, Kind), Arc<ClientConfig>>,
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
pub fn client(kind: Kind, server: Kind) -> Arc<ClientConfig> {
    PROCESS.clients[&(kind, server)].clone()
}

/// A connection of such a client to a service on this machine. It waits this long
/// for each answer.
pub fn connect(
    addr: &str,
    config: Arc<ClientConfig>,
    patience: Duration,
) -> StreamOwned<ClientConnection, TcpStream> {
    let stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(patience)).unwrap();
    let name = "localhost".try_into().unwrap();
    StreamOwned::new(ClientConnection::new(config, name).unwrap(), stream)
}
