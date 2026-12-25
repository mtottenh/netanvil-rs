//! Connections opened with TCP Fast Open. The kernel only hands out cookies in a
//! network that allows it, so every test has its own.

mod common;

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

use common::*;
use netanvil_http::{HttpConfig, HttpExecutor};
use netanvil_test_servers::network;
use netanvil_types::{
    ConnectionPolicy, ExecutionError, FastOpen, HttpRequestSpec, HttpVersion, TlsClientConfig,
};

/// For clients and servers, whether the servers ask for it or not.
const EVERYWHERE: (&str, &str) = ("tcp_fastopen", "1027");

fn executor(http_version: HttpVersion, policy: ConnectionPolicy, certs: &Certs) -> HttpExecutor {
    HttpExecutor::with_config(HttpConfig {
        request_timeout: Duration::from_secs(5),
        tcp_fast_open: true,
        connection_policy: policy,
        http_version,
        tls: TlsClientConfig {
            // Every connection begins alike.
            disable_session_resumption: true,
            ..certs.client()
        },
        ..Default::default()
    })
}

/// Send, and expect a response.
async fn outcome(executor: &HttpExecutor, spec: HttpRequestSpec) -> Option<FastOpen> {
    let result = send(executor, spec).await;
    assert_ok(&result);
    result.timing.fast_open
}

/// Sees the packets that arrive in the network of this thread.
struct Sniffer(OwnedFd);

impl Sniffer {
    fn new() -> Self {
        let kind = libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
        let protocol = i32::from((libc::ETH_P_IP as u16).to_be());
        // SAFETY: the descriptor is checked before it is taken.
        unsafe {
            let fd = libc::socket(libc::AF_PACKET, kind, protocol);
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            Self(OwnedFd::from_raw_fd(fd))
        }
    }

    /// The data in each SYN of a client since the last call.
    fn syns(&self) -> Vec<Vec<u8>> {
        let mut found = Vec::new();
        let mut packet = [0; 65536];
        loop {
            let (fd, buf) = (self.0.as_raw_fd(), packet.as_mut_ptr().cast());
            // SAFETY: the buffer has as many bytes as is said here.
            let n = unsafe { libc::recv(fd, buf, packet.len(), 0) };
            let Ok(n) = usize::try_from(n) else {
                return found;
            };
            let tcp = &packet[usize::from(packet[0] & 15) * 4..n];
            let (is_syn, is_ack) = (tcp[13] & 2 != 0, tcp[13] & 16 != 0);
            if is_syn && !is_ack {
                found.push(tcp[usize::from(tcp[12] >> 4) * 4..].to_vec());
            }
        }
    }
}

#[test]
fn the_first_data_leaves_with_the_syn() {
    use HttpVersion::*;
    network::private(&[EVERYWHERE], || {
        let certs = Certs::new();
        let sniffer = Sniffer::new();
        for (scheme, version, begins) in [
            ("http", Http1, &b"GET / HTTP/1.1\r\n"[..]),
            ("http", Http2c, b"PRI * HTTP/2.0\r\n"),
            // A TLS record with a ClientHello.
            ("https", Http1, b"\x16\x03\x01"),
            ("https", Http2, b"\x16\x03\x01"),
        ] {
            let tls = (scheme == "https").then(|| certs.server(&["h2", "http/1.1"]));
            let server = hello_server(tls);
            block_on(async {
                let executor = executor(version, ConnectionPolicy::AlwaysNew, &certs);
                outcome(&executor, get(server.url(scheme))).await;
                sniffer.syns();
                for _ in 0..3 {
                    let outcome = outcome(&executor, get(server.url(scheme))).await;
                    assert_eq!(outcome, Some(FastOpen::Accepted), "{scheme} {version:?}");
                }
            });
            let syns = sniffer.syns();
            assert_eq!(syns.len(), 3);
            for data in syns {
                assert!(data.starts_with(begins), "{scheme} {version:?}: {data:?}");
                if (scheme, version) == ("http", Http2c) {
                    // Without the request, it would have to wait after all.
                    assert!(http2_frames(&data).contains(&HEADERS), "{data:?}");
                }
            }
        }
    });
}

const HEADERS: u8 = 1;

/// The types of the frames that a client begins with.
fn http2_frames(data: &[u8]) -> Vec<u8> {
    let mut rest = data
        .strip_prefix(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .unwrap();
    let mut types = Vec::new();
    while let [a, b, c, kind, _flags, _, _, _, _, payload @ ..] = rest {
        types.push(*kind);
        rest = &payload[u32::from_be_bytes([0, *a, *b, *c]) as usize..];
    }
    types
}

#[test]
fn every_connection_counts_once() {
    network::private(&[EVERYWHERE], || {
        let certs = Certs::new();
        for version in [HttpVersion::Http1, HttpVersion::Http2c] {
            let server = hello_server(None);
            block_on(async {
                let executor = executor(version, ConnectionPolicy::KeepAlive, &certs);
                let first = outcome(&executor, get(server.url("http"))).await;
                assert!(first.is_some());
                for _ in 0..3 {
                    assert_eq!(outcome(&executor, get(server.url("http"))).await, None);
                }
            });
            assert_eq!(server.accepted(), 1);
        }
    });
}

/// It looks as it does without Fast Open, although the kernel took the request.
#[test]
fn a_refused_connection_is_no_broken_exchange() {
    use HttpVersion::*;
    network::private(&[EVERYWHERE], || {
        let certs = Certs::new();
        // Cookies are for addresses, not for ports.
        let known = hello_server(None);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let gone = listener.local_addr().unwrap();
        drop(listener);
        block_on(async {
            let client = executor(Http1, ConnectionPolicy::AlwaysNew, &certs);
            outcome(&client, get(known.url("http"))).await;
            for (scheme, version) in [
                ("http", Http1),
                ("http", Http2c),
                ("https", Http1),
                ("https", Http2),
            ] {
                let executor = executor(version, ConnectionPolicy::KeepAlive, &certs);
                // The last one is not written at once.
                for size in [0, 100, 1_000_000].repeat(10) {
                    let spec = HttpRequestSpec {
                        method: http::Method::POST,
                        body: Some(vec![b'x'; size].into()),
                        ..get(format!("{scheme}://{gone}/"))
                    };
                    match send(&executor, spec).await.error {
                        Some(ExecutionError::Connect(e)) if e.contains("refused") => {}
                        other => panic!("{scheme} {version:?} {size}: {other:?}"),
                    }
                }
            }
        });
    });
}
