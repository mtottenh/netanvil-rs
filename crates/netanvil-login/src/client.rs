//! Logging in at a leader.

use std::fmt;
use std::future::Future;
use std::io;
use std::str::FromStr;
use std::time::{Duration, SystemTime};

use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper::{header, Request, StatusCode};
use hyper_util::rt::TokioIo;
use netanvil_certs::{Address, Details, Lifetime, Visitor};
use netanvil_serve::{connection, ApiResponse, Service, LOGIN_PATH, LOGIN_PROTOCOL};
use rustls::pki_types::ServerName;
use rustls::{AlertDescription, InvalidMessage};
use serde::Serialize;
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::{interval, timeout};
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

use crate::messages::{Again, Next, Reply};
use crate::{Prover, Start};

/// How long its answer can take. It may have to ask somebody else, or to wait for its disk.
const PATIENCE_FOR_ANSWER: Duration = Duration::from_secs(60);

/// More than any answer needs.
const MAX_ANSWER_BYTES: usize = 64 * 1024;

const NO_LOGIN: &str = "nobody can log in there: it is something else than a leader daemon, or \
                        one of an older release";

/// Why there is no certificate.
#[derive(Debug)]
pub struct LoginError {
    /// Whether the leader does not accept this name with this proof. Nobody hears more about
    /// that, as anybody can ask.
    pub is_refused: bool,
    /// This can have the words of the leader in it, and nobody has looked at them.
    pub why: String,
}

impl From<String> for LoginError {
    fn from(why: String) -> Self {
        let is_refused = false;
        Self { is_refused, why }
    }
}

/// Where a leader listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leader {
    host: Address,
    port: u16,
}

impl Leader {
    /// How long it can take until there is a connection.
    pub const PATIENCE: Duration = Duration::from_secs(10);
    /// How long after a connection the next one is tried, if none is open by then. RFC 8305
    /// recommends this for the addresses of a host.
    pub const PAUSE: Duration = Duration::from_millis(250);

    pub fn new(host: Address, port: u16) -> Self {
        Self { host, port }
    }

    /// `leader.example:8080`, or with this port if it names none. The error does not repeat
    /// the text, as somebody may have put a password into it.
    pub fn parse(leader: &str, port: u16) -> Result<Self, String> {
        let error = || {
            let hint = match leader.is_ascii() {
                true => "",
                false => ". Write a name with other letters as DNS does, beginning with xn--",
            };
            format!(
                "it has to be HOST or HOST:PORT, as in leader.example:{port} or \
                 [2001:db8::1]:{port}{hint}"
            )
        };
        // Neither of them has a port, although there are colons in the second one.
        let without_port = leader.strip_prefix('[').and_then(|l| l.strip_suffix(']'));
        if let Ok(host) = Address::from_str(without_port.unwrap_or(leader)) {
            return Ok(Self { host, port });
        }
        let parts = leader.rsplit_once(':');
        let parts = parts.and_then(|(host, port)| Some((host, port.parse().ok()?)));
        let (host, port) = parts.ok_or_else(error)?;
        let host = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        let host = host.parse().map_err(|_| error())?;
        Ok(Self { host, port })
    }

    pub fn host(&self) -> String {
        self.host.to_string()
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Get a certificate there for the key of this request, in PEM form. `prover` shows who
    /// that is.
    pub async fn log_in(
        &self,
        visitor: &Visitor,
        name: &str,
        request: String,
        prover: &mut dyn Prover,
    ) -> Result<String, LoginError> {
        let first = Connection::open(self, visitor).await?;
        let start = Start::new(name, request, first.id, prover)?;
        let mut reply = first.say(self, &start).await?;
        loop {
            let Again {
                id,
                after,
                reply: asked,
            } = match reply {
                Reply::Certificate(certificate) => return Ok(certificate),
                Reply::Again(again) => again,
            };
            let answer = prover.answer(asked)?;
            tokio::time::sleep(Duration::from_secs(after)).await;
            let next = Connection::open(self, visitor).await?;
            let message = Next {
                version: Start::VERSION,
                id,
                message: answer(&start.binding(next.id))?,
            };
            reply = next.say(self, &message).await?;
        }
    }
}

/// As in a URL.
impl fmt::Display for Leader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let host = self.host();
        match host.contains(':') {
            true => write!(f, "[{host}]:{}", self.port),
            false => write!(f, "{host}:{}", self.port),
        }
    }
}

/// A connection for one message.
struct Connection {
    stream: TlsStream<TcpStream>,
    /// See [`connection`].
    id: [u8; 32],
}

impl Connection {
    async fn open(leader: &Leader, visitor: &Visitor) -> Result<Self, String> {
        let host = leader.host();
        let name = ServerName::try_from(host.clone()).map_err(|e| format!("{host}: {e}"))?;
        let port = leader.port;
        let connector = TlsConnector::from(visitor.config());
        let connect = || {
            let (host, name, connector) = (host.clone(), name.clone(), connector.clone());
            async move {
                let stream = TcpStream::connect((host.as_str(), port)).await?;
                connector.connect(name, stream).await
            }
        };
        let stream = first_open(connect).await;
        let stream = stream.map_err(|why| match why {
            NotOpen::Silent => format!("{leader} does not answer"),
            NotOpen::Closed(e) => format!(
                "{leader} closes connections before they are open: {e}. It may have more of them \
                 than it has time for"
            ),
            NotOpen::Failed(e) => format!("{leader}: {}", meaning(&e)),
        })?;
        let tls = stream.get_ref().1;
        // Another service may not even look at what we have asked for.
        if tls.alpn_protocol() != Some(LOGIN_PROTOCOL) {
            return Err(format!("{leader}: {NO_LOGIN}"));
        }
        let id = connection(tls).map_err(|e| format!("{leader}: {e}"))?;
        Ok(Self { stream, id })
    }

    /// Send the only message, and get the answer.
    async fn say(self, leader: &Leader, message: &impl Serialize) -> Result<Reply, LoginError> {
        let message = serde_json::to_vec(message).map_err(|e| e.to_string())?;
        let answer = timeout(PATIENCE_FOR_ANSWER, self.exchange(leader, message)).await;
        let answer = answer.map_err(|_| format!("{leader} does not answer"))?;
        let (status, answer) = answer.map_err(|e| match e.is::<LengthLimitError>() {
            true => format!("the answer of {leader} is too long"),
            false => format!(
                "{leader} has not answered: {e}. It waits for {} s, for example until somebody \
                 has typed a passphrase. Try it again",
                Service::LOGIN_TIMEOUT.as_secs()
            ),
        })?;
        if status.is_success() {
            let reply = serde_json::from_slice(&answer);
            return reply
                .map_err(|e| format!("nobody understands the answer of {leader}: {e}").into());
        }
        let refusal = serde_json::from_slice::<ApiResponse>(&answer).ok();
        let why = refusal.and_then(|refusal| refusal.error);
        let why = why.unwrap_or_else(|| format!("HTTP status {status}"));
        Err(LoginError {
            is_refused: status == StatusCode::FORBIDDEN,
            why: format!("{leader}: {why}"),
        })
    }

    async fn exchange(
        self,
        leader: &Leader,
        message: Vec<u8>,
    ) -> Result<(StatusCode, Bytes), Box<dyn std::error::Error + Send + Sync>> {
        let (mut sender, connection) = http1::handshake(TokioIo::new(self.stream)).await?;
        let request = Request::post(LOGIN_PATH)
            .header(header::HOST, leader.to_string())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(message)))?;
        let talk = async {
            let answer = sender.send_request(request).await?;
            let status = answer.status();
            let body = Limited::new(answer.into_body(), MAX_ANSWER_BYTES);
            Ok((status, body.collect().await?.to_bytes()))
        };
        // It has to be polled for anything to happen, and may end first.
        let connection = async {
            let _ = connection.await;
            std::future::pending().await
        };
        tokio::select! {
            answer = talk => answer,
            never = connection => never,
        }
    }
}

/// Why there is no connection.
#[derive(Debug)]
enum NotOpen {
    /// Nobody has answered in time.
    Silent,
    /// The other side has closed some of them, and not answered on the others.
    Closed(io::Error),
    /// It would be the same with another one.
    Failed(io::Error),
}

/// The first of several connections that is open. A leader to which more strangers connect
/// than it has time for serves a new one at once or hardly ever, and closes some of the others
/// after a while. So this tries another one after each pause, and leaves those before it open,
/// as it can also be the way that is long.
async fn first_open<T, F>(connect: impl Fn() -> F) -> Result<T, NotOpen>
where
    T: Send + 'static,
    F: Future<Output = io::Result<T>> + Send + 'static,
{
    let mut closed = None;
    let first = async {
        let mut pause = interval(Leader::PAUSE);
        let mut attempts = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                Some(attempt) = attempts.join_next() => {
                    match attempt.expect("an attempt does not panic") {
                        Err(e) if is_closed(&e) => closed = Some(e),
                        ended => return ended,
                    }
                }
                _ = pause.tick() => {
                    attempts.spawn(connect());
                }
            }
        }
    };
    match timeout(Leader::PATIENCE, first).await {
        Ok(ended) => ended.map_err(NotOpen::Failed),
        Err(_) => Err(closed.map_or(NotOpen::Silent, NotOpen::Closed)),
    }
}

/// Whether the other side has closed a connection without saying why.
fn is_closed(error: &io::Error) -> bool {
    use io::ErrorKind::{BrokenPipe, ConnectionReset, UnexpectedEof};
    [BrokenPipe, ConnectionReset, UnexpectedEof].contains(&error.kind())
}

/// What an error means for somebody who wants to log in.
fn meaning(error: &io::Error) -> String {
    use rustls::Error::{AlertReceived, InvalidMessage as Invalid, Other};
    let tls = error.get_ref().and_then(|e| e.downcast_ref());
    match tls {
        // From the `Visitor`, about the certificate.
        Some(Other(why)) => why.to_string(),
        Some(Invalid(InvalidMessage::InvalidContentType)) => {
            "it does not use TLS, so it is something else, or a leader of an older release".into()
        }
        Some(AlertReceived(
            AlertDescription::NoApplicationProtocol
            | AlertDescription::ProtocolVersion
            | AlertDescription::HandshakeFailure
            | AlertDescription::CertificateRequired,
        )) => NO_LOGIN.into(),
        Some(e) => e.to_string(),
        None if error.kind() == io::ErrorKind::ConnectionRefused => format!(
            "nothing listens there ({error}). Does the leader daemon run, and is this its port? If \
             it has another one, use HOST:PORT"
        ),
        None => error.to_string(),
    }
}

/// What to tell somebody whose clock differs from that of the leader, which has just signed
/// this certificate. Nobody notices a small difference.
pub fn about_clocks(certificate: &Details, now: SystemTime) -> Option<String> {
    const MUCH: Duration = Duration::from_secs(60);
    let there = certificate.from + Lifetime::HEAD_START.as_duration();
    let (difference, which) = match now.duration_since(there) {
        Ok(behind) => (behind, "behind"),
        Err(ahead) => (ahead.duration(), "ahead of"),
    };
    (difference >= MUCH).then(|| {
        format!(
            "the clock of the leader is {} s {which} that of this machine. If they differ by more \
             than {}, one of them does not accept the certificates of the other",
            difference.as_secs(),
            Lifetime::HEAD_START
        )
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::ErrorKind;

    use netanvil_certs::{Clock, Fingerprint, LeaderCa};
    use tokio::net::TcpListener;
    use tokio::time::{sleep, Instant};

    use super::*;

    /// What becomes of a connection, and after how many milliseconds.
    #[derive(Clone, Copy)]
    enum Fate {
        Open(u64),
        Fails(u64, ErrorKind),
        Silent,
    }

    /// Which connection was the first that was open, after how long, and when each of them has
    /// begun.
    async fn attempts(fate: impl Fn(usize) -> Fate) -> (Result<usize, String>, u128, Vec<u128>) {
        let begun = Instant::now();
        let begins = RefCell::new(Vec::new());
        let connect = || {
            let i = begins.borrow().len();
            begins.borrow_mut().push(begun.elapsed().as_millis());
            let (after, end) = match fate(i) {
                Fate::Open(after) => (after, Ok(i)),
                Fate::Fails(after, kind) => (after, Err(kind)),
                Fate::Silent => (u64::MAX, Ok(i)),
            };
            async move {
                sleep(Duration::from_millis(after)).await;
                end.map_err(io::Error::from)
            }
        };
        let first = first_open(connect).await;
        let first = first.map_err(|why| format!("{why:?}"));
        (first, begun.elapsed().as_millis(), begins.into_inner())
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_connection_that_is_open_counts() {
        use ErrorKind::{BrokenPipe, ConnectionRefused, ConnectionReset, UnexpectedEof};
        use Fate::{Fails, Open, Silent};
        type Expected<'a> = (Result<usize, &'a str>, u128, &'a [u128]);
        let cases: [(&[Fate], Expected); 7] = [
            (&[Open(0)], (Ok(0), 0, &[0])),
            (&[Open(249)], (Ok(0), 249, &[0])),
            // It is a long way to the leader.
            (&[Open(600); 3], (Ok(0), 600, &[0, 250, 500])),
            (&[Silent, Open(300), Open(10)], (Ok(2), 510, &[0, 250, 500])),
            (
                &[Fails(10, ConnectionReset), Open(5)],
                (Ok(1), 255, &[0, 250]),
            ),
            (
                &[
                    Silent,
                    Fails(0, BrokenPipe),
                    Fails(300, UnexpectedEof),
                    Open(1),
                ],
                (Ok(3), 751, &[0, 250, 500, 750]),
            ),
            // Nobody listens there.
            (
                &[Silent, Fails(20, ConnectionRefused)],
                (Err("Failed(Kind(ConnectionRefused))"), 270, &[0, 250]),
            ),
        ];
        for (fates, (first, after, begins)) in cases {
            let expected = (first.map_err(String::from), after, begins.to_vec());
            assert_eq!(attempts(|i| fates[i]).await, expected);
        }
        for (fate, error) in [
            (Silent, "Silent"),
            (Fails(1, UnexpectedEof), "Closed(Kind(UnexpectedEof))"),
        ] {
            let (first, after, begins) = attempts(|_| fate).await;
            assert_eq!((first, after), (Err(error.into()), 10_000));
            assert_eq!(begins, Vec::from_iter((0..=40).map(|i| i * 250)));
        }
    }

    /// One accepts nobody, and another one hangs up on everybody.
    #[tokio::test(start_paused = true)]
    async fn a_client_hears_that_it_gets_no_connection() {
        let nobody = LeaderCa::Fingerprint(Fingerprint::of(b"a CA"));
        let visitor = Visitor::new(nobody, Clock::system());
        for (accepts, expected) in [
            (false, "does not answer"),
            (true, "closes connections before they are open: "),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let leader = Leader::parse(&addr, 0).unwrap();
            let hang_up = async {
                loop {
                    match accepts {
                        true => drop(listener.accept().await.unwrap()),
                        false => std::future::pending().await,
                    }
                }
            };
            let opened = tokio::select! {
                opened = Connection::open(&leader, &visitor) => opened,
                never = hang_up => never,
            };
            let error = opened.map(|_| ()).unwrap_err();
            assert!(error.starts_with(&format!("{addr} {expected}")), "{error}");
        }
    }

    #[test]
    fn a_leader_has_a_host_and_a_port() {
        for (given, shown) in [
            ("leader.example", "leader.example:8080"),
            ("Leader.Example:9000", "leader.example:9000"),
            ("10.0.0.5", "10.0.0.5:8080"),
            ("10.0.0.5:9000", "10.0.0.5:9000"),
            ("::1", "[::1]:8080"),
            ("[::1]", "[::1]:8080"),
            ("[::1]:9000", "[::1]:9000"),
            ("localhost:0", "localhost:0"),
        ] {
            let leader = Leader::parse(given, 8080).unwrap();
            assert_eq!(leader.to_string(), shown);
            assert_eq!(Leader::parse(shown, 1), Ok(leader));
        }
        for bad in [
            "",
            ":8080",
            "leader.example:",
            "leader.example:http",
            "leader.example:65536",
            "https://leader.example",
            "leader.example/login",
            "ann@leader.example",
            "[::1",
            "[::1]9000",
        ] {
            let error = Leader::parse(bad, 8080).unwrap_err();
            assert!(error.ends_with("or [2001:db8::1]:8080"), "{error}");
        }
        for (secret, word) in [
            ("me:c2VjcmV0@leader:8080", "c2VjcmV0"),
            ("löwe:1:2", "löwe"),
        ] {
            let error = Leader::parse(secret, 8080).unwrap_err();
            assert!(!error.contains(word), "{error}");
            assert_eq!(error.contains("xn--"), !secret.is_ascii(), "{error}");
        }
    }
}
