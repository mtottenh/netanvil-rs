//! What happens on TLS connections: protocol negotiation, names, trust and
//! session resumption.

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;

use common::*;
use netanvil_http::{build_tls_config, HttpConfig, HttpExecutor, HttpExecutorFactory};
use netanvil_types::{ExecutionError, ExecutionResult, HttpVersion, TlsClientConfig};
use rustls::crypto::ring::kx_group::{SECP256R1, SECP384R1, X25519};
use rustls::crypto::SupportedKxGroup;
use rustls::server::Acceptor;
use rustls::{ClientConnection, HandshakeKind, NamedGroup};

fn config(tls: TlsClientConfig, http_version: HttpVersion) -> HttpConfig {
    HttpConfig {
        tls,
        http_version,
        ..Default::default()
    }
}

fn request_once(config: HttpConfig, url: &str) -> ExecutionResult {
    block_on(async { send(&HttpExecutor::with_config(config), get(url)).await })
}

#[test]
fn alpn_selects_the_protocol() {
    use HttpVersion::*;
    let certs = Certs::new();
    let (both, only_1, none) = (&["h2", "http/1.1"][..], &["http/1.1"][..], &[][..]);
    for (offered, wanted, expected) in [
        (both, Http1, Some("http/1.1")),
        (both, Http2, Some("h2")),
        (both, Http2c, Some("h2")),
        (both, Auto, Some("h2")),
        (only_1, Auto, Some("http/1.1")),
        (none, Auto, None),
        (none, Http1, None),
    ] {
        let server = hello_server(Some(certs.server(offered)));
        // Not only the first connection, which might be a special case.
        block_on(async {
            let executor = HttpExecutor::with_config(config(certs.client(), wanted));
            for _ in 0..3 {
                let spec = with_header(get(server.url("https")), "connection", "close");
                assert_ok(&send(&executor, spec).await);
            }
        });
        let handshakes = server.seen.handshakes.lock().unwrap();
        assert_eq!(handshakes.len(), 3);
        for (_, protocol, _) in handshakes.iter() {
            assert_eq!(protocol.as_deref(), expected, "{wanted:?} with {offered:?}");
        }
    }
    // HTTP/2 was asked for, so HTTP/1.1 is no substitute.
    let server = hello_server(Some(certs.server(none)));
    let result = request_once(config(certs.client(), Http2), &server.url("https"));
    match result.error {
        Some(ExecutionError::Tls(e)) => assert!(e.contains("HTTP/2"), "{e}"),
        other => panic!("{other:?}"),
    }
    let server = hello_server(Some(certs.server(only_1)));
    let result = request_once(config(certs.client(), Http2), &server.url("https"));
    assert!(matches!(result.error, Some(ExecutionError::Tls(_))));
}

#[test]
fn server_name_is_sent_and_verified() {
    let certs = Certs::for_names(&["example.com"]);
    let server = hello_server(Some(certs.server(&[])));
    let run = |sni_override: Option<&str>, verify_server| {
        let tls = TlsClientConfig {
            sni_override: sni_override.map(Into::into),
            verify_server,
            ..certs.client()
        };
        let result = request_once(config(tls, HttpVersion::Http1), &server.url("https"));
        let handshake = server.seen.handshakes.lock().unwrap().pop();
        (result, handshake.and_then(|(name, ..)| name))
    };
    let (result, _) = run(None, true);
    assert!(matches!(result.error, Some(ExecutionError::Tls(_))));
    let (result, name) = run(Some("example.com"), true);
    assert_ok(&result);
    assert_eq!(name.as_deref(), Some("example.com"));
    let (result, name) = run(None, false);
    assert_ok(&result);
    assert_eq!(name.as_deref(), Some("localhost"));
}

#[test]
fn unknown_issuers_are_only_accepted_without_verification() {
    let certs = Certs::new();
    let server = hello_server(Some(certs.server(&[])));
    let run = |verify_server| {
        let tls = TlsClientConfig {
            verify_server,
            ..Certs::for_names(&["other"]).client()
        };
        request_once(config(tls, HttpVersion::Http1), &server.url("https"))
    };
    match run(true).error {
        Some(ExecutionError::Tls(e)) => assert!(e.contains("UnknownIssuer"), "{e}"),
        other => panic!("{other:?}"),
    }
    assert_ok(&run(false));
}

/// Sessions are kept behind a lock, which the cores must not share.
#[test]
fn every_core_has_its_own_sessions() {
    let certs = Certs::new();
    let server = hello_server(Some(certs.server(&[])));
    let factory = HttpExecutorFactory::new(config(certs.client(), HttpVersion::Http1));
    block_on(async {
        for _ in 0..2 {
            let executor = factory.executor(None);
            for _ in 0..2 {
                let spec = with_header(get(server.url("https")), "connection", "close");
                assert_ok(&send(&executor, spec).await);
            }
        }
    });
    let handshakes = server.seen.handshakes.lock().unwrap();
    let resumed: Vec<bool> = handshakes.iter().map(|(.., resumed)| *resumed).collect();
    assert_eq!(resumed, [false, true, false, true]);
}

/// Without a length, only the goodbye in TLS tells the end of the response
/// from an attacker or a broken proxy cutting it off.
#[test]
fn a_connection_that_just_ends_may_have_lost_data() {
    let certs = Certs::new();
    for (head, says_goodbye, is_ok) in [
        ("", true, true),
        ("", false, false),
        ("content-length: 5\r\n", false, true),
        ("content-length: 5\r\nconnection: close\r\n", false, true),
        ("content-length: 9\r\n", false, false),
    ] {
        let tls = Arc::new(certs.server(&[]));
        let server = raw_server(move |_, mut tcp| {
            let mut session = rustls::ServerConnection::new(tls.clone()).unwrap();
            let mut stream = rustls::Stream::new(&mut session, &mut tcp);
            let mut request = [0; 4096];
            assert!(stream.read(&mut request).unwrap() > 0);
            write!(stream, "HTTP/1.1 200 OK\r\n{head}\r\nhello").unwrap();
            stream.flush().unwrap();
            if says_goodbye {
                session.send_close_notify();
                session.complete_io(&mut tcp).unwrap();
            }
        });
        let url = server.url().replace("http:", "https:");
        block_on(async {
            let executor = HttpExecutor::with_config(config(certs.client(), HttpVersion::Http1));
            for _ in 0..2 {
                let result = send(&executor, get(&url)).await;
                if is_ok {
                    assert_ok(&result);
                } else {
                    let error = result.error.expect("the response is incomplete");
                    assert!(matches!(error, ExecutionError::Http(_)), "{error:?}");
                }
                sleep_ms(20).await;
            }
        });
        assert_eq!(server.accepted(), 2);
    }
}

#[test]
fn sessions_are_resumed_unless_disabled() {
    let certs = Certs::new();
    for disable_session_resumption in [false, true] {
        let server = hello_server(Some(certs.server(&[])));
        let factory = HttpExecutorFactory::new(config(
            TlsClientConfig {
                disable_session_resumption,
                ..certs.client()
            },
            HttpVersion::Http1,
        ));
        block_on(async {
            let executor = factory.executor(None);
            for _ in 0..3 {
                let spec = with_header(get(server.url("https")), "connection", "close");
                assert_ok(&send(&executor, spec).await);
            }
        });
        let resumed: Vec<bool> = {
            let handshakes = server.seen.handshakes.lock().unwrap();
            handshakes.iter().map(|(.., resumed)| *resumed).collect()
        };
        let again = !disable_session_resumption;
        assert_eq!(resumed, [false, again, again]);
    }
}

/// What a client offered for the key exchange, and what was agreed on.
#[derive(Debug)]
struct KeyExchange {
    offered: Vec<NamedGroup>,
    group: NamedGroup,
    /// Retried if the server had to ask for another key.
    kind: HandshakeKind,
}

/// Make one handshake, set up as for a target, with a server that knows only
/// `groups`.
fn key_exchange(
    groups: &[&'static dyn SupportedKxGroup],
    version: &'static rustls::SupportedProtocolVersion,
    cipher_list: Option<&str>,
) -> KeyExchange {
    let certs = Certs::new();
    #[allow(deprecated, reason = "no post-quantum key exchange is needed here")]
    let mut provider = rustls::crypto::ring::default_provider();
    provider.kx_groups = groups.to_vec();
    let server = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(certs.server(&[]).cert_resolver);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut acceptor = Acceptor::default();
        let accepted = loop {
            acceptor.read_tls(&mut stream).unwrap();
            if let Some(accepted) = acceptor.accept().map_err(|(e, _)| e).unwrap() {
                break accepted;
            }
        };
        let offered = accepted.client_hello().named_groups().unwrap().to_vec();
        let mut connection = accepted
            .into_connection(Arc::new(server))
            .map_err(|(e, _)| e)
            .unwrap();
        while connection.is_handshaking() {
            connection.complete_io(&mut stream).unwrap();
        }
        // Until the client has read everything and hangs up.
        let _ = stream.read(&mut [0; 1]);
        offered
    });

    let tls = TlsClientConfig {
        cipher_list: cipher_list.map(String::from),
        ..certs.client()
    };
    let client = build_tls_config(&tls, HttpVersion::Http1).unwrap();
    let name = "localhost".try_into().unwrap();
    let mut connection = ClientConnection::new(Arc::new(client), name).unwrap();
    let mut stream = TcpStream::connect(address).unwrap();
    while connection.is_handshaking() {
        connection.complete_io(&mut stream).unwrap();
    }
    let group = connection.negotiated_key_exchange_group().unwrap().name();
    let kind = connection.handshake_kind().unwrap();
    drop(stream);
    KeyExchange {
        offered: server.join().unwrap(),
        group,
        kind,
    }
}

#[test]
fn targets_are_offered_x25519_first_for_the_key_exchange() {
    use HandshakeKind::{Full, FullWithHelloRetryRequest as Retried};
    use NamedGroup::{secp256r1, secp384r1, X25519 as X};
    // Both versions of TLS, and with a cipher list, which is set up apart.
    let (tls13, tls12) = (&rustls::version::TLS13, &rustls::version::TLS12);
    for (version, cipher_list) in [
        (tls13, None),
        (tls13, Some("TLS_AES_128_GCM_SHA256")),
        (tls12, None),
        (tls12, Some("ECDHE-ECDSA-AES128-GCM-SHA256")),
    ] {
        // Only TLS 1.3 has a key in the first message, so only there can a
        // server have to ask for another.
        let other_key = if version.version == rustls::ProtocolVersion::TLSv1_3 {
            Retried
        } else {
            Full
        };
        for (server, group, kind) in [
            // A server with this version of rustls takes P-384 whenever it is offered.
            (&[SECP384R1, SECP256R1, X25519][..], secp384r1, other_key),
            // This one has no preference of its own between the two.
            (&[SECP256R1, X25519][..], X, Full),
            (&[SECP256R1][..], secp256r1, other_key),
            (&[SECP384R1][..], secp384r1, other_key),
        ] {
            let found = key_exchange(server, version, cipher_list);
            let case = format!("{:?} {cipher_list:?} {server:?}", version.version);
            assert_eq!(found.offered, [X, secp256r1, secp384r1], "{case}");
            assert_eq!((found.group, found.kind), (group, kind), "{case}");
        }
    }
}
