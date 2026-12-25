//! PROTOTYPE: a fast HTTP/1.1 server that checks what sessions send.
//! usage: session_server <port> <cpus, e.g. 0,1> <delay ms> <stall at s> <stall for s> [response bytes]
//!
//! With TLS=<file> it speaks TLS and writes the certificate of its CA to that file.
//!
//! POST /login gives a token; everything else needs it. Prints what it saw
//! when its input ends.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

static BEGIN: OnceLock<Instant> = OnceLock::new();

#[derive(Default)]
struct Seen {
    logins: AtomicU64,
    others: AtomicU64,
    wrong: AtomicU64,
    connections: AtomicU64,
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[derive(Clone, Copy)]
struct Setup {
    delay: Duration,
    stall_at: Duration,
    stall_for: Duration,
    body: usize,
}

async fn serve(mut stream: impl AsyncRead + AsyncWrite + Unpin, setup: Setup, seen: Arc<Seen>) {
    let mut buffer: Vec<u8> = Vec::with_capacity(1024);
    let body = "x".repeat(setup.body);
    let ok = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\nserver: prototype\r\ncache-control: no-store\r\ncontent-length: {}\r\n\r\n{body}",
        setup.body
    );
    loop {
        let end = loop {
            if let Some(end) = find(&buffer, b"\r\n\r\n") {
                break end + 4;
            }
            match stream.read_buf(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        };
        let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
        let length: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .map_or(0, |v| v.trim().parse().unwrap());
        while buffer.len() < end + length {
            match stream.read_buf(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
        let answer = if head.starts_with("post /login") {
            seen.logins.fetch_add(1, Relaxed);
            let body = String::from_utf8_lossy(&buffer[end..end + length]).into_owned();
            // The token in a header and as JSON, for both kinds of scripts.
            let user = body.split('&').find_map(|p| p.strip_prefix("user=")).unwrap_or("nobody");
            let json = format!("{{\"token\":\"token-of-{user}\"}}");
            format!(
                "HTTP/1.1 200 OK\r\nx-token: token-of-{user}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{json}",
                json.len()
            )
        } else {
            seen.others.fetch_add(1, Relaxed);
            // The path names the user as well, so a token of another one shows.
            let user = head
                .split("user=")
                .nth(1)
                .and_then(|r| r.split([' ', '&']).next())
                .unwrap_or("nobody");
            if head.contains("user=")
                && !head.contains(&format!("authorization: bearer token-of-{user}\r\n"))
            {
                seen.wrong.fetch_add(1, Relaxed);
            }
            ok.clone()
        };
        buffer.drain(..end + length);
        let since = BEGIN.get_or_init(Instant::now).elapsed();
        let stall_end = setup.stall_at + setup.stall_for;
        if since >= setup.stall_at && since < stall_end {
            tokio::time::sleep(stall_end - since).await;
        }
        if !setup.delay.is_zero() {
            tokio::time::sleep(setup.delay).await;
        }
        if stream.write_all(answer.as_bytes()).await.is_err() {
            return;
        }
    }
}

/// Root, intermediate and server certificate, as on the public web.
fn acceptor(ca_file: &std::ffi::OsStr) -> tokio_rustls::TlsAcceptor {
    use tokio_rustls::rustls::{self, pki_types::PrivatePkcs8KeyDer};
    let mut ca = rcgen::CertificateParams::default();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let key = || rcgen::KeyPair::generate().unwrap();
    let (root_key, mid_key, leaf_key) = (key(), key(), key());
    let mut params = ca.clone();
    params.distinguished_name.push(rcgen::DnType::CommonName, "root");
    let root = params.self_signed(&root_key).unwrap();
    let mut params = ca;
    params.distinguished_name.push(rcgen::DnType::CommonName, "intermediate");
    let mid = params.signed_by(&mid_key, &root, &root_key).unwrap();
    let leaf = rcgen::CertificateParams::new((1..=8).map(|i| format!("127.0.0.{i}")).chain(["192.0.2.2".to_string()]).collect::<Vec<_>>())
        .unwrap()
        .signed_by(&leaf_key, &mid, &mid_key)
        .unwrap();
    std::fs::write(ca_file, root.pem()).unwrap();
    let mut provider = rustls::crypto::ring::default_provider();
    if std::env::var_os("X25519_FIRST").is_some() {
        use rustls::crypto::ring::kx_group::X25519;
        // This library prefers P-384 as a server, whatever the client's order is.
        provider.kx_groups = vec![X25519];
    }
    let provider = Arc::new(provider);
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone(), mid.der().clone()],
            PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
        )
        .unwrap();
    Arc::new(config).into()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let port: u16 = args[1].parse().unwrap();
    let cpus: Vec<usize> = args[2].split(',').map(|c| c.parse().unwrap()).collect();
    let setup = Setup {
        delay: Duration::from_secs_f64(args[3].parse::<f64>().unwrap() / 1000.0),
        stall_at: Duration::from_secs_f64(args[4].parse().unwrap()),
        stall_for: Duration::from_secs_f64(args[5].parse().unwrap()),
        body: args.get(6).map_or(100, |b| b.parse().unwrap()),
    };
    let tls = std::env::var_os("TLS").map(|file| acceptor(&file));
    let seen = Arc::new(Seen::default());
    for cpu in cpus {
        let (seen, tls) = (seen.clone(), tls.clone());
        std::thread::spawn(move || {
            let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
            unsafe {
                libc::CPU_SET(cpu, &mut set);
                libc::sched_setaffinity(0, std::mem::size_of_val(&set), &set);
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let local = tokio::task::LocalSet::new();
            local.block_on(&runtime, async move {
                let socket = tokio::net::TcpSocket::new_v4().unwrap();
                socket.set_reuseaddr(true).unwrap();
                socket.set_reuseport(true).unwrap();
                socket.bind(([0, 0, 0, 0], port).into()).unwrap();
                let listener = socket.listen(8192).unwrap();
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    };
                    seen.connections.fetch_add(1, Relaxed);
                    let _ = stream.set_nodelay(true);
                    let (seen, tls) = (seen.clone(), tls.clone());
                    tokio::task::spawn_local(async move {
                        match tls {
                            None => serve(stream, setup, seen).await,
                            Some(tls) => {
                                if let Ok(stream) = tls.accept(stream).await {
                                    serve(stream, setup, seen).await
                                }
                            }
                        }
                    });
                }
            });
        });
    }
    let mut line = String::new();
    while std::io::stdin().read_line(&mut line).unwrap_or(0) > 0 {}
    println!(
        "server: {} logins, {} other requests, {} with a wrong token, {} connections",
        seen.logins.load(Relaxed),
        seen.others.load(Relaxed),
        seen.wrong.load(Relaxed),
        seen.connections.load(Relaxed)
    );
}
