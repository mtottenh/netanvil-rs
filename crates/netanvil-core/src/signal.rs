use std::io::{Error, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use netanvil_types::{read_answer, MetricsSource, MAX_SIGNAL_BYTES};

/// Largest accepted answer, with its headers.
const MAX_ANSWER_BYTES: usize = MAX_SIGNAL_BYTES + 64 * 1024;

/// How long one poll may take, from the connect to the end of the answer.
const POLL_TIMEOUT: Duration = Duration::from_secs(2);

/// Polls an external HTTP endpoint for a JSON metric value.
///
/// Used for server-side metrics like proxy load, queue depth, etc.
/// The endpoint must return a JSON object; we extract the named field.
pub struct HttpSignalPoller {
    field: String,
    /// Host and port.
    addr: String,
    request: String,
    timeout: Duration,
}

impl HttpSignalPoller {
    /// Fails for a source that a node [cannot ask](MetricsSource::url_for_node).
    pub fn new(source: &MetricsSource) -> netanvil_types::Result<Self> {
        // What is sent is taken from the parsed URL, in which everything that
        // could end a line is encoded.
        let url = source.url_for_node()?;
        let host = url.host_str().expect("an http URL has a host");
        let port = url.port_or_known_default().unwrap_or(80);
        let addr = format!("{host}:{port}");
        let path = &url[url::Position::BeforePath..url::Position::AfterQuery];
        Ok(Self {
            // Some proxies refuse HTTP/1.0.
            request: format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
            field: source.field.clone(),
            addr,
            timeout: POLL_TIMEOUT,
        })
    }

    /// Poll the endpoint and return the value.
    pub fn poll(&self) -> Result<f64, String> {
        let (status, body) = self.exchange()?;
        read_answer(status, &body, &self.field)
    }

    /// Get the status and the body of the answer.
    fn exchange(&self) -> Result<(u16, Vec<u8>), String> {
        let mut answer = Answer::default();
        self.receive(&mut answer).map_err(|e| match e.kind() {
            // What a socket with a timeout reports depends on the platform.
            ErrorKind::WouldBlock | ErrorKind::TimedOut => "it takes too long".into(),
            _ => e.to_string(),
        })?;
        answer.finish()
    }

    /// Read until the answer is complete or the server closes the connection.
    fn receive(&self, answer: &mut Answer) -> std::io::Result<()> {
        let deadline = netanvil_clock::now() + self.timeout;
        let left = || {
            let left = deadline.saturating_duration_since(netanvil_clock::now());
            match left.is_zero() {
                true => Err(Error::from(ErrorKind::TimedOut)),
                false => Ok(left),
            }
        };
        let mut stream = Err(Error::new(ErrorKind::NotFound, "no such host"));
        for addr in self.addr.to_socket_addrs()? {
            stream = TcpStream::connect_timeout(&addr, left()?);
            if stream.is_ok() {
                break;
            }
        }
        let mut stream = stream?;
        stream.set_write_timeout(Some(left()?))?;
        stream.write_all(self.request.as_bytes())?;
        let mut part = [0; 4096];
        loop {
            stream.set_read_timeout(Some(left()?))?;
            let n = stream.read(&mut part)?;
            let complete = answer.add(&part[..n]);
            if n == 0 || complete.map_err(|e| Error::new(ErrorKind::InvalidData, e))? {
                return Ok(());
            }
        }
    }
}

/// How the end of a body is found.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Framing {
    Length(usize),
    Chunked,
    UntilClose,
}

/// An HTTP/1 answer as far as it has come in.
#[derive(Default)]
struct Answer {
    /// What was received and not used yet.
    received: Vec<u8>,
    total: usize,
    head: Option<(u16, Framing)>,
    body: Vec<u8>,
    complete: bool,
}

impl Answer {
    /// Add what was received. Returns whether the answer is complete.
    fn add(&mut self, part: &[u8]) -> Result<bool, &'static str> {
        self.received.extend_from_slice(part);
        self.total += part.len();
        if self.total > MAX_ANSWER_BYTES {
            return Err("the answer is too long");
        }
        // An interim answer comes before the real one.
        while self.head.is_none_or(|(status, _)| status < 200) {
            let Some(end) = position(&self.received, b"\r\n\r\n") else {
                return Ok(false);
            };
            self.head = Some(read_head(&self.received[..end])?);
            self.received.drain(..end + 4);
        }
        let Some((_, framing)) = self.head else {
            return Ok(false);
        };
        match framing {
            Framing::Length(length) => {
                self.complete = self.received.len() >= length;
                if self.complete {
                    self.received.truncate(length);
                    self.body = std::mem::take(&mut self.received);
                }
            }
            Framing::Chunked => self.complete = self.read_chunks()?,
            Framing::UntilClose => self.body.append(&mut self.received),
        }
        Ok(self.complete)
    }

    /// Move complete chunks to the body. Returns whether the last one is there.
    /// What may follow it says nothing about the signal.
    fn read_chunks(&mut self) -> Result<bool, &'static str> {
        const INVALID: &str = "the answer has an invalid chunk";
        let mut used = 0;
        let last = loop {
            let rest = &self.received[used..];
            let Some(line) = position(rest, b"\r\n") else {
                break false;
            };
            let size = std::str::from_utf8(&rest[..line]).map_err(|_| INVALID)?;
            let size = size.split(';').next().unwrap_or_default().trim();
            // `from_str_radix` would accept a sign.
            if !size.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(INVALID);
            }
            let size = usize::from_str_radix(size, 16).map_err(|_| INVALID)?;
            if size == 0 {
                break true;
            }
            if size > MAX_ANSWER_BYTES {
                return Err("the answer is too long");
            }
            let data = line + 2;
            let Some(end) = rest.get(data + size..data + size + 2) else {
                break false;
            };
            if end != b"\r\n" {
                return Err(INVALID);
            }
            self.body.extend_from_slice(&rest[data..data + size]);
            used += data + size + 2;
        };
        self.received.drain(..used);
        Ok(last)
    }

    /// The status and the body, once nothing more comes.
    fn finish(self) -> Result<(u16, Vec<u8>), String> {
        match self.head {
            None => Err("the answer is not HTTP".into()),
            Some((status, Framing::UntilClose)) => Ok((status, self.body)),
            // Whatever was cut off is not needed to know that it is an error.
            Some((status, _)) if self.complete || status >= 300 => Ok((status, self.body)),
            Some(_) => Err("the answer is cut off".into()),
        }
    }
}

fn position(bytes: &[u8], what: &[u8]) -> Option<usize> {
    bytes.windows(what.len()).position(|w| w == what)
}

/// The status of an answer and how its body ends.
fn read_head(head: &[u8]) -> Result<(u16, Framing), &'static str> {
    const NOT_HTTP: &str = "the answer is not HTTP";
    // Headers that nobody looks at may contain anything.
    let head = String::from_utf8_lossy(head);
    let mut lines = head.split("\r\n");
    let mut status_line = lines.next().unwrap_or_default().split_whitespace();
    let version = status_line.next().filter(|v| v.starts_with("HTTP/1."));
    let status = version.and(status_line.next()).and_then(|s| s.parse().ok());
    let status = status.ok_or(NOT_HTTP)?;
    let mut framing = Framing::UntilClose;
    for (name, value) in lines.filter_map(|line| line.split_once(':')) {
        // Some servers put a space before the colon as well.
        let (name, value) = (name.trim_end(), value.trim());
        if name.eq_ignore_ascii_case("transfer-encoding") {
            if !value.eq_ignore_ascii_case("chunked") {
                return Err("the answer has an unknown transfer encoding");
            }
            // It counts more than a length.
            framing = Framing::Chunked;
        } else if name.eq_ignore_ascii_case("content-length") && framing != Framing::Chunked {
            let length = value
                .parse()
                .map_err(|_| "the answer has an invalid length")?;
            if ![Framing::UntilClose, Framing::Length(length)].contains(&framing) {
                return Err("the answer has two lengths");
            }
            framing = Framing::Length(length);
        }
    }
    Ok((status, framing))
}

/// The thread that polls asks its server by the real clock, while a simulated
/// test of an hour is over in a moment.
///
/// # Panics
///
/// On a simulated clock.
pub(crate) fn needs_the_real_clock() {
    assert!(
        !netanvil_clock::is_simulated(),
        "`external_metrics` is polled on a thread of its own, by the real clock. A test on a \
         simulated clock gives its signals with `pushed_signal_source`, at the times at which \
         it schedules them"
    );
}

/// Poll the endpoint of a test on a thread of its own, so that a slow one does
/// not delay the control loop, which also has to stop the test.
///
/// Whenever the loop asks, it gets the value that came in since it last did.
/// Polling twice per `control_interval` makes sure that there is one.
///
/// # Panics
///
/// On a simulated clock, which a thread of the system does not follow.
pub fn make_signal_source(
    poller: HttpSignalPoller,
    control_interval: Duration,
) -> std::io::Result<crate::SignalSourceFn> {
    needs_the_real_clock();
    let field = poller.field.clone();
    let (value_tx, value_rx) = flume::unbounded();
    let (stop_tx, stop_rx) = flume::bounded::<()>(0);
    std::thread::Builder::new()
        .name("netanvil-signal".into())
        .spawn(move || loop {
            let next = netanvil_clock::now() + control_interval / 2;
            match poller.poll() {
                Ok(value) => {
                    tracing::debug!(field = %poller.field, value, "external signal polled");
                    let _ = value_tx.send(value);
                }
                Err(e) => {
                    tracing::warn!("cannot get the external signal {:?}: {e}", poller.field)
                }
            }
            // Ends as soon as the source is dropped.
            if netanvil_clock::blocking::recv_deadline(&stop_rx, next)
                == Err(flume::RecvTimeoutError::Disconnected)
            {
                return;
            }
        })?;
    Ok(Box::new(move || {
        let _ends_with_this = &stop_tx;
        let latest = value_rx.try_iter().last();
        latest
            .map(|value| (field.clone(), value))
            .into_iter()
            .collect()
    }))
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use std::net::TcpListener;

    /// Runs `serve` for each connection, after the request, which it gets.
    fn server(serve: impl Fn(TcpStream, String) + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = [0; 4096];
                let n = stream.read(&mut request).unwrap_or(0);
                serve(stream, String::from_utf8_lossy(&request[..n]).into());
            }
        });
        url
    }

    fn poller_of(url: &str) -> netanvil_types::Result<HttpSignalPoller> {
        HttpSignalPoller::new(&MetricsSource {
            url: url.into(),
            field: "load".into(),
        })
    }

    fn answer(mut stream: &TcpStream, body: &str) {
        let _ = write!(stream, "HTTP/1.1 200 OK\r\n\r\n{body}");
    }

    #[test]
    fn a_long_answer_is_not_read() {
        let poll = |padding: usize| {
            let url = server(move |stream, _| {
                answer(&stream, &(" ".repeat(padding) + r#"{"load": 1}"#));
            });
            poller_of(&url).unwrap().poll()
        };
        assert_eq!(poll(10), Ok(1.0));
        assert!(poll(MAX_ANSWER_BYTES).is_err());
    }

    /// Poll a server that sends this and then keeps the connection open, or not.
    fn poll(answer: &str, keeps_open: bool) -> Result<f64, String> {
        let answer = answer.to_string();
        let url = server(move |mut stream, request| {
            assert!(request.starts_with("GET / HTTP/1.1\r\n"), "{request}");
            // In parts, so that it is not received in one piece.
            for part in answer.as_bytes().chunks(7) {
                let _ = stream.write_all(part);
                std::thread::sleep(Duration::from_millis(1));
            }
            if keeps_open {
                let _ = stream.read(&mut [0; 1]);
            }
        });
        let mut poller = poller_of(&url).unwrap();
        poller.timeout = Duration::from_secs(10);
        poller.poll()
    }

    #[test]
    fn the_end_of_an_answer_is_known_without_the_end_of_the_connection() {
        let load = r#"{"load": 7}"#;
        for (keeps_open, answer) in [
            (false, format!("HTTP/1.1 200 OK\r\n\r\n{load}")),
            (true, format!("HTTP/1.1 200 OK\r\ncontent-length: 11\r\n\r\n{load}")),
            (true, format!("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{load}")),
            (true, format!("HTTP/1.1 200 OK\r\nContent-Length : 11\r\n\r\n{load}")),
            (true, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                    4\r\n{\"lo\r\n007;a=b\r\nad\": 7}\r\n0\r\n\r\n".into()),
        ] {
            assert_eq!(poll(&answer, keeps_open), Ok(7.0), "{answer}");
        }
    }

    #[test]
    fn a_header_need_not_be_text() {
        let head = b"HTTP/1.1 200 OK\r\nX-Place: K\xf6ln\r\nContent-Length: 2";
        assert_eq!(read_head(head), Ok((200, Framing::Length(2))));
    }

    #[test]
    fn only_a_successful_and_complete_answer_has_a_value() {
        let load = r#"{"load": 7}"#;
        for (head, body, expected) in [
            ("500 Internal Server Error", load, "500"),
            (
                "500 Internal Server Error\r\nContent-Length: 99",
                load,
                "500",
            ),
            ("426 Upgrade Required\r\nContent-Length: 0", "", "426"),
            ("302 Found\r\nLocation: /", load, "302"),
            ("200 OK", "", "empty"),
            ("200 OK\r\nContent-Length: 0", "", "empty"),
            ("200 OK", r#"{"other": 7}"#, "no such number"),
            // Another number could have followed.
            ("200 OK\r\nContent-Length: 12", load, "cut off"),
            (
                "200 OK\r\nTransfer-Encoding: chunked",
                "b\r\n{\"load\": 7}\r\n",
                "cut off",
            ),
            ("200 OK\r\nTransfer-Encoding: chunked", load, "cut off"),
            (
                "200 OK\r\nTransfer-Encoding: chunked",
                "+b\r\n{\"load\": 7}\r\n",
                "invalid chunk",
            ),
            (
                "200 OK\r\nTransfer-Encoding: chunked",
                "3\r\n{\"load\": 7}\r\n",
                "invalid chunk",
            ),
            // Complete, but longer than it says.
            (
                "200 OK\r\nTransfer-Encoding: chunked",
                "b\r\n{\"load\": 7}xx0\r\n\r\n",
                "invalid chunk",
            ),
            (
                "200 OK\r\nTransfer-Encoding: chunked",
                "ffffffff\r\n",
                "too long",
            ),
            (
                "200 OK\r\nTransfer-Encoding: gzip, chunked",
                load,
                "unknown transfer",
            ),
            ("200 OK\r\nContent-Length: x", load, "invalid length"),
            (
                "200 OK\r\nContent-Length: 1\r\nContent-Length: 11",
                load,
                "two lengths",
            ),
        ] {
            let error = poll(&format!("HTTP/1.1 {head}\r\n\r\n{body}"), false).unwrap_err();
            assert!(error.contains(expected), "{head}: {error}");
        }
        for answer in [
            "",
            "200",
            "HTTP/1.1 200 OK",
            "HTTP/1.1\r\n\r\n",
            "SSH-2.0 200\r\n\r\n",
        ] {
            let error = poll(answer, false).unwrap_err();
            assert_eq!(error, "the answer is not HTTP", "{answer:?}");
        }
    }

    #[test]
    fn a_url_cannot_add_headers() {
        let (seen_tx, seen) = flume::unbounded();
        let url = server(move |stream, request| {
            answer(&stream, r#"{"load": 1}"#);
            seen_tx.send(request).unwrap();
        });
        let url = format!("{url}a?b=\r\nInjected: 1 \r\n#c");
        assert_eq!(poller_of(&url).unwrap().poll(), Ok(1.0));
        let request = seen.recv().unwrap();
        assert!(!request.contains("\nInjected"), "{request:?}");
        assert!(request.starts_with("GET /a?b="), "{request:?}");
        assert!(poller_of("https://localhost/").is_err());
        assert!(poller_of("localhost").is_err());
        assert!(poller_of("http://user@localhost/").is_err());
    }

    #[test]
    fn silence_is_called_slow() {
        let url = server(|mut stream, _| {
            let _ = stream.read(&mut [0; 1]);
        });
        let mut poller = poller_of(&url).unwrap();
        poller.timeout = Duration::from_millis(200);
        assert_eq!(poller.poll(), Err("it takes too long".into()));
    }

    /// Something always comes, but never the end.
    fn dripping() -> String {
        server(|mut stream, _| {
            answer(&stream, "");
            while stream.write_all(b" ").is_ok() {
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    }

    #[test]
    fn the_whole_answer_has_one_deadline() {
        let mut poller = poller_of(&dripping()).unwrap();
        poller.timeout = Duration::from_millis(300);
        let started = Instant::now();
        assert_eq!(poller.poll(), Err("it takes too long".into()));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_slow_endpoint_does_not_delay_the_caller() {
        let poller = poller_of(&dripping()).unwrap();
        let mut source = make_signal_source(poller, Duration::from_secs(1)).unwrap();
        let started = Instant::now();
        assert!(source().is_empty());
        assert!(started.elapsed() < POLL_TIMEOUT / 2);
    }

    #[test]
    fn each_value_is_returned_once_and_polling_ends_with_the_source() {
        let (polled_tx, polled) = flume::unbounded();
        let url = server(move |stream, _| {
            answer(&stream, r#"{"load": 7}"#);
            let _ = polled_tx.send(());
        });
        let poller = poller_of(&url).unwrap();
        // The next poll is far away.
        let mut source = make_signal_source(poller, Duration::from_secs(3600)).unwrap();
        let started = Instant::now();
        let first = loop {
            let signals = source();
            if !signals.is_empty() || started.elapsed() > Duration::from_secs(20) {
                break signals;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(first, [("load".to_string(), 7.0)]);
        assert!(source().is_empty(), "not a new value");
        drop(source);

        let poller = poller_of(&url).unwrap();
        let source = make_signal_source(poller, Duration::from_millis(100)).unwrap();
        for _ in 0..3 {
            polled.recv_timeout(Duration::from_secs(20)).unwrap();
        }
        drop(source);
        std::thread::sleep(Duration::from_millis(200));
        polled.drain();
        std::thread::sleep(Duration::from_millis(300));
        assert!(polled.is_empty(), "still polling");
    }
}
