//! What happens on TLS connections: protocol negotiation, names, trust and
//! session resumption.

mod common;

use std::io::{Read, Write};
use std::sync::{mpsc, Arc};

use common::*;
use netanvil_http::{HttpConfig, HttpExecutor, HttpExecutorFactory};
use netanvil_types::{ExecutionError, ExecutionResult, HttpVersion, TlsClientConfig};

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

/// Most servers take the first one. This only looks at the offer, because a
/// rustls server takes P-384 wherever it stands.
#[test]
fn key_exchanges_are_offered_in_the_usual_order() {
    use rustls::NamedGroup::{secp256r1, secp384r1, X25519};
    let certs = Certs::new();
    let (offers, offered) = mpsc::channel();
    let server = raw_server(move |_, mut tcp| {
        let mut acceptor = rustls::server::Acceptor::default();
        let hello = loop {
            acceptor.read_tls(&mut tcp).unwrap();
            if let Some(hello) = acceptor.accept().unwrap() {
                break hello;
            }
        };
        let groups = hello.client_hello().named_groups().unwrap().to_vec();
        offers.send(groups).unwrap();
    });
    let url = format!("https://localhost:{}/", server.addr.port());
    for cipher_list in [
        None,
        Some("TLS_AES_128_GCM_SHA256"),
        Some("ECDHE-ECDSA-AES128-GCM-SHA256"),
    ] {
        let tls = TlsClientConfig {
            cipher_list: cipher_list.map(Into::into),
            ..certs.client()
        };
        // Fails, as the server only looks at the offer and hangs up.
        request_once(config(tls, HttpVersion::Http1), &url);
        assert_eq!(
            offered.try_recv().unwrap(),
            [X25519, secp256r1, secp384r1],
            "{cipher_list:?}"
        );
    }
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

/// rustls would remember 32 on its own.
#[test]
fn sessions_of_many_hosts_are_resumed() {
    let hosts: Vec<String> = (1..=40).map(|n| format!("127.0.0.{n}")).collect();
    let names: Vec<&str> = hosts.iter().map(String::as_str).collect();
    let certs = Certs::for_names(&names);
    let server = hyper_server_at("0.0.0.0:0", Some(certs.server(&[])), |_| async {
        hyper::Response::new(full("hello"))
    });
    block_on(async {
        let config = config(certs.client(), HttpVersion::Http1);
        let executor = HttpExecutorFactory::new(config).executor(None);
        for host in [names.clone(), names].concat() {
            let url = format!("https://{host}:{}/", server.addr.port());
            assert_ok(&send(&executor, with_header(get(url), "connection", "close")).await);
        }
    });
    let handshakes = server.seen.handshakes.lock().unwrap();
    let resumed: Vec<bool> = handshakes.iter().map(|(.., resumed)| *resumed).collect();
    assert_eq!(resumed, [[false; 40], [true; 40]].concat());
}
