//! Who can talk to whom, with real handshakes but without a network.

mod common;

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use common::*;
use netanvil_certs::{Ca, Files, Scope};
use netanvil_serve::Kind;
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair, SanType};
use rustls::client::ResolvesClientCert;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::time_provider::TimeProvider;
use rustls::version::{TLS12, TLS13};
use rustls::{
    ClientConfig, ClientConnection, ConnectionCommon, HandshakeKind, RootCertStore, ServerConfig,
    ServerConnection, SideData, SignatureScheme, SupportedProtocolVersion,
};
use x509_parser::prelude::{FromDer, X509Certificate};
use ExtendedKeyUsagePurpose::{ClientAuth, ServerAuth};

/// A clock that stands still.
#[derive(Debug)]
struct At(SystemTime);

impl TimeProvider for At {
    fn current_time(&self) -> Option<UnixTime> {
        let since = self.0.duration_since(UNIX_EPOCH).unwrap();
        Some(UnixTime::since_unix_epoch(since))
    }
}

/// A server that has been started in time, but where it is `time` now.
fn server_at(files: &Files, kind: Kind, time: SystemTime) -> Arc<ServerConfig> {
    let mut config = (*files.server(kind, now()).unwrap()).clone();
    config.time_provider = Arc::new(At(time));
    config.into()
}

fn client_at(files: &Files, kind: Kind, server: Kind, time: SystemTime) -> Arc<ClientConfig> {
    let mut config = (*files.client(kind, server, now()).unwrap().tls).clone();
    config.time_provider = Arc::new(At(time));
    config.into()
}

/// A leader and an agent that belong together.
fn leader(files: &Files) -> Arc<ClientConfig> {
    client_at(files, Kind::Leader, Kind::Agent, now())
}

fn agent(files: &Files) -> Arc<ServerConfig> {
    server_at(files, Kind::Agent, now())
}

/// Something like the agent of `machine` that shows any certificate.
fn posing_as_agent(machine: &Machine, files: &Files) -> Arc<ServerConfig> {
    let mut config = (*agent(&machine.dir.files(Kind::Agent))).clone();
    let certificate = vec![certificate(&files.certificate)];
    let key = PemObject::from_pem_file(&files.key).unwrap();
    let own = CertifiedKey::from_der(certificate, key, config.crypto_provider()).unwrap();
    config.cert_resolver = Arc::new(SingleCertAndKey::from(own));
    config.into()
}

struct Connected {
    client: ClientConnection,
    server: ServerConnection,
}

/// Connect to a server that should be at this address. The error is that of the
/// side that has refused the other one.
fn connect(
    client: &Arc<ClientConfig>,
    server: &Arc<ServerConfig>,
    address: &str,
) -> Result<Connected, String> {
    let address = ServerName::try_from(address.to_string()).unwrap();
    let mut client = ClientConnection::new(client.clone(), address).unwrap();
    let mut server = ServerConnection::new(server.clone()).unwrap();
    while client.wants_write() || server.wants_write() {
        transfer(&mut client, &mut server).map_err(|e| format!("server: {e}"))?;
        transfer(&mut server, &mut client).map_err(|e| format!("client: {e}"))?;
    }
    assert!(!client.is_handshaking() && !server.is_handshaking());
    // It is really possible to talk.
    client.writer().write_all(b"hello").unwrap();
    transfer(&mut client, &mut server).unwrap();
    let mut heard = [0; 5];
    server.reader().read_exact(&mut heard).unwrap();
    assert_eq!(&heard, b"hello");
    Ok(Connected { client, server })
}

/// Give what one side has to say to the other one.
fn transfer<A: SideData, B: SideData>(
    from: &mut ConnectionCommon<A>,
    to: &mut ConnectionCommon<B>,
) -> Result<(), rustls::Error> {
    let mut sent = Vec::new();
    while from.wants_write() {
        from.write_tls(&mut sent).unwrap();
    }
    let mut sent = &sent[..];
    while !sent.is_empty() {
        to.read_tls(&mut sent).unwrap();
        to.process_new_packets()?;
    }
    Ok(())
}

/// The files of somebody who has got the CA and signs with it what this program
/// would not.
struct Forger<'a> {
    machine: &'a Machine,
    issuer: (rcgen::Certificate, KeyPair),
}

impl<'a> Forger<'a> {
    fn with(machine: &'a Machine) -> Self {
        let issuer = machine.stolen();
        Self { machine, issuer }
    }

    fn files(&self, name: &str, marks: &[&str], usages: &[ExtendedKeyUsagePurpose]) -> Files {
        self.files_of(name, params(marks, usages))
    }

    fn files_of(&self, name: &str, params: CertificateParams) -> Files {
        let key = KeyPair::generate().unwrap();
        let certificate = params.signed_by(&key, &self.issuer.0, &self.issuer.1);
        let write = |ending: &str, content: String| {
            let path = self.machine.dir.path().join(format!("{name}.{ending}"));
            write(&path, &content);
            path
        };
        Files {
            trusted: self.machine.dir.trusted(),
            certificate: write("crt", certificate.unwrap().pem()),
            key: write("key", key.serialize_pem()),
        }
    }
}

/// For somebody on this machine.
fn params(marks: &[&str], usages: &[ExtendedKeyUsagePurpose]) -> CertificateParams {
    let names = ["localhost", "127.0.0.1"].map(String::from);
    let mut params = CertificateParams::new(names).unwrap();
    let marks = marks
        .iter()
        .map(|mark| SanType::URI((*mark).try_into().unwrap()));
    params.subject_alt_names.extend(marks);
    params.extended_key_usages = usages.to_vec();
    params
}

fn write(path: &Path, content: &str) {
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, PermissionsExt::from_mode(0o600)).unwrap();
}

/// A client that sends anything as its certificate and believes every CA of
/// `machine`.
fn anybody(machine: &Machine, files: Option<&Files>) -> Arc<ClientConfig> {
    anybody_with(machine, files, &[&TLS12, &TLS13])
}

fn anybody_with(
    machine: &Machine,
    files: Option<&Files>,
    versions: &[&'static SupportedProtocolVersion],
) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    for ca in CertificateDer::pem_file_iter(machine.dir.trusted()).unwrap() {
        roots.add(ca.unwrap()).unwrap();
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_details(provider, Arc::new(At(now())))
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(roots);
    let config = match files {
        Some(files) => {
            let certificate = certificate(&files.certificate);
            let key = PemObject::from_pem_file(&files.key).unwrap();
            config
                .with_client_auth_cert(vec![certificate], key)
                .unwrap()
        }
        None => config.with_no_client_auth(),
    };
    Arc::new(config)
}

#[test]
fn a_leader_and_an_agent_know_each_other() {
    let machine = Machine::new(Scope::ThisMachine, &[Kind::Agent, Kind::Leader]);
    let (agent, leader) = [Kind::Agent, Kind::Leader]
        .map(|kind| machine.dir.files(kind))
        .into();
    let (agent, leader) = (self::agent(&agent), self::leader(&leader));
    for address in ["localhost", "127.0.0.1", "::1"] {
        let connected = connect(&leader, &agent, address).unwrap();
        let of = |kind| Some(vec![machine.own(kind)]);
        let seen = connected.server.peer_certificates().map(<[_]>::to_vec);
        assert_eq!(seen, of(Kind::Leader));
        let seen = connected.client.peer_certificates().map(<[_]>::to_vec);
        assert_eq!(seen, of(Kind::Agent));
    }
    let request = "netanvil-cli certs request localhost 127.0.0.1 ::1";
    for (address, remedy) in [
        (
            "agent.example",
            format!("{request} agent.example --as agent"),
        ),
        ("10.0.0.2", format!("{request} 10.0.0.2 --as agent")),
        // Such a certificate would be refused.
        (
            "0.0.0.0",
            "Reach it by an address in its certificate".into(),
        ),
    ] {
        let error = connect(&leader, &agent, address).err().unwrap();
        assert!(error.starts_with("client: "), "{error}");
        let expected = format!("is for localhost, 127.0.0.1, ::1, and not for {address}. Reach it");
        assert!(error.contains(&expected), "{error}");
        assert!(error.ends_with(&remedy), "{error}");
    }
    // One without any, as it was usual once.
    let mut old = params(&[], &[ServerAuth]);
    old.subject_alt_names.clear();
    let old = Forger::with(&machine).files_of("old", old);
    let error = connect(&leader, &self::agent(&old), "localhost");
    let error = error.err().unwrap();
    assert!(
        error.contains("certificate is not for localhost"),
        "{error}"
    );
}

/// Whatever it says about itself.
#[test]
fn a_service_wants_a_certificate_of_its_ca() {
    let machine = Machine::new(Scope::ThisMachine, Kind::ALL);
    let agent = agent(&machine.dir.files(Kind::Agent));
    let forger = Forger::with(&machine);
    let good = ["netanvil:leader:x"];
    let other = Machine::new(Scope::ThisMachine, &[Kind::Leader]);

    // One that is called like the CA and was not signed by it.
    let mut same_name = params(&[], &[]);
    same_name.distinguished_name = forger.issuer.0.params().distinguished_name.clone();
    same_name.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    same_name.subject_alt_names.clear();
    let key = KeyPair::generate().unwrap();
    let same_name = Forger {
        machine: &machine,
        issuer: (same_name.self_signed(&key).unwrap(), key),
    };

    let mut ended = params(&good, &[ClientAuth]);
    ended.not_before = (now() - 2 * DAY).into();
    ended.not_after = (now() - DAY).into();
    let mut early = params(&good, &[ClientAuth]);
    early.not_before = (now() + DAY).into();

    for version in [&TLS12, &TLS13] {
        let connect = |files: Option<&Files>| {
            let client = anybody_with(&machine, files, &[version]);
            connect(&client, &agent, "localhost")
        };
        let good = forger.files("good", &good, &[ClientAuth]);
        assert!(connect(Some(&good)).is_ok());
        for (files, reason) in [
            (None, "sent no certificates"),
            (Some(other.dir.files(Kind::Leader)), "UnknownIssuer"),
            (
                Some(same_name.files_of("name", params(&["netanvil:leader:x"], &[ClientAuth]))),
                "BadSignature",
            ),
            (Some(forger.files_of("ended", ended.clone())), "expired"),
            (
                Some(forger.files_of("early", early.clone())),
                "not valid yet",
            ),
            // The certificate of a server does not open anything.
            (Some(machine.dir.files(Kind::Agent)), "extended key usage"),
            (Some(machine.dir.files(Kind::Server)), "extended key usage"),
        ] {
            let error = connect(files.as_ref()).err().unwrap();
            assert!(error.starts_with("server: "), "{reason}: {error}");
            assert!(error.contains(reason), "{reason}: {error}");
        }
    }
}

/// So that a browser only offers those that would do.
#[test]
fn a_service_says_whose_certificates_it_wants() {
    #[derive(Debug, Default)]
    struct Asked(Mutex<Vec<Vec<u8>>>);

    impl ResolvesClientCert for Asked {
        fn resolve(&self, cas: &[&[u8]], _: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
            let mut asked = self.0.lock().unwrap();
            asked.extend(cas.iter().map(|ca| ca.to_vec()));
            None
        }

        fn has_certs(&self) -> bool {
            true
        }
    }

    let machine = Machine::new(Scope::ThisMachine, &[Kind::Agent]);
    let agent = agent(&machine.dir.files(Kind::Agent));
    let asked = Arc::new(Asked::default());
    let mut client = (*anybody(&machine, None)).clone();
    client.client_auth_cert_resolver = asked.clone();
    assert!(connect(&client.into(), &agent, "localhost").is_err());
    let ca = machine.trusted();
    let (_, ca) = X509Certificate::from_der(&ca).unwrap();
    assert_eq!(*asked.0.lock().unwrap(), [ca.subject().as_raw()]);
}

/// With the key of an agent, nobody can pose as a leader at the same address.
#[test]
fn a_client_wants_a_server_of_the_right_kind() {
    let machine = Machine::new(Scope::ThisMachine, Kind::ALL);
    let own = |kind| machine.dir.files(kind);
    let connect = |wanted, is, files: &Files| {
        let client = client_at(&own(Kind::Leader), Kind::Leader, wanted, now());
        connect(&client, &server_at(files, is, now()), "localhost").map(drop)
    };
    for kind in [Kind::Agent, Kind::Server] {
        assert_eq!(connect(kind, kind, &own(kind)), Ok(()));
    }
    for (wanted, is) in [(Kind::Agent, Kind::Server), (Kind::Server, Kind::Agent)] {
        let error = connect(wanted, is, &own(is)).unwrap_err();
        assert!(error.starts_with("client: "), "{error}");
        let expected = format!("of kind {is} (localhost), but has to be one of kind {wanted}");
        assert!(error.contains(&expected), "{error}");
    }
    // Agents from before there were marks say nothing. They were the only servers.
    for usages in [&[][..], &[ServerAuth]] {
        let old = Forger::with(&machine).files("old", &[], usages);
        assert_eq!(connect(Kind::Agent, Kind::Agent, &old), Ok(()));
        let error = connect(Kind::Server, Kind::Agent, &old).unwrap_err();
        let expected = "does not say that it is of kind server";
        assert!(error.contains(expected), "{error}");
        let error = old.server(Kind::Server, now()).err().unwrap().to_string();
        assert!(error.contains(expected), "{error}");
    }
    // Nor is one for clients of any use, whether it says who has it or not.
    let leader = leader(&own(Kind::Leader));
    let forger = Forger::with(&machine);
    for (marks, reason) in [
        (&[][..], "serverAuth is missing in its extended key usage"),
        (&["netanvil:agent:a"], "serverAuth is missing"),
        (
            &["netanvil:leader:l"],
            "of kind leader (l), but has to be one of kind agent",
        ),
    ] {
        let files = forger.files("client", marks, &[ClientAuth]);
        let agent = posing_as_agent(&machine, &files);
        let error = self::connect(&leader, &agent, "localhost").err().unwrap();
        assert!(error.starts_with("client: "), "{error}");
        assert!(error.contains(reason), "{error}");
        let remedy = "on its machine: netanvil-cli certs request ADDRESS... --as agent";
        assert_eq!(error.ends_with(remedy), !reason.contains("leader"));
    }
}

/// `webpki` does not look at the dates of a CA.
#[test]
fn a_ca_that_has_ended_vouches_for_nobody() {
    // Two generations of a CA, both trusted while one takes over from the other.
    let old = Machine::empty();
    let start = now() - 5 * 365 * DAY + DAY;
    let ca = Ca::new(Scope::ThisMachine, start).unwrap();
    old.dir.init(&ca, &[], start).unwrap();
    let end = now() + DAY;
    let forger = Forger::with(&old);
    let new = Machine::new(Scope::ThisMachine, &[Kind::Agent, Kind::Leader]);

    // They are longer valid than the CA.
    let agent_files = forger.files("agent", &["netanvil:agent:a"], &[ServerAuth]);
    let leader_files = forger.files("leader", &["netanvil:leader:l"], &[ClientAuth]);
    let connect_at = |time| {
        let agent = server_at(&agent_files, Kind::Agent, time);
        let leader = client_at(&leader_files, Kind::Leader, Kind::Agent, now());
        let by_agent = connect(&leader, &agent, "localhost").map(drop);
        let agent = server_at(&agent_files, Kind::Agent, now());
        let leader = client_at(&leader_files, Kind::Leader, Kind::Agent, time);
        [by_agent, connect(&leader, &agent, "localhost").map(drop)]
    };
    assert_eq!(connect_at(end - DAY / 2), [Ok(()), Ok(())]);
    for (time, reason) in [
        (start - DAY, "not valid yet"),
        (end, "expired"),
        (end + DAY, "expired"),
    ] {
        for (refused, side) in connect_at(time).into_iter().zip(["server: ", "client: "]) {
            let error = refused.unwrap_err();
            assert!(error.starts_with(side) && error.contains(reason), "{error}");
        }
    }

    // With the new CA in the same file, those that it has signed can go on.
    let both = [old.dir.trusted(), new.dir.trusted()];
    let both = both.map(|path| std::fs::read_to_string(path).unwrap());
    for orders in [[0, 1], [1, 0]] {
        let together = orders.map(|i| both[i].clone()).concat();
        write(&new.dir.trusted(), &together);
        let files = new.dir.files(Kind::Agent);
        assert!(files.server(Kind::Agent, end + DAY).is_ok());
        for (time, is_good) in [(end - DAY / 2, true), (end + DAY, false)] {
            let agent = server_at(&files, Kind::Agent, time);
            let new_leader = leader(&new.dir.files(Kind::Leader));
            assert!(connect(&new_leader, &agent, "localhost").is_ok());
            let old_leader = anybody(&new, Some(&leader_files));
            let connected = connect(&old_leader, &agent, "localhost");
            assert_eq!(connected.is_ok(), is_good);
        }
    }
}

/// A client that comes back shows its certificate again.
#[test]
fn nothing_is_kept_of_an_earlier_session() {
    let machine = Machine::new(Scope::ThisMachine, &[Kind::Agent, Kind::Leader]);
    let files = machine.dir.files(Kind::Agent);
    let ours = agent(&files);
    // What `rustls` does by itself.
    let mut usual = (*ours).clone();
    usual.session_storage = rustls::server::ServerSessionMemoryCache::new(10);
    usual.send_tls13_tickets = 2;
    let usual = Arc::new(usual);
    for version in [&TLS12, &TLS13] {
        let kinds = |server: &Arc<ServerConfig>| {
            // It keeps sessions for the next time.
            let leader = machine.dir.files(Kind::Leader);
            let client = anybody_with(&machine, Some(&leader), &[version]);
            [(); 2].map(|_| {
                let mut connected = connect(&client, server, "localhost").unwrap();
                // Tickets come after the handshake.
                transfer(&mut connected.server, &mut connected.client).unwrap();
                connected.server.handshake_kind().unwrap()
            })
        };
        assert_eq!(kinds(&ours), [HandshakeKind::Full, HandshakeKind::Full]);
        assert_eq!(kinds(&usual), [HandshakeKind::Full, HandshakeKind::Resumed]);
    }
    // Nor does a leader look at a certificate only once.
    let leader = leader(&machine.dir.files(Kind::Leader));
    for _ in 0..2 {
        let mut connected = connect(&leader, &usual, "localhost").unwrap();
        transfer(&mut connected.server, &mut connected.client).unwrap();
        let kind = connected.client.handshake_kind();
        assert_eq!(kind, Some(HandshakeKind::Full));
    }
}

#[test]
fn what_cannot_work_is_said_at_the_start() {
    let machine = Machine::new(Scope::ThisMachine, Kind::ALL);
    let other = Machine::new(Scope::ThisMachine, &[Kind::Agent]);
    let forger = Forger::with(&machine);
    let own = |kind| machine.dir.files(kind);
    let good = own(Kind::Agent);
    assert!(good.server(Kind::Agent, now()).is_ok());

    let path = |name: &str, content: &str| {
        let path = machine.dir.path().join(name);
        write(&path, content);
        path
    };
    let missing = machine.dir.path().join("missing");
    let empty = path("empty", "\n");
    let begin = "-----BEGIN CERTIFICATE-----";
    let damaged = path("damaged", &format!("{begin}\nAAAA\n"));
    let nonsense = path(
        "nonsense",
        &format!("{begin}\nAAAA\n-----END CERTIFICATE-----\n"),
    );
    let secret =
        "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n";
    let secret = path("secret", secret);
    let open = path("open", &std::fs::read_to_string(&good.key).unwrap());
    std::fs::set_permissions(&open, PermissionsExt::from_mode(0o644)).unwrap();
    // Everybody can change these.
    let [any_ca, any_certificate] = [
        ("any-ca", &good.trusted),
        ("any-certificate", &good.certificate),
    ]
    .map(|(name, from)| {
        let path = path(name, &std::fs::read_to_string(from).unwrap());
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o666)).unwrap();
        path
    });
    let mut ended = params(&["netanvil:agent:a"], &[ServerAuth]);
    ended.not_before = (now() - 2 * DAY).into();
    ended.not_after = (now() - DAY).into();
    let ended = forger.files_of("ended", ended);
    let for_clients = forger.files("for-clients", &["netanvil:agent:a"], &[ClientAuth]);
    let old_for_clients = forger.files("old-for-clients", &[], &[ClientAuth]);
    let ended_ca = Machine::empty();
    let start = now() - 5 * 365 * DAY;
    let ca = Ca::new(Scope::ThisMachine, start).unwrap();
    ended_ca.dir.init(&ca, &[], start).unwrap();

    let with = |change: &dyn Fn(&mut Files)| {
        let mut files = good.clone();
        change(&mut files);
        files
    };
    let trust = |path: &Path| with(&|files| files.trusted = path.into());
    let show = |path: &Path| with(&|files| files.certificate = path.into());
    let use_key = |path: &Path| with(&|files| files.key = path.into());
    for (files, file, reason) in [
        (trust(&missing), "missing", "No such file"),
        (trust(&empty), "empty", "no certificate in it"),
        (trust(&damaged), "damaged", "is damaged"),
        (trust(&nonsense), "nonsense", "is damaged"),
        (trust(&good.certificate), "agent.crt", "not that of a CA"),
        (
            trust(&ended_ca.dir.trusted()),
            "ca.crt",
            "the CA is valid from",
        ),
        (trust(&any_ca), "any-ca", "others can change it"),
        (
            show(&any_certificate),
            "any-certificate",
            "others can change it",
        ),
        (show(&missing), "missing", "No such file"),
        (show(&empty), "empty", "no certificate in it"),
        (show(&nonsense), "nonsense", "is damaged"),
        // No command would replace a file with such a name.
        (ended, "ended.crt", ": replace it by the next one"),
        (for_clients, "for-clients.crt", "is not for a server"),
        (
            old_for_clients,
            "old-for-clients.crt",
            "To ask for one: netanvil-cli certs request ADDRESS... --as agent",
        ),
        (
            own(Kind::Leader),
            "leader.crt",
            "has to be one of kind agent",
        ),
        (use_key(&missing), "missing", "No such file"),
        (use_key(&empty), "empty", "no private key in it"),
        (use_key(&secret), "secret", "it has a passphrase"),
        (use_key(&open), "open", "others can read or change this key"),
        (
            use_key(&other.dir.key(Kind::Agent)),
            "agent.key",
            "this is not the key of",
        ),
    ] {
        let error = files.server(Kind::Agent, now()).err().unwrap().to_string();
        assert!(error.contains(file) && error.contains(reason), "{error}");
        // No command puts files with these names in their places.
        assert!(!error.contains("interrupted"), "{error}");
    }
    // But these.
    let key = std::fs::read(&good.key).unwrap();
    std::fs::copy(other.dir.key(Kind::Agent), &good.key).unwrap();
    let error = good.server(Kind::Agent, now()).err().unwrap().to_string();
    let remedy = "If 'netanvil-cli certs install' or 'certs renew' was interrupted, do that again";
    assert!(error.contains(remedy), "{error}");
    std::fs::write(&good.key, key).unwrap();

    // Services would not let a client in that does not say who it is.
    for (marks, usages, reason) in [
        (&[][..], &[ClientAuth][..], "does not say who has it"),
        (
            &["netanvil:leader:x"],
            &[],
            "does not say that it is for a client",
        ),
        (
            &["netanvil:operator:x"],
            &[ClientAuth],
            "has to be one of kind leader",
        ),
        (&["netanvil:king:x"], &[ClientAuth], "is not a mark"),
    ] {
        let files = forger.files("client", marks, usages);
        let error = files
            .client(Kind::Leader, Kind::Agent, now())
            .err()
            .unwrap();
        assert!(error.to_string().contains(reason), "{error}");
    }

    // Somebody else could put another CA there.
    let shared = machine.tmp.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::copy(machine.dir.trusted(), shared.join("ca.crt")).unwrap();
    std::fs::set_permissions(&shared, PermissionsExt::from_mode(0o777)).unwrap();
    let error = trust(&shared.join("ca.crt")).server(Kind::Agent, now());
    let error = error.err().unwrap().to_string();
    assert!(
        error.contains("others can replace the files in it"),
        "{error}"
    );
}
