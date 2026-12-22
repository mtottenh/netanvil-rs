//! Small loopback servers that remember every request they receive.
//!
//! For tests about *what* a client sends rather than how fast. They run on
//! plain threads that live until the process exits.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::{Arc, Mutex};

/// A running server and the requests it has seen, in order of arrival.
#[derive(Clone)]
pub struct Recording {
    pub addr: SocketAddr,
    requests: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Recording {
    fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            requests: Arc::default(),
        }
    }

    fn record(&self, request: Vec<u8>) {
        self.requests.lock().unwrap().push(request);
    }

    pub fn requests(&self) -> Vec<Vec<u8>> {
        self.requests.lock().unwrap().clone()
    }

    /// The different requests seen, as text, sorted.
    pub fn distinct(&self) -> Vec<String> {
        let mut all: Vec<String> = self
            .requests()
            .iter()
            .map(|r| String::from_utf8_lossy(r).into_owned())
            .collect();
        all.sort();
        all.dedup();
        all
    }
}

/// Bind to the address a client gets for `localhost`, which may be IPv6.
fn localhost() -> SocketAddr {
    ("localhost", 0)
        .to_socket_addrs()
        .expect("resolve localhost")
        .next()
        .expect("localhost has an address")
}

fn serve_tcp(
    bind: SocketAddr,
    handle: impl Fn(&Recording, TcpStream) -> std::io::Result<()> + Clone + Send + 'static,
) -> Recording {
    let listener = TcpListener::bind(bind).expect("bind recording server");
    let recording = Recording::new(listener.local_addr().unwrap());
    let shared = recording.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (shared, handle) = (shared.clone(), handle.clone());
            // An error means that the client went away.
            std::thread::spawn(move || handle(&shared, stream));
        }
    });
    recording
}

fn loopback() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

fn echo(recording: &Recording, mut stream: TcpStream) -> std::io::Result<()> {
    let mut buf = vec![0; 65536];
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        recording.record(buf[..n].to_vec());
        stream.write_all(&buf[..n])?;
    }
}

/// Echoes whatever arrives and records each read.
pub fn tcp_echo() -> Recording {
    serve_tcp(loopback(), echo)
}

/// Like [`tcp_echo`], listening on the address of `localhost`.
pub fn tcp_echo_on_localhost() -> Recording {
    serve_tcp(localhost(), echo)
}

/// Answers every request with an empty 200 and records
/// `METHOD /path HTTP/1.1` followed by a space and the body, if any.
pub fn http() -> Recording {
    serve_tcp(loopback(), |recording, stream| {
        let mut writer = stream.try_clone()?;
        let mut reader = BufReader::new(stream);
        loop {
            let mut request = String::new();
            if reader.read_line(&mut request)? == 0 {
                return Ok(());
            }
            let mut length = 0;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header)?;
                let header = header.trim_end().to_ascii_lowercase();
                if header.is_empty() {
                    break;
                }
                if let Some(value) = header.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body)?;
            let mut line = request.trim_end().as_bytes().to_vec();
            if !body.is_empty() {
                line.push(b' ');
                line.extend(body);
            }
            recording.record(line);
            writer.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")?;
        }
    })
}

/// Answers every command with `+OK` and records it as space-separated words.
pub fn redis() -> Recording {
    fn number(reader: &mut impl BufRead) -> std::io::Result<Option<usize>> {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        // "*2" or "$4"
        line.get(1..)
            .and_then(|n| n.trim_end().parse().ok())
            .map(Some)
            .ok_or_else(|| std::io::ErrorKind::InvalidData.into())
    }
    serve_tcp(loopback(), |recording, stream| {
        let mut writer = stream.try_clone()?;
        let mut reader = BufReader::new(stream);
        while let Some(count) = number(&mut reader)? {
            let mut words = Vec::new();
            for _ in 0..count {
                let length = number(&mut reader)?.unwrap_or(0);
                let mut word = vec![0; length + 2];
                reader.read_exact(&mut word)?;
                word.truncate(length);
                words.push(word);
            }
            recording.record(words.join(&b' '));
            writer.write_all(b"+OK\r\n")?;
        }
        Ok(())
    })
}

fn serve_udp(reply: impl Fn(&Recording, &[u8]) -> Option<Vec<u8>> + Send + 'static) -> Recording {
    let socket = UdpSocket::bind(loopback()).expect("bind recording server");
    let recording = Recording::new(socket.local_addr().unwrap());
    let shared = recording.clone();
    std::thread::spawn(move || {
        let mut buf = vec![0; 65536];
        // Receive errors are ICMP reports about clients that are gone.
        loop {
            if let Ok((n, peer)) = socket.recv_from(&mut buf) {
                if let Some(answer) = reply(&shared, &buf[..n]) {
                    let _ = socket.send_to(&answer, peer);
                }
            }
        }
    });
    recording
}

/// Echoes and records every datagram.
pub fn udp_echo() -> Recording {
    serve_udp(|recording, datagram| {
        recording.record(datagram.to_vec());
        Some(datagram.to_vec())
    })
}

/// Answers every query with an empty NOERROR response and records it as
/// `name type rd`, for example `example.com 28 true`.
pub fn dns() -> Recording {
    serve_udp(|recording, query| {
        let recursion = query.get(2)? & 1 != 0;
        let mut name = Vec::new();
        let mut pos = 12;
        loop {
            let length = usize::from(*query.get(pos)?);
            pos += 1;
            if length == 0 {
                break;
            }
            if !name.is_empty() {
                name.push(b'.');
            }
            name.extend(query.get(pos..pos + length)?);
            pos += length;
        }
        let query_type = u16::from_be_bytes([*query.get(pos)?, *query.get(pos + 1)?]);
        name.extend(format!(" {query_type} {recursion}").into_bytes());
        recording.record(name);

        let mut answer = query[..pos + 4].to_vec();
        answer[2] |= 0x80; // QR
        answer[3] = 0x80; // RA, NOERROR
        answer[6..12].fill(0); // no answer, authority or additional records
        Some(answer)
    })
}
