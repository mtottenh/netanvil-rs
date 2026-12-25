//! How the leader reaches its agents, and what goes wrong between two certificates.

use std::collections::HashMap;
use std::error::Error;
use std::future::Future;
use std::io;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use netanvil_proto::cluster::{
    NodeDescription, PrepareRequest, RateRequest, Refusal, RefusalCode, ReportRequest,
    StartRequest, StopRequest, TestOutcome, TestReport, TestRequest,
};
use netanvil_serve::{timestamp, Credentials, Kind, Mark, Name, MAX_BODY_BYTES};
use netanvil_types::text::printable;
use reqwest::header::CONTENT_TYPE;
use reqwest::tls::TlsInfo;
use reqwest::{RequestBuilder, Response};
use rustls::pki_types::UnixTime;
use rustls::{AlertDescription, CertificateError};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Largest accepted answer. The longest are reports, usually with less than
/// 100 KB, and what somebody gets who begins to watch a test.
const MAX_ANSWER_BYTES: usize = 8 * 1024 * 1024;

/// How many connections are tried for a request, if they end before it is sent.
const MAX_CONNECTIONS: usize = 5;

/// Why a request to an agent had no success. Often in the agent's own words.
#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    /// It is unknown whether the agent carried the request out.
    #[error("{}", printable(.0))]
    NoAnswer(String),
    /// The agent did not carry the request out.
    #[error("{}", printable(message))]
    Refused { code: RefusalCode, message: String },
}

/// The requests of `netanvil_proto::cluster`, to the agent at an address.
///
/// Implementations need no timeouts: the caller drops a future that takes too
/// long.
pub trait NodeClient {
    /// The name in the certificate of the agent there, once it has answered. All
    /// later answers come from the same one. The certificate can have none, see
    /// `netanvil-cli-certs(1)`.
    fn certificate(&self, _addr: &str) -> Option<Name> {
        None
    }

    fn describe(&self, addr: &str) -> impl Future<Output = Result<NodeDescription, NodeError>>;
    fn prepare(
        &self,
        addr: &str,
        request: &PrepareRequest,
    ) -> impl Future<Output = Result<(), NodeError>>;
    fn start(
        &self,
        addr: &str,
        request: &StartRequest,
    ) -> impl Future<Output = Result<(), NodeError>>;
    fn set_rate(
        &self,
        addr: &str,
        request: &RateRequest,
    ) -> impl Future<Output = Result<(), NodeError>>;
    fn report(
        &self,
        addr: &str,
        request: &ReportRequest,
    ) -> impl Future<Output = Result<TestReport, NodeError>>;
    fn stop(
        &self,
        addr: &str,
        request: &StopRequest,
    ) -> impl Future<Output = Result<(), NodeError>>;
    fn result(
        &self,
        addr: &str,
        request: &TestRequest,
    ) -> impl Future<Output = Result<TestOutcome, NodeError>>;
}

/// The two sides of a connection, as errors call them.
pub(crate) struct Sides {
    /// Whoever sends the requests, and with which certificate.
    pub this: &'static str,
    pub certificate: &'static str,
    pub kind: Kind,
    /// Whoever answers them.
    pub other: &'static str,
    pub other_kind: Kind,
}

/// Connections to services with a certificate, from somebody with another one.
pub(crate) struct Https {
    pub client: reqwest::Client,
    sides: Sides,
    /// When the certificate of this side ends.
    until: SystemTime,
}

/// Why nobody has answered.
pub(crate) struct NoAnswer {
    /// What it means, if that is known.
    pub meaning: Option<String>,
    pub error: reqwest::Error,
}

impl From<NoAnswer> for NodeError {
    fn from(NoAnswer { meaning, error }: NoAnswer) -> Self {
        Self::NoAnswer(meaning.unwrap_or_else(|| chain(&error)))
    }
}

impl Https {
    /// The `credentials` decide who may answer. `patience` is for each part of an
    /// answer, unless whoever sends a request has a time of their own for it.
    pub fn new(
        credentials: Credentials,
        sides: Sides,
        patience: Option<Duration>,
    ) -> Result<Self, String> {
        let mut client = reqwest::Client::builder()
            .use_preconfigured_tls((*credentials.tls).clone())
            // These are not web sites: a proxy for those cannot reach them.
            .no_proxy()
            // Nor do they send anybody anywhere else.
            .redirect(reqwest::redirect::Policy::none())
            .tls_info(true);
        if let Some(patience) = patience {
            client = client.read_timeout(patience);
        }
        let client = client.build();
        Ok(Self {
            client: client.map_err(|e| format!("cannot set up the HTTP client: {}", chain(&e)))?,
            sides,
            until: credentials.until,
        })
    }

    /// The beginning of the answer.
    pub async fn send(&self, request: RequestBuilder) -> Result<Response, NoAnswer> {
        let send = async || {
            let request = request.try_clone().expect("its body is not a stream");
            request.send().await
        };
        until_sent(send).await.map_err(|e| self.no_answer(e))
    }

    /// The rest of it. An error in it if there is too much.
    pub async fn body(&self, mut answer: Response) -> Result<Result<Vec<u8>, String>, NoAnswer> {
        let mut body = Vec::new();
        while let Some(chunk) = answer.chunk().await.map_err(|e| self.no_answer(e))? {
            if body.len() + chunk.len() > MAX_ANSWER_BYTES {
                let message = format!("the answer is longer than {MAX_ANSWER_BYTES} bytes");
                return Ok(Err(message));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Ok(body))
    }

    fn no_answer(&self, error: reqwest::Error) -> NoAnswer {
        NoAnswer {
            meaning: self.meaning(&error),
            error,
        }
    }

    fn meaning(&self, error: &reqwest::Error) -> Option<String> {
        let other = self.sides.other;
        match causes::<rustls::Error>(error).next() {
            Some(e) => meaning(e, &self.sides, self.until, SystemTime::now()),
            None if !is_closed(error) => None,
            None if error.is_connect() => Some(format!(
                "it closed the connection without showing a certificate, so it is something else \
                 than {other}, or has too many connections"
            )),
            None => Some(
                "it closed the connection before all of its answer was there, and did not say \
                 why. It may have been stopped, or have too many connections: see its log"
                    .into(),
            ),
        }
    }
}

/// Agents reached over HTTPS, with certificates on both sides. Made for one test:
/// an answer from another agent than the first one at an address is an error.
pub struct HttpNodeClient {
    https: Https,
    /// The name in the certificate that each address has shown.
    names: Mutex<HashMap<String, Option<Name>>>,
}

const LEADER_AND_AGENT: Sides = Sides {
    this: "this leader",
    certificate: "the certificate of this leader",
    kind: Kind::Leader,
    other: "an agent",
    other_kind: Kind::Agent,
};

impl HttpNodeClient {
    /// The `credentials` are those of the leader. They decide whom it believes to
    /// be an agent.
    pub fn new(credentials: Credentials) -> Result<Self, String> {
        Ok(Self {
            https: Https::new(credentials, LEADER_AND_AGENT, None)?,
            names: Mutex::default(),
        })
    }

    async fn command<T: DeserializeOwned>(
        &self,
        addr: &str,
        command: &str,
        request: &impl Serialize,
    ) -> Result<T, NodeError> {
        let url = format!("https://{addr}/cluster/{command}");
        let request = self.https.client.post(url).json(request);
        self.answer(addr, request).await
    }

    async fn order(
        &self,
        addr: &str,
        command: &str,
        request: &impl Serialize,
    ) -> Result<(), NodeError> {
        let _: serde_json::Value = self.command(addr, command, request).await?;
        Ok(())
    }

    async fn answer<T: DeserializeOwned>(
        &self,
        addr: &str,
        request: RequestBuilder,
    ) -> Result<T, NodeError> {
        serde_json::from_slice(&self.body(addr, request).await?)
            .map_err(|e| NodeError::NoAnswer(format!("cannot understand the answer: {e}")))
    }

    /// The body of a successful answer from the agent there.
    async fn body(&self, addr: &str, request: RequestBuilder) -> Result<Vec<u8>, NodeError> {
        let answer = self.https.send(request).await?;
        self.check_name(addr, &answer)?;
        let status = answer.status();
        let body = self
            .https
            .body(answer)
            .await?
            .map_err(NodeError::NoAnswer)?;
        if status.is_success() {
            return Ok(body);
        }
        match serde_json::from_slice::<Refusal>(&body) {
            Ok(refusal) => Err(NodeError::Refused {
                code: refusal.code,
                message: refusal.error,
            }),
            // For example without permission.
            Err(_) => Err(NodeError::NoAnswer(
                match serde_json::from_slice::<OtherError>(&body) {
                    Ok(OtherError { error }) => format!("HTTP status {status}: {error}"),
                    Err(_) => format!("HTTP status {status}"),
                },
            )),
        }
    }

    /// Whether this comes from the agent that has answered first. What an agent says
    /// about itself proves nothing, but its certificate was checked.
    fn check_name(&self, addr: &str, answer: &reqwest::Response) -> Result<(), NodeError> {
        let info = answer.extensions().get::<TlsInfo>();
        let certificate = info.and_then(TlsInfo::peer_certificate);
        let Some(Ok(mark)) = certificate.map(Mark::read) else {
            let why = "nobody can read its certificate";
            return Err(NodeError::NoAnswer(why.into()));
        };
        let name = mark.map(|mark| mark.name);
        let mut names = self.names.lock().unwrap();
        let known = names.entry(addr.into()).or_default();
        match &known {
            Some(first) if name.as_ref() != Some(first) => {
                let other = name.map_or("nobody".into(), |name| name.to_string());
                Err(NodeError::NoAnswer(format!(
                    "this answer comes from an agent with the certificate of {other}, but the \
                     test has begun with the one of {first}"
                )))
            }
            _ => {
                *known = name;
                Ok(())
            }
        }
    }
}

/// Whether the other side has closed the connection.
fn is_closed(error: &(dyn Error + 'static)) -> bool {
    use io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
    let closed = [
        BrokenPipe,
        ConnectionAborted,
        ConnectionReset,
        UnexpectedEof,
    ];
    let by_hyper = |e: &hyper::Error| e.is_incomplete_message() || e.is_canceled();
    causes(error).any(|e: &io::Error| closed.contains(&e.kind())) || causes(error).any(by_hyper)
}

/// Send a request, over another connection if one ends before it has taken the request.
///
/// An agent looks at the certificate of the leader last, so it can refuse a connection
/// that is ready for the leader. A request on its way gets to know why, but one that
/// comes just too late only hears that it was not sent. Then the next one can tell, and
/// no agent carries out anything twice.
async fn until_sent<T, E: Error + 'static>(send: impl AsyncFn() -> Result<T, E>) -> Result<T, E> {
    for _ in 1..MAX_CONNECTIONS {
        match send().await {
            Err(e) if is_too_late(&e) => {}
            result => return result,
        }
    }
    send().await
}

/// Whether a request was not sent, and nobody says why.
pub(crate) fn is_too_late(error: &(dyn Error + 'static)) -> bool {
    let was_sent = !causes(error).any(hyper::Error::is_canceled);
    !was_sent && causes::<rustls::Error>(error).next().is_none()
}

/// An error that is not about a command.
#[derive(Deserialize)]
pub(crate) struct OtherError {
    pub error: String,
}

/// An error with its causes. That of reqwest says what failed, not why.
fn chain(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text = format!("{text}: {cause}");
        source = cause.source();
    }
    text
}

/// Those of an error and its causes that have this type.
fn causes<'a, T: Error + 'static>(error: &'a (dyn Error + 'static)) -> impl Iterator<Item = &'a T> {
    let all = std::iter::successors(Some(error), |&error| {
        // One of these does not say that what is in it is its cause.
        match error.downcast_ref().and_then(io::Error::get_ref) {
            Some(inside) => Some(inside),
            None => error.source(),
        }
    });
    all.filter_map(|error| error.downcast_ref())
}

/// What it means between these two, and what helps. `until` is when the certificate
/// of this side ends. `None` if the error has to speak for itself.
fn meaning(
    error: &rustls::Error,
    sides: &Sides,
    until: SystemTime,
    now: SystemTime,
) -> Option<String> {
    use rustls::Error::{AlertReceived, InvalidCertificate, InvalidMessage, Other};
    const SAME_CA: &str = "Both need the same ca.crt, and certificates that its CA has signed. \
                           On each of the two machines, 'netanvil-cli certs list' shows which CA \
                           that is, and names what it has not signed";
    const RENEW: &str = "for the next one, on its machine: netanvil-cli certs renew";
    let utc = |time: UnixTime| timestamp(UNIX_EPOCH + Duration::from_secs(time.as_secs()));
    let Sides {
        this,
        certificate,
        kind,
        other,
        other_kind,
    } = sides;
    Some(match error {
        InvalidMessage(rustls::InvalidMessage::InvalidContentType) => {
            format!("it does not use TLS, so it is something else, or {other} of an older release")
        }
        // The names of two CAs can be the same.
        InvalidCertificate(CertificateError::UnknownIssuer | CertificateError::BadSignature) => {
            format!("{this} does not trust the CA of its certificate. {SAME_CA}")
        }
        AlertReceived(AlertDescription::UnknownCA | AlertDescription::DecryptError) => {
            format!("it does not trust the CA of {certificate}. {SAME_CA}")
        }
        InvalidCertificate(CertificateError::ExpiredContext { time, not_after }) => format!(
            "its certificate was valid until {}, and here it is {}. If this clock is right, \
             {RENEW} {other_kind}",
            utc(*not_after),
            utc(*time)
        ),
        InvalidCertificate(CertificateError::NotValidYetContext { time, not_before }) => format!(
            "its certificate is not valid before {}, but here it is {}. Check the clock of this \
             machine",
            utc(*not_before),
            utc(*time)
        ),
        // Whatever is wrong with the dates.
        AlertReceived(AlertDescription::CertificateExpired) if now >= until => format!(
            "{certificate} was valid until {}: {RENEW} {kind}",
            timestamp(until)
        ),
        AlertReceived(AlertDescription::CertificateExpired) => format!(
            "by its clock, {certificate} is not valid now. Here it is {}, and \
             the certificate is valid until {}: check the clock of that machine",
            timestamp(now),
            timestamp(until)
        ),
        // From `netanvil-certs`, about the address and the kind.
        Other(why) => why.to_string(),
        _ => return None,
    })
}

impl NodeClient for HttpNodeClient {
    fn certificate(&self, addr: &str) -> Option<Name> {
        self.names.lock().unwrap().get(addr).cloned()?
    }

    async fn describe(&self, addr: &str) -> Result<NodeDescription, NodeError> {
        let url = format!("https://{addr}/info");
        let body = self.body(addr, self.https.client.get(url)).await?;
        NodeDescription::read(&body).map_err(NodeError::NoAnswer)
    }

    async fn prepare(&self, addr: &str, request: &PrepareRequest) -> Result<(), NodeError> {
        let body = serde_json::to_vec(request).map_err(|e| NodeError::NoAnswer(e.to_string()))?;
        if body.len() > MAX_BODY_BYTES {
            // The agent would close the connection before it is sent.
            return Err(NodeError::Refused {
                code: RefusalCode::Invalid,
                message: format!(
                    "the test has {} bytes, but agents accept no more than {MAX_BODY_BYTES}: \
                     use a smaller plugin or body",
                    body.len()
                ),
            });
        }
        let url = format!("https://{addr}/cluster/prepare");
        let request = self.https.client.post(url);
        let request = request.header(CONTENT_TYPE, "application/json");
        let _: serde_json::Value = self.answer(addr, request.body(body)).await?;
        Ok(())
    }

    async fn start(&self, addr: &str, request: &StartRequest) -> Result<(), NodeError> {
        self.order(addr, "start", request).await
    }

    async fn set_rate(&self, addr: &str, request: &RateRequest) -> Result<(), NodeError> {
        self.order(addr, "rate", request).await
    }

    async fn report(&self, addr: &str, request: &ReportRequest) -> Result<TestReport, NodeError> {
        self.command(addr, "report", request).await
    }

    async fn stop(&self, addr: &str, request: &StopRequest) -> Result<(), NodeError> {
        self.order(addr, "stop", request).await
    }

    async fn result(&self, addr: &str, request: &TestRequest) -> Result<TestOutcome, NodeError> {
        self.command(addr, "result", request).await
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use super::*;
    use hyper::client::conn::http1::handshake;
    use netanvil_certs::testing;
    use netanvil_proto::cluster::{TestRef, PROTOCOL_VERSION};
    use netanvil_types::TestConfig;

    /// It would only see that the connection breaks.
    #[tokio::test]
    async fn a_test_that_no_agent_accepts_is_not_sent() {
        let request = PrepareRequest {
            protocol_version: PROTOCOL_VERSION,
            release: "1.2.3".into(),
            test: TestRef {
                test_id: "t".into(),
                leader_id: "l".into(),
            },
            lease_ms: 1000,
            planned_load: TestConfig::default().planned_load(),
            config: TestConfig {
                targets: vec!["x".repeat(MAX_BODY_BYTES)],
                ..Default::default()
            },
        };
        let client = HttpNodeClient::new(testing::client(Kind::Leader, Kind::Agent)).unwrap();
        let refused = client.prepare("127.0.0.1:1", &request).await.unwrap_err();
        let NodeError::Refused { code, message } = refused else {
            panic!("{refused}");
        };
        assert_eq!(code, RefusalCode::Invalid);
        assert!(message.contains("no more than 67108864"), "{message}");
    }

    /// A connection that an agent has refused.
    struct Refused;

    impl hyper::rt::Read for Refused {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context,
            _: hyper::rt::ReadBufCursor,
        ) -> Poll<io::Result<()>> {
            let why = rustls::Error::AlertReceived(AlertDescription::CertificateExpired);
            Poll::Ready(Err(io::Error::other(why)))
        }
    }

    impl hyper::rt::Write for Refused {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context,
            sent: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(sent.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// When an agent closes a connection.
    #[derive(Debug, Clone, Copy)]
    enum Closed {
        /// The request comes too late to get to know why.
        Before,
        /// The request is still waiting, and gets to know it.
        Meanwhile,
        /// The agent has got the request.
        Afterwards,
    }

    /// What a request gets to know then.
    async fn closed(when: Closed) -> hyper::Error {
        let request = hyper::Request::new(String::new());
        if let Closed::Meanwhile = when {
            let (mut leader, connection) = handshake(Refused).await.unwrap();
            let answer = leader.send_request(request);
            return tokio::join!(connection, answer).1.unwrap_err();
        }
        let (stream, mut agent) = tokio::io::duplex(4096);
        let stream = hyper_util::rt::TokioIo::new(stream);
        let (mut leader, connection) = handshake(stream).await.unwrap();
        let connection = tokio::spawn(connection);
        leader.ready().await.unwrap();
        if let Closed::Before = when {
            drop(agent);
            connection.await.unwrap().unwrap_err();
            return leader.send_request(request).await.unwrap_err();
        }
        let answer = tokio::spawn(leader.send_request(request));
        let mut head = [0; 4];
        let read = tokio::io::AsyncReadExt::read_exact(&mut agent, &mut head);
        read.await.unwrap();
        drop(agent);
        answer.await.unwrap().unwrap_err()
    }

    #[tokio::test]
    async fn a_request_that_was_not_sent_gets_another_connection() {
        let attempts = Cell::new(0);
        // As a client for the web says it.
        let error = |when| async move {
            let e = closed(when).await;
            io::Error::other(io::Error::other(e))
        };
        // The last one has an answer.
        let result = until_sent(async || {
            attempts.set(attempts.get() + 1);
            match attempts.get() < MAX_CONNECTIONS {
                true => Err(error(Closed::Before).await),
                false => Ok("answer"),
            }
        });
        assert_eq!(result.await.unwrap(), "answer");
        assert_eq!(attempts.get(), MAX_CONNECTIONS);

        for (when, expected) in [
            // Nobody waits for ever.
            (Closed::Before, MAX_CONNECTIONS),
            // There is nothing more to learn.
            (Closed::Meanwhile, 1),
            // It may have been carried out.
            (Closed::Afterwards, 1),
        ] {
            attempts.set(0);
            let result: Result<(), _> = until_sent(async || {
                attempts.set(attempts.get() + 1);
                Err(error(when).await)
            })
            .await;
            assert_eq!(attempts.get(), expected, "{when:?}: {result:?}");
        }
    }

    /// Also if only the HTTP client has noticed it.
    #[tokio::test]
    async fn a_connection_that_an_agent_has_closed_is_recognised() {
        for when in [Closed::Before, Closed::Afterwards] {
            let error = closed(when).await;
            assert!(is_closed(&error), "{when:?}: {error:?}");
            assert_eq!(causes::<io::Error>(&error).count(), 0, "{when:?}");
        }
        let nobody_there = io::Error::from(io::ErrorKind::ConnectionRefused);
        assert!(!is_closed(&nobody_there));
    }

    /// Each says what somebody can do about it. That these errors come from such
    /// connections, `tests/node_client.rs` shows.
    #[test]
    fn whatever_fails_between_two_certificates_has_a_remedy() {
        use rustls::Error::{AlertReceived, InvalidCertificate};
        let seconds = |s| UnixTime::since_unix_epoch(Duration::from_secs(s));
        let time = |s| UNIX_EPOCH + Duration::from_secs(s);
        // 2026-01-01.
        const NOW: u64 = 1_767_225_600;
        const HOUR: u64 = 3600;
        let ended = InvalidCertificate(CertificateError::ExpiredContext {
            time: seconds(NOW),
            not_after: seconds(NOW - HOUR),
        });
        let early = InvalidCertificate(CertificateError::NotValidYetContext {
            time: seconds(NOW),
            not_before: seconds(NOW + HOUR),
        });
        let refused = AlertReceived(AlertDescription::CertificateExpired);
        for (error, until, expected) in [
            (
                InvalidCertificate(CertificateError::UnknownIssuer),
                NOW + HOUR,
                &["this leader does not trust", "the same ca.crt"][..],
            ),
            (
                InvalidCertificate(CertificateError::BadSignature),
                NOW + HOUR,
                &["this leader does not trust", "the same ca.crt"],
            ),
            (
                AlertReceived(AlertDescription::UnknownCA),
                NOW + HOUR,
                &["it does not trust", "the same ca.crt"],
            ),
            (
                AlertReceived(AlertDescription::DecryptError),
                NOW + HOUR,
                &["it does not trust", "the same ca.crt"],
            ),
            (
                ended,
                NOW + HOUR,
                &[
                    "its certificate was valid until 2025-12-31T23:00:00Z",
                    "here it is 2026-01-01T00:00:00Z",
                    "netanvil-cli certs renew agent",
                ],
            ),
            (
                early,
                NOW + HOUR,
                &[
                    "its certificate is not valid before 2026-01-01T01:00:00Z",
                    "here it is 2026-01-01T00:00:00Z",
                    "Check the clock of this machine",
                ],
            ),
            (
                refused.clone(),
                NOW + HOUR,
                &[
                    "by its clock, the certificate of this leader is not valid now",
                    "Here it is 2026-01-01T00:00:00Z",
                    "valid until 2026-01-01T01:00:00Z",
                    "check the clock of that machine",
                ],
            ),
            (
                refused,
                NOW,
                &[
                    "the certificate of this leader was valid until 2026-01-01T00:00:00Z",
                    "netanvil-cli certs renew leader",
                ],
            ),
        ] {
            let said = meaning(&error, &LEADER_AND_AGENT, time(until), time(NOW)).unwrap();
            for part in expected {
                assert!(said.contains(part), "{error}: {said}");
            }
        }
        let other = AlertReceived(AlertDescription::InternalError);
        let said = meaning(&other, &LEADER_AND_AGENT, time(NOW + HOUR), time(NOW));
        assert_eq!(said, None);
    }
}
