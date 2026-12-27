//! How the leader reaches its agents.

use std::collections::HashMap;
use std::error::Error;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::http::header::CONTENT_TYPE;
use axum::http::{Method, Request, Response};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper_util::client::legacy::connect::capture_connection;
use hyper_util::client::legacy::{self, Client};
use hyper_util::rt::{TokioExecutor, TokioTimer};
use netanvil_proto::cluster::{
    NodeDescription, PrepareAnswer, PrepareRequest, RateRequest, Refusal, RefusalCode,
    ReportRequest, RevocationList, RevocationLists, RevokedAnswer, RevokedRequest, StartRequest,
    StopRequest, TestOutcome, TestRef, TestReport, TestRequest, MAX_AGENT_ERROR_BYTES,
};
use netanvil_serve::{
    causes, last_cause, shortened_to, timestamp, ClientTls, Connector, JsonSize, Kind, Mark, Name,
    Service, ShownCertificate, Silence, MAX_BODY_BYTES,
};
use netanvil_types::text::printable;
use netanvil_types::PlannedLoad;
use rustls::pki_types::UnixTime;
use rustls::{AlertDescription, CertificateError, ClientConfig};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::time::sleep;
use url::Url;

use crate::agents::REQUEST_TIMEOUT;

type BoxError = Box<dyn Error + Send + Sync>;

/// Largest accepted report or result, usually with less than 100 KB, and answer of a
/// leader. The longest of those is for somebody who begins to watch a test.
pub(crate) const MAX_REPORT_BYTES: usize = 8 * 1024 * 1024;

/// How many values an answer can have. Each one takes many times the memory of its text, and
/// what is too much is only left out when all have been read. The largest report that an
/// agent makes has fewer.
const MAX_ANSWER_VALUES: usize = 250_000;

/// The same for all other answers. Some of what they say comes into the log each time, and
/// to everybody who asks this leader about its agents.
pub const MAX_ANSWER_BYTES: usize = 64 * 1024;

/// How many connections are tried for a request, if they end before it is sent.
const MAX_CONNECTIONS: usize = 5;

/// How long a leader tries to open a connection to an agent. This ends before the wait for the
/// answer to its first question does, so that it can say why it has not reached the agent.
pub const REACHED_WITHIN: Duration = REQUEST_TIMEOUT.saturating_sub(Connector::PAUSE);

/// How long a connection is kept that nobody uses.
const KEPT_FOR: Duration = Duration::from_secs(90);

/// Why a request to an agent had no success. Often in the agent's own words.
#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    /// It is unknown whether the agent carried the request out.
    #[error("{}", brief(.0))]
    NoAnswer(String),
    /// The agent did not carry the request out.
    #[error("{}", brief(message))]
    Refused { code: RefusalCode, message: String },
}

/// What an agent says about an error, for logs and for what is stored about a test.
pub(crate) fn brief(words: &str) -> String {
    shortened_to(MAX_AGENT_ERROR_BYTES, printable(words).into_owned())
}

/// The certificate that an agent has shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCertificate {
    /// Whose it is. It can say nothing about that, see `netanvil-cli-certs(1)`.
    pub name: Option<Name>,
    pub until: SystemTime,
    pub der: Vec<u8>,
}

/// The requests of `netanvil_proto::cluster`, to the agent at an address.
///
/// Implementations need no timeouts: the caller drops a future that takes too
/// long.
pub trait NodeClient {
    /// The certificate of the agent there, once it has answered. All later answers
    /// come from one with the same name.
    fn certificate(&self, addr: &str) -> Option<AgentCertificate>;

    /// Whether that one is still good after this time. An error says how to get one
    /// that is, and otherwise there can be something that people should know.
    fn agent_lasts(&self, addr: &str, time: Duration) -> Result<Option<String>, String>;

    /// The same about the certificate of the leader.
    fn leader_lasts(&self, time: Duration) -> Result<Option<String>, String>;

    /// The name in the certificate of the leader.
    fn name(&self) -> Name;

    /// The newest list of revoked certificates of each CA that the leader trusts, and all
    /// of them in PEM form.
    fn revocation_lists(&self) -> (RevocationLists, String);

    fn describe(&self, addr: &str) -> impl Future<Output = Result<NodeDescription, NodeError>>;
    fn prepare(
        &self,
        addr: &str,
        request: &PrepareRequest,
    ) -> impl Future<Output = Result<PrepareAnswer, NodeError>>;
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

    /// Have the agent refuse more certificates. That has nothing to do with a test.
    fn revoke(
        &self,
        addr: &str,
        request: &RevokedRequest,
    ) -> impl Future<Output = Result<RevokedAnswer, NodeError>>;
}

/// The two sides of a connection, as errors call them.
pub(crate) struct Sides {
    /// Whoever sends the requests, and with which certificate.
    pub this: &'static str,
    pub certificate: &'static str,
    pub origin: Origin,
    /// Whoever answers them.
    pub other: &'static str,
    pub other_kind: Kind,
}

/// Where whoever sends the requests has got the certificate.
pub(crate) enum Origin {
    /// From a CA that both sides know. It is of this kind.
    Cluster(Kind),
    /// From the other side, by logging in there. This command gets the next one.
    Login(String),
}

/// Connections to services with a certificate, from somebody with another one.
pub(crate) struct Https {
    pub tls: Arc<dyn ClientTls>,
    connections: Mutex<Connections>,
    connector: Connector,
    sides: Sides,
    patience: Option<Duration>,
}

/// Those that began with the same certificates and CAs.
struct Connections {
    config: Arc<ClientConfig>,
    client: Client<Connector, Full<Bytes>>,
}

impl Connections {
    fn new(config: Arc<ClientConfig>, connector: Connector) -> Self {
        let client = Client::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(KEPT_FOR)
            .build(connector);
        Self { config, client }
    }
}

/// A request, with this JSON if it is not empty.
pub(crate) fn request(
    method: Method,
    url: &str,
    json: Bytes,
) -> Result<Request<Full<Bytes>>, String> {
    // This writes the name of a machine as DNS does.
    let url = Url::parse(url).map_err(|e| format!("cannot use {url}: {e}"))?;
    let mut request = Request::builder().method(method).uri(url.as_str());
    if !json.is_empty() {
        request = request.header(CONTENT_TYPE, "application/json");
    }
    request.body(json.into()).map_err(|e| e.to_string())
}

/// Why nobody has answered.
pub(crate) struct NoAnswer {
    /// What it means, if that is known.
    pub meaning: Option<String>,
    /// Whether the other side can have got the request.
    pub was_sent: bool,
    pub error: BoxError,
}

impl From<NoAnswer> for NodeError {
    fn from(NoAnswer { meaning, error, .. }: NoAnswer) -> Self {
        Self::NoAnswer(meaning.unwrap_or_else(|| last_cause(&*error)))
    }
}

impl Https {
    /// `tls` decides who may answer. A connection has to be open after the time `to_connect`.
    /// Then `patience` is for each part of an answer, unless whoever sends a request has a time
    /// of their own for it.
    pub fn new(
        tls: Arc<dyn ClientTls>,
        sides: Sides,
        to_connect: Duration,
        patience: Option<Duration>,
    ) -> Self {
        let config = tls.config();
        let connector = Connector::new(config.clone(), to_connect);
        Self {
            connections: Connections::new(config, connector.clone()).into(),
            connector,
            tls,
            sides,
            patience,
        }
    }

    /// For the next request. Connections with what is not good any more are gone.
    fn client(&self) -> Client<Connector, Full<Bytes>> {
        let config = self.tls.config();
        let mut connections = self.connections.lock().unwrap();
        if !Arc::ptr_eq(&connections.config, &config) {
            *connections = Connections::new(config.clone(), self.connector.with(config));
        }
        connections.client.clone()
    }

    /// The beginning of the answer.
    pub async fn send(
        &self,
        request: Request<Full<Bytes>>,
    ) -> Result<Response<Incoming>, NoAnswer> {
        let client = self.client();
        let send = || async {
            let mut request = request.clone();
            let mut connection = capture_connection(&mut request);
            let silence = async {
                connection.wait_for_connection_metadata().await;
                self.silence().await
            };
            tokio::select! {
                answer = client.request(request) => answer.map_err(BoxError::from),
                silence = silence => Err(silence.into()),
            }
        };
        until_sent(send).await.map_err(|e| self.no_answer(e, false))
    }

    /// Comes when a part of an answer takes too long.
    async fn silence(&self) -> Silence {
        let Some(patience) = self.patience else {
            return std::future::pending().await;
        };
        sleep(patience).await;
        Silence(patience)
    }

    /// The rest of it. An error in it if there is too much.
    pub async fn body(
        &self,
        answer: Response<Incoming>,
        max_bytes: usize,
    ) -> Result<Result<Vec<u8>, String>, NoAnswer> {
        let max_bytes = match answer.status().is_success() {
            true => max_bytes,
            false => MAX_ANSWER_BYTES,
        };
        let mut rest = answer.into_body();
        let mut body = Vec::new();
        loop {
            let part = tokio::select! {
                part = rest.frame() => part.transpose().map_err(BoxError::from),
                silence = self.silence() => Err(silence.into()),
            };
            let Some(part) = part.map_err(|e| self.no_answer(e, true))? else {
                return Ok(Ok(body));
            };
            let bytes = part.into_data().unwrap_or_default();
            if body.len() + bytes.len() > max_bytes {
                let message = format!("the answer is longer than {max_bytes} bytes");
                return Ok(Err(message));
            }
            body.extend_from_slice(&bytes);
        }
    }

    /// What to say to whoever is refused because their login has ended.
    pub fn end_of_login(&self) -> Option<String> {
        end_of_login(&self.sides, self.tls.until(), self.tls.now())
    }

    /// The answer `has_begun`, or nothing of it is there.
    fn no_answer(&self, error: BoxError, has_begun: bool) -> NoAnswer {
        let other = self.sides.other;
        let is_connect = causes(&*error).any(legacy::Error::is_connect);
        let about_tls = causes::<rustls::Error>(&*error).next();
        let refused =
            about_tls.and_then(|e| meaning(e, &self.sides, self.tls.until(), self.tls.now()));
        // One side has refused the other, which each does before it reads anything. This
        // side can have taken the connection for open by then.
        let was_sent = refused.is_none() && !is_connect && !is_too_late(&*error);
        let closed = || match is_connect {
            true => format!(
                "it closed the connection without showing a certificate, so it is something else \
                 than {other}, or has too many connections"
            ),
            // See `LargeAnswers`. An agent has nobody who asks twice at a time.
            false if has_begun && matches!(self.sides.origin, Origin::Login(_)) => format!(
                "it closed the connection in the middle of its answer. If that did not move for \
                 {} s, another request with your login may have taken its place, for example of a \
                 second view. Or the leader was stopped, or has too many connections: see its log",
                Service::STUCK.as_secs()
            ),
            false => "it closed the connection before all of its answer was there, and did not \
                      say why. It may have been stopped, or have too many connections: see its \
                      log"
            .into(),
        };
        let is_closed = about_tls.is_none() && is_closed(&*error);
        NoAnswer {
            meaning: refused.or_else(|| is_closed.then(closed)),
            was_sent,
            error,
        }
    }
}

/// Agents reached over HTTPS, with certificates on both sides. Made for one test:
/// an answer from another agent than the first one at an address is an error.
pub struct HttpNodeClient {
    https: Https,
    /// What each address has shown last.
    agents: Mutex<HashMap<String, AgentCertificate>>,
    /// See [`Self::prepared`].
    prepared: Mutex<Vec<((TestRef, PlannedLoad), Bytes)>>,
}

const LEADER_AND_AGENT: Sides = Sides {
    this: "this leader",
    certificate: "the certificate of this leader",
    origin: Origin::Cluster(Kind::Leader),
    other: "an agent",
    other_kind: Kind::Agent,
};

impl HttpNodeClient {
    /// `tls` has the certificate of the leader, and decides whom it believes to be an
    /// agent.
    pub fn new(tls: Arc<dyn ClientTls>) -> Self {
        Self {
            https: Https::new(tls, LEADER_AND_AGENT, REACHED_WITHIN, None),
            agents: Mutex::default(),
            prepared: Mutex::default(),
        }
    }

    async fn command<T: DeserializeOwned>(
        &self,
        addr: &str,
        command: &str,
        request: &impl Serialize,
        max_bytes: usize,
    ) -> Result<T, NodeError> {
        let body = serde_json::to_vec(request).map_err(|e| NodeError::NoAnswer(e.to_string()))?;
        self.post(addr, command, body.into(), max_bytes).await
    }

    async fn order(
        &self,
        addr: &str,
        command: &str,
        request: &impl Serialize,
    ) -> Result<(), NodeError> {
        let answer = self.command(addr, command, request, MAX_ANSWER_BYTES);
        let _: serde_json::Value = answer.await?;
        Ok(())
    }

    async fn post<T: DeserializeOwned>(
        &self,
        addr: &str,
        command: &str,
        body: Bytes,
        max_bytes: usize,
    ) -> Result<T, NodeError> {
        let path = format!("/cluster/{command}");
        let body = self
            .answer(Method::POST, addr, &path, body, max_bytes)
            .await?;
        let values = JsonSize::of_json(&body).values();
        if values > MAX_ANSWER_VALUES {
            let message = format!("the answer has more than {MAX_ANSWER_VALUES} values: {values}");
            return Err(NodeError::NoAnswer(message));
        }
        serde_json::from_slice(&body)
            .map_err(|e| NodeError::NoAnswer(format!("cannot understand the answer: {e}")))
    }

    /// The body of a successful answer from the agent there.
    async fn answer(
        &self,
        method: Method,
        addr: &str,
        path: &str,
        body: Bytes,
        max_bytes: usize,
    ) -> Result<Vec<u8>, NodeError> {
        let request = request(method, &format!("https://{addr}{path}"), body);
        let answer = self
            .https
            .send(request.map_err(NodeError::NoAnswer)?)
            .await?;
        self.check_name(addr, &answer)?;
        let status = answer.status();
        let body = self.https.body(answer, max_bytes).await?;
        let body = body.map_err(NodeError::NoAnswer)?;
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
                    // It speaks of "your certificate", and people who read that have one, too.
                    Ok(OtherError { error }) => {
                        format!("it says to this leader: {error} (HTTP status {status})")
                    }
                    Err(_) => format!("HTTP status {status}"),
                },
            )),
        }
    }

    /// Whether this comes from the agent that has answered first. What an agent says
    /// about itself proves nothing, but its certificate was checked.
    fn check_name(&self, addr: &str, answer: &Response<Incoming>) -> Result<(), NodeError> {
        let shown = self.shown(answer).map_err(NodeError::NoAnswer)?;
        let mut agents = self.agents.lock().unwrap();
        let first = agents.get(addr).and_then(|first| first.name.as_ref());
        let name = shown.name.as_ref();
        if let Some(first) = first.filter(|first| name != Some(first)) {
            let other = name.map_or("nobody", Name::as_str);
            return Err(NodeError::NoAnswer(format!(
                "this answer comes from an agent with the certificate of {other}, but the test \
                 has begun with the one of {first}"
            )));
        }
        agents.insert(addr.into(), shown);
        Ok(())
    }

    fn shown(&self, answer: &Response<Incoming>) -> Result<AgentCertificate, String> {
        let shown = answer.extensions().get::<ShownCertificate>();
        let der = shown.ok_or("nobody knows its certificate")?.0.clone();
        Ok(AgentCertificate {
            name: Mark::read(&der)?.map(|mark| mark.name),
            until: self.https.tls.server_until(&der)?,
            der,
        })
    }

    /// The body of a `prepare` request. Agents with the same share of the load get the
    /// same one, which exists once for all of them: it can have many megabytes.
    fn prepared(&self, request: &PrepareRequest) -> Result<Bytes, NodeError> {
        let mut prepared = self.prepared.lock().unwrap();
        let which = (request.test.clone(), request.planned_load);
        if let Some((_, body)) = prepared.iter().find(|(known, _)| *known == which) {
            return Ok(body.clone());
        }
        let body = serde_json::to_vec(request).map_err(|e| NodeError::NoAnswer(e.to_string()))?;
        let body = Bytes::from(body);
        prepared.push((which, body.clone()));
        Ok(body)
    }
}

/// Whether the other side has closed the connection.
fn is_closed(error: &(dyn Error + 'static)) -> bool {
    let by_hyper = |e: &hyper::Error| e.is_incomplete_message() || e.is_canceled();
    netanvil_serve::is_closed(error) || causes(error).any(by_hyper)
}

/// Send a request, over another connection if one ends before it has taken the request.
///
/// An agent looks at the certificate of the leader last, so it can refuse a connection
/// that is ready for the leader. A request on its way gets to know why, but one that
/// comes just too late only hears that it was not sent. Then the next one can tell, and
/// no agent carries out anything twice.
async fn until_sent<T, F>(send: impl Fn() -> F) -> Result<T, BoxError>
where
    F: Future<Output = Result<T, BoxError>>,
{
    for _ in 1..MAX_CONNECTIONS {
        match send().await {
            Err(e) if is_too_late(&*e) => {}
            result => return result,
        }
    }
    send().await
}

/// Whether a request was not sent, and nobody says why.
fn is_too_late(error: &(dyn Error + 'static)) -> bool {
    let was_sent = !causes(error).any(hyper::Error::is_canceled);
    !was_sent && causes::<rustls::Error>(error).next().is_none()
}

/// An error that is not about a command.
#[derive(Deserialize)]
pub(crate) struct OtherError {
    pub error: String,
}

const SAME_CA: &str = "Both need the same ca.crt, and certificates that its CA has signed. On \
                       each of the two machines, 'netanvil-cli certs list' shows which CA that \
                       is, and names what it has not signed";

const RENEW: &str = "for the next one, on its machine: netanvil-cli certs renew";

/// What it means between these two, and what helps. `until` is when the certificate
/// of this side ends. `None` if the error has to speak for itself.
fn meaning(
    error: &rustls::Error,
    sides: &Sides,
    until: SystemTime,
    now: SystemTime,
) -> Option<String> {
    use rustls::Error::{AlertReceived, InvalidCertificate, InvalidMessage, Other};
    let utc = |time: UnixTime| timestamp(UNIX_EPOCH + Duration::from_secs(time.as_secs()));
    let Sides {
        this,
        origin,
        other,
        other_kind,
        ..
    } = sides;
    Some(match error {
        AlertReceived(alert) => return refusal(*alert, sides, until, now),
        InvalidMessage(rustls::InvalidMessage::InvalidContentType) => {
            format!("it does not use TLS, so it is something else, or {other} of an older release")
        }
        // The names of two CAs can be the same.
        InvalidCertificate(CertificateError::UnknownIssuer | CertificateError::BadSignature) => {
            match origin {
                Origin::Cluster(_) => {
                    format!("{this} does not trust the CA of its certificate. {SAME_CA}")
                }
                Origin::Login(again) => format!(
                    "its certificate is from another CA than at your login. Ask its administrator \
                     whether that is right, and for the fingerprint of the new one: {again} \
                     --ca-fingerprint FINGERPRINT"
                ),
            }
        }
        InvalidCertificate(CertificateError::ExpiredContext { time, not_after }) => format!(
            "its certificate was valid until {}, and here it is {}. If this clock is right, \
             {RENEW} {other_kind}",
            utc(*not_after),
            utc(*time)
        ),
        InvalidCertificate(CertificateError::Revoked) => {
            format!("its certificate has been revoked. If it is to go on, {RENEW} {other_kind}")
        }
        InvalidCertificate(CertificateError::NotValidYetContext { time, not_before }) => format!(
            "its certificate is not valid before {}, but here it is {}. Check the clock of this \
             machine",
            utc(*not_before),
            utc(*time)
        ),
        // From `netanvil-certs`, about the address and the kind.
        Other(why) => why.to_string(),
        _ => return None,
    })
}

/// The same if the other side has refused the certificate of this one.
fn refusal(
    alert: AlertDescription,
    sides: &Sides,
    until: SystemTime,
    now: SystemTime,
) -> Option<String> {
    use AlertDescription::{
        CertificateExpired, CertificateRevoked, CertificateUnknown, DecryptError, UnknownCA,
    };
    if alert == CertificateExpired {
        if let Some(said) = end_of_login(sides, until, now) {
            return Some(said);
        }
    }
    let certificate = sides.certificate;
    Some(match (alert, &sides.origin) {
        // Whatever is wrong with the dates.
        (CertificateExpired, Origin::Cluster(kind)) if now >= until => format!(
            "{certificate} was valid until {}: {RENEW} {kind}",
            timestamp(until)
        ),
        (CertificateExpired, _) => format!(
            "by its clock, {certificate} is not valid now. Here it is {}, and \
             the certificate is valid until {}: check the clock of that machine",
            timestamp(now),
            timestamp(until)
        ),
        // It has made this certificate, so whatever has become of that is its own business.
        (
            UnknownCA | DecryptError | CertificateUnknown | CertificateRevoked,
            Origin::Login(again),
        ) => format!("it does not accept your login any more, so log in again: {again}"),
        (UnknownCA | DecryptError, Origin::Cluster(_)) => {
            format!("it does not trust the CA of {certificate}. {SAME_CA}")
        }
        // Services only say so in these two cases, as nothing here starts with a certificate
        // that brings too many others along.
        (CertificateUnknown, Origin::Cluster(_)) => format!(
            "it knows the CA of {certificate}, but does not accept the certificate: this CA has \
             ended by the ca.crt there, or the crl.pem there does not say whether the \
             certificate has been revoked. Put the newest ones on that machine"
        ),
        (CertificateRevoked, Origin::Cluster(kind)) => {
            format!("{certificate} has been revoked: {RENEW} {kind}")
        }
        _ => return None,
    })
}

/// What to say to somebody whose login has ended, if it has.
fn end_of_login(sides: &Sides, until: SystemTime, now: SystemTime) -> Option<String> {
    match &sides.origin {
        // A view may have no room for all of it.
        Origin::Login(again) if now >= until => Some(format!(
            "your login has ended, so log in again: {again}. It was good until {}",
            timestamp(until)
        )),
        _ => None,
    }
}

impl NodeClient for HttpNodeClient {
    fn certificate(&self, addr: &str) -> Option<AgentCertificate> {
        let agents = self.agents.lock().unwrap();
        agents.get(addr).cloned()
    }

    fn agent_lasts(&self, addr: &str, time: Duration) -> Result<Option<String>, String> {
        let agents = self.agents.lock().unwrap();
        let shown = agents.get(addr).ok_or("it has shown no certificate yet")?;
        self.https.tls.server_lasts(&shown.der, time)
    }

    fn leader_lasts(&self, time: Duration) -> Result<Option<String>, String> {
        self.https.tls.lasts(time)
    }

    fn name(&self) -> Name {
        self.https.tls.name()
    }

    fn revocation_lists(&self) -> (RevocationLists, String) {
        let (lists, pem) = self.https.tls.revocation_lists();
        let lists = lists.into_iter().map(|list| RevocationList {
            ca: list.ca,
            number: list.number,
            issued: list.issued,
        });
        (lists.collect(), pem)
    }

    async fn describe(&self, addr: &str) -> Result<NodeDescription, NodeError> {
        let nothing = Bytes::new();
        let body = self.answer(Method::GET, addr, "/info", nothing, MAX_ANSWER_BYTES);
        NodeDescription::read(&body.await?).map_err(NodeError::NoAnswer)
    }

    async fn prepare(
        &self,
        addr: &str,
        request: &PrepareRequest,
    ) -> Result<PrepareAnswer, NodeError> {
        let body = self.prepared(request)?;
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
        self.post(addr, "prepare", body, MAX_ANSWER_BYTES).await
    }

    async fn start(&self, addr: &str, request: &StartRequest) -> Result<(), NodeError> {
        self.prepared.lock().unwrap().clear();
        self.order(addr, "start", request).await
    }

    async fn set_rate(&self, addr: &str, request: &RateRequest) -> Result<(), NodeError> {
        self.order(addr, "rate", request).await
    }

    async fn report(&self, addr: &str, request: &ReportRequest) -> Result<TestReport, NodeError> {
        self.command(addr, "report", request, MAX_REPORT_BYTES)
            .await
    }

    async fn stop(&self, addr: &str, request: &StopRequest) -> Result<(), NodeError> {
        self.order(addr, "stop", request).await
    }

    async fn result(&self, addr: &str, request: &TestRequest) -> Result<TestOutcome, NodeError> {
        self.command(addr, "result", request, MAX_REPORT_BYTES)
            .await
    }

    async fn revoke(
        &self,
        addr: &str,
        request: &RevokedRequest,
    ) -> Result<RevokedAnswer, NodeError> {
        self.command(addr, "revoked", request, MAX_ANSWER_BYTES)
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use super::*;
    use hyper::client::conn::http1::handshake;
    use netanvil_certs::testing;
    use netanvil_proto::cluster::{Details, TestPhase, WindowReport, PROTOCOL_VERSION};
    use netanvil_proto::log::{Level, Line};
    use netanvil_proto::possible::{MAX_THREADS, MAX_WARNINGS};
    use netanvil_proto::watch::{
        self, Delays, Failed, Figures, Others, Quantiles, Role, Sibling, Thread, Time, User,
    };
    use netanvil_proto::Possible;
    use netanvil_serve::Kind;
    use netanvil_types::{
        header_value_bytes, FailureKind, FirstErrors, HeaderValues, HttpProtocolConfig,
        ProtocolConfig, SignalValues, TestConfig, MAX_HEADERS, MAX_HEADER_VALUE_BYTES,
    };
    use serde_json::json;

    /// With everything that a test and a machine can have. An agent that sends more than a
    /// leader reads counts as lost.
    #[test]
    fn the_largest_report_of_an_agent_can_be_read() {
        let name = |i: usize| format!("{i:0>256}");
        let config = TestConfig {
            protocol: ProtocolConfig::Http(HttpProtocolConfig {
                tracked_response_headers: (0..MAX_HEADERS).map(name).collect(),
                response_signal_headers: (0..MAX_HEADERS)
                    .map(|i| serde_json::from_value(json!({ "header": name(i) })).unwrap())
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        // The shorter they are, the more there can be.
        let each = MAX_HEADER_VALUE_BYTES / header_value_bytes("x") / MAX_HEADERS;
        let values = |_| (0..each).map(|i| (format!("{i}"), 1 << 48)).collect();
        let headers = (0..MAX_HEADERS).map(|i| {
            let header = HeaderValues {
                values: values(i),
                other: 1 << 48,
            };
            (name(i), header)
        });
        let (part, rate) = (0.123456, 0.00123456);
        let failed = Failed {
            per_sec: rate,
            total: 1 << 50,
        };
        let quantiles = Quantiles {
            p50: Some(rate),
            p90: Some(rate),
            p99: Some(rate),
        };
        let figures = Figures {
            asked: Some(rate),
            sent: Some(rate),
            done: Some(rate),
            response: quantiles,
            service: quantiles,
            unanswered: Some(rate),
            late: Some(part),
            delays: Some(Delays {
                timer: rate,
                worker: rate,
                tasks: rate,
                connection: Some(rate),
                longest: rate,
            }),
            in_flight: Some(1 << 50),
            waiting: Some(1 << 50),
            busy_connections: Some(1 << 50),
            too_few_files: true,
            in_flight_limit: Some(1 << 50),
            failed: Some(
                watch::Kind::ALL
                    .iter()
                    .map(|kind| (*kind, failed))
                    .collect(),
            ),
        };
        let user = User {
            name: "x".repeat(200),
            part,
        };
        let thread = |i| Thread {
            role: Role::Worker(i as u16),
            cpus: Some("1,".repeat(100)),
            time: Some(Time {
                works: part,
                waits: part,
            }),
            others: Some(Others {
                programs: part,
                interrupts: part,
                stolen: part,
                users: vec![user.clone(); Others::MOST_USERS],
                sibling: Some(Sibling {
                    cpus: "1,".repeat(100),
                    busy: part,
                }),
            }),
            silent: Some(rate),
            figures: figures.clone(),
            cause: Some(watch::Cause::CpuTaken(watch::By::Programs)),
        };
        let line = Line {
            number: 1 << 50,
            age_ms: 1 << 50,
            level: Level::Warn,
            node: None,
            thread: Some(Role::Worker(1)),
            text: String::new(),
        };
        // Twice as many as an agent sends at a time.
        let lines = 128 * 1024 / line.bytes();
        let mut errors = FirstErrors::default();
        for kind in FailureKind::of_errors() {
            errors.add(kind, part, &"\u{1f600}".repeat(200));
        }
        let signals = (0..MAX_HEADERS).map(|i| (name(i), SignalValues::new(part, part)));
        let mut report = TestReport {
            test: TestRef {
                test_id: "t".into(),
                leader_id: "l".into(),
            },
            at_ms: 1,
            phase: TestPhase::Running,
            error: None,
            invalid: false,
            warnings: vec!["x".into(); MAX_WARNINGS],
            workers: MAX_THREADS - 1,
            window: Some(WindowReport {
                header_counts: headers.collect(),
                signals: signals.collect(),
                first_errors: errors,
                ..Default::default()
            }),
            details: Some(Details {
                threads: (0..MAX_THREADS).map(thread).collect(),
                lines: vec![line; lines],
            }),
        };
        let size = JsonSize::of(&report).unwrap();
        // The rest of it, such as the counts of a window, is as good as nothing.
        assert!(
            size.values() < MAX_ANSWER_VALUES * 9 / 10,
            "{}",
            size.values()
        );
        assert!(size.bytes < MAX_REPORT_BYTES * 9 / 10, "{}", size.bytes);
        // All of it was possible.
        let before = serde_json::to_value(&report).unwrap();
        let left_out = Possible::of(&config).in_report(&mut report).unwrap();
        assert!(left_out.is_empty(), "{left_out:?}");
        assert!(serde_json::to_value(&report).unwrap() == before);
    }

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
        let client = HttpNodeClient::new(testing::client(Kind::Leader, Kind::Agent));
        let refused = client.prepare("127.0.0.1:1", &request).await.unwrap_err();
        let NodeError::Refused { code, message } = refused else {
            panic!("{refused}");
        };
        assert_eq!(code, RefusalCode::Invalid);
        assert!(message.contains("no more than 67108864"), "{message}");
    }

    /// Otherwise there would be as many copies of a large test as there are agents.
    #[test]
    fn agents_with_the_same_share_get_the_same_bytes() {
        let client = HttpNodeClient::new(testing::client(Kind::Leader, Kind::Agent));
        let load = TestConfig::default().planned_load();
        let request = |fraction| PrepareRequest {
            protocol_version: PROTOCOL_VERSION,
            release: "1.2.3".into(),
            test: TestRef {
                test_id: "t".into(),
                leader_id: "l".into(),
            },
            lease_ms: 1000,
            planned_load: load.share(fraction),
            config: TestConfig::default(),
        };
        let [first, same, other] =
            [0.5, 0.5, 0.25].map(|share| client.prepared(&request(share)).unwrap());
        assert_eq!(first.as_ptr(), same.as_ptr());
        for (body, share) in [(&first, 0.5), (&other, 0.25)] {
            assert_eq!(**body, serde_json::to_vec(&request(share)).unwrap());
        }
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
            BoxError::from(io::Error::other(io::Error::other(e)))
        };
        // The last one has an answer.
        let result = until_sent(|| async {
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
            let result: Result<(), _> = until_sent(|| async {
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
                AlertReceived(AlertDescription::CertificateUnknown),
                NOW + HOUR,
                &["it knows the CA", "Put the newest ones on that machine"],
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
            (
                InvalidCertificate(CertificateError::Revoked),
                NOW + HOUR,
                &[
                    "its certificate has been revoked",
                    "netanvil-cli certs renew agent",
                ],
            ),
            (
                AlertReceived(AlertDescription::CertificateRevoked),
                NOW + HOUR,
                &[
                    "the certificate of this leader has been revoked",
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

    /// Nothing else helps after a login, whatever has become of its certificate.
    #[test]
    fn whoever_has_logged_in_does_so_again() {
        use rustls::Error::{AlertReceived, InvalidCertificate};
        let time = |s| UNIX_EPOCH + Duration::from_secs(s);
        // 2026-01-01.
        const NOW: u64 = 1_767_225_600;
        let sides = Sides {
            origin: Origin::Login("LOG IN".into()),
            certificate: "your certificate",
            other_kind: Kind::Server,
            ..LEADER_AND_AGENT
        };
        for (error, until, expected) in [
            (
                AlertReceived(AlertDescription::CertificateExpired),
                NOW,
                "your login has ended, so log in again: LOG IN. It was good until 2026-01-01T",
            ),
            (
                AlertReceived(AlertDescription::CertificateExpired),
                NOW + 1,
                "by its clock, your certificate is not valid now",
            ),
            (
                AlertReceived(AlertDescription::UnknownCA),
                NOW + 1,
                "it does not accept your login any more, so log in again: LOG IN",
            ),
            (
                AlertReceived(AlertDescription::DecryptError),
                NOW + 1,
                "it does not accept your login any more, so log in again: LOG IN",
            ),
            (
                AlertReceived(AlertDescription::CertificateUnknown),
                NOW + 1,
                "it does not accept your login any more, so log in again: LOG IN",
            ),
            (
                AlertReceived(AlertDescription::CertificateRevoked),
                NOW + 1,
                "it does not accept your login any more, so log in again: LOG IN",
            ),
            (
                InvalidCertificate(CertificateError::UnknownIssuer),
                NOW + 1,
                "the new one: LOG IN --ca-fingerprint FINGERPRINT",
            ),
            (
                InvalidCertificate(CertificateError::BadSignature),
                NOW + 1,
                "the new one: LOG IN --ca-fingerprint FINGERPRINT",
            ),
            (
                InvalidCertificate(CertificateError::Revoked),
                NOW + 1,
                "its certificate has been revoked. If it is to go on, for the next one, on its \
                 machine: netanvil-cli certs renew server",
            ),
        ] {
            let said = meaning(&error, &sides, time(until), time(NOW)).unwrap();
            assert!(said.contains(expected), "{error}: {said}");
        }
    }
}
