use std::io::{Error, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use netanvil_types::{read_answer, MAX_SIGNAL_BYTES};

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
    /// Fails unless the URL is one of plain HTTP, without a user name.
    pub fn new(url: &str, field: &str) -> Result<Self, String> {
        // What is sent is taken from the parsed URL, in which everything that
        // could end a line is encoded.
        let url = url::Url::parse(url).map_err(|e| e.to_string())?;
        let host = url.host_str().filter(|_| url.scheme() == "http");
        let host = host.ok_or("only http:// is supported")?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err("a user name or password is not supported".into());
        }
        let port = url.port_or_known_default().unwrap_or(80);
        let addr = format!("{host}:{port}");
        let path = &url[url::Position::BeforePath..url::Position::AfterQuery];
        Ok(Self {
            // Unlike with HTTP/1.1, the server must not send the body in chunks.
            request: format!("GET {path} HTTP/1.0\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
            field: field.to_string(),
            addr,
            timeout: POLL_TIMEOUT,
        })
    }

    /// Poll the endpoint and return the value.
    pub fn poll(&self) -> Result<f64, String> {
        let answer = self.exchange().map_err(|e| e.to_string())?;
        let (status, body) = split_answer(&answer).ok_or("the answer is not HTTP")?;
        read_answer(status, body, &self.field)
    }

    fn exchange(&self) -> std::io::Result<Vec<u8>> {
        let deadline = Instant::now() + self.timeout;
        let left = || {
            let left = deadline.saturating_duration_since(Instant::now());
            match left.is_zero() {
                true => Err(Error::new(ErrorKind::TimedOut, "it takes too long")),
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
        let mut answer = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            stream.set_read_timeout(Some(left()?))?;
            match stream.read(&mut chunk)? {
                0 => break,
                n => answer.extend_from_slice(&chunk[..n]),
            }
            if answer.len() > MAX_ANSWER_BYTES {
                return Err(Error::new(ErrorKind::InvalidData, "the answer is too long"));
            }
        }
        Ok(answer)
    }
}

/// The status and the body of an answer.
fn split_answer(answer: &[u8]) -> Option<(u16, &[u8])> {
    let end = answer.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&answer[..end]).ok()?;
    let mut status_line = head.lines().next()?.split_whitespace();
    status_line.next().filter(|v| v.starts_with("HTTP/"))?;
    Some((status_line.next()?.parse().ok()?, &answer[end + 4..]))
}

/// Poll the endpoint of a test on a thread of its own, so that a slow one does
/// not delay the control loop, which also has to stop the test.
///
/// Whenever the loop asks, it gets the value that came in since it last did.
/// Polling twice per `control_interval` makes sure that there is one.
pub fn make_signal_source(
    poller: HttpSignalPoller,
    control_interval: Duration,
) -> std::io::Result<crate::SignalSourceFn> {
    let field = poller.field.clone();
    let (value_tx, value_rx) = flume::unbounded();
    let (stop_tx, stop_rx) = flume::bounded::<()>(0);
    std::thread::Builder::new()
        .name("netanvil-signal".into())
        .spawn(move || loop {
            let next = Instant::now() + control_interval / 2;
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
            if stop_rx.recv_deadline(next) == Err(flume::RecvTimeoutError::Disconnected) {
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

    fn answer(mut stream: &TcpStream, body: &str) {
        let _ = write!(stream, "HTTP/1.1 200 OK\r\n\r\n{body}");
    }

    #[test]
    fn a_long_answer_is_not_read() {
        let poll = |padding: usize| {
            let url = server(move |stream, _| {
                answer(&stream, &(" ".repeat(padding) + r#"{"load": 1}"#));
            });
            HttpSignalPoller::new(&url, "load").unwrap().poll()
        };
        assert_eq!(poll(10), Ok(1.0));
        assert!(poll(MAX_ANSWER_BYTES).is_err());
    }

    #[test]
    fn only_a_successful_answer_has_a_value() {
        let poll = |head: &'static str, body: &'static str| {
            let url = server(move |mut stream, request| {
                // Like a real server, which decides by the version.
                let _ = match request.contains("HTTP/1.1") && !body.is_empty() {
                    true => write!(
                        stream,
                        "HTTP/1.1 {head}\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
                        body.len()
                    ),
                    false => write!(stream, "HTTP/1.1 {head}\r\n\r\n{body}"),
                };
            });
            HttpSignalPoller::new(&url, "load").unwrap().poll()
        };
        let load = r#"{"load": 7}"#;
        assert_eq!(poll("200 OK", load), Ok(7.0));
        for (head, body, expected) in [
            ("500 Internal Server Error", load, "500"),
            ("302 Found\r\nLocation: /", load, "302"),
            ("200 OK", "", "empty"),
            ("200 OK", r#"{"other": 7}"#, "no such number"),
        ] {
            let error = poll(head, body).unwrap_err();
            assert!(error.contains(expected), "{head}: {error}");
        }
        for answer in [
            "",
            "200",
            "HTTP/1.1 200 OK",
            "HTTP/1.1\r\n\r\n",
            "SSH-2.0 200\r\n\r\n",
        ] {
            assert_eq!(split_answer(answer.as_bytes()), None, "{answer:?}");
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
        assert_eq!(HttpSignalPoller::new(&url, "load").unwrap().poll(), Ok(1.0));
        let request = seen.recv().unwrap();
        assert!(!request.contains("\nInjected"), "{request:?}");
        assert!(request.starts_with("GET /a?b="), "{request:?}");
        assert!(HttpSignalPoller::new("https://localhost/", "load").is_err());
        assert!(HttpSignalPoller::new("localhost", "load").is_err());
        assert!(HttpSignalPoller::new("http://user@localhost/", "load").is_err());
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
        let mut poller = HttpSignalPoller::new(&dripping(), "load").unwrap();
        poller.timeout = Duration::from_millis(300);
        let started = Instant::now();
        assert!(poller.poll().is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_slow_endpoint_does_not_delay_the_caller() {
        let poller = HttpSignalPoller::new(&dripping(), "load").unwrap();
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
        let poller = HttpSignalPoller::new(&url, "load").unwrap();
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

        let poller = HttpSignalPoller::new(&url, "load").unwrap();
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
