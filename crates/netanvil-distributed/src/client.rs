//! How the leader reaches its agents.

use std::future::Future;

use netanvil_proto::cluster::{
    NodeDescription, PrepareRequest, RateRequest, Refusal, RefusalCode, ReportRequest,
    StartRequest, StopRequest, TestOutcome, TestReport, TestRequest,
};
use netanvil_serve::{Token, MAX_BODY_BYTES};
use netanvil_types::text::printable;
use netanvil_types::TlsConfig;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Largest accepted answer. The longest are reports, usually with less than
/// 100 KB.
const MAX_ANSWER_BYTES: usize = 8 * 1024 * 1024;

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

/// Agents reached over HTTP, or HTTPS with mutual authentication.
pub struct HttpNodeClient {
    client: reqwest::Client,
    scheme: &'static str,
}

impl HttpNodeClient {
    /// `token` is sent to every agent, also if the connection is not encrypted.
    pub fn new(tls: Option<&TlsConfig>, token: Option<&Token>) -> Result<Self, String> {
        let mut builder = reqwest::Client::builder()
            // Agents are not web sites: a proxy for those cannot reach them.
            .no_proxy()
            // Nor do they send the leader anywhere else.
            .redirect(reqwest::redirect::Policy::none());
        if let Some(token) = token {
            let bearer = format!("Bearer {}", token.reveal());
            let mut value = HeaderValue::from_str(&bearer).map_err(|e| e.to_string())?;
            value.set_sensitive(true);
            builder = builder.default_headers(HeaderMap::from_iter([(AUTHORIZATION, value)]));
        }
        let (builder, scheme) = match tls {
            Some(tls) => {
                let config = netanvil_proto::build_client_config(tls)?;
                (builder.use_preconfigured_tls((*config).clone()), "https")
            }
            None => (builder, "http"),
        };
        let client = builder
            .build()
            .map_err(|e| format!("cannot set up the client for agents: {}", chain(&e)))?;
        Ok(Self { client, scheme })
    }

    async fn command<T: DeserializeOwned>(
        &self,
        addr: &str,
        command: &str,
        request: &impl Serialize,
    ) -> Result<T, NodeError> {
        let url = format!("{}://{addr}/cluster/{command}", self.scheme);
        answer(self.client.post(url).json(request)).await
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
}

/// An error that is not about a command.
#[derive(Deserialize)]
struct OtherError {
    error: String,
}

async fn answer<T: DeserializeOwned>(request: reqwest::RequestBuilder) -> Result<T, NodeError> {
    serde_json::from_slice(&body_of(request).await?)
        .map_err(|e| NodeError::NoAnswer(format!("cannot understand the answer: {e}")))
}

/// The body of a successful answer.
async fn body_of(request: reqwest::RequestBuilder) -> Result<Vec<u8>, NodeError> {
    let no_answer = |e: reqwest::Error| {
        let mut text = chain(&e);
        // The first bytes were not TLS.
        if text.contains("InvalidContentType") {
            text += " (the agent does not seem to use TLS: start it with --tls-ca, --tls-cert \
                     and --tls-key, or do not give these to the leader)";
        }
        NodeError::NoAnswer(text)
    };
    let mut response = request.send().await.map_err(no_answer)?;
    let status = response.status();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(no_answer)? {
        if body.len() + chunk.len() > MAX_ANSWER_BYTES {
            let message = format!("the answer is longer than {MAX_ANSWER_BYTES} bytes");
            return Err(NodeError::NoAnswer(message));
        }
        body.extend_from_slice(&chunk);
    }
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

/// An error with its causes. That of reqwest says what failed, not why.
fn chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text = format!("{text}: {cause}");
        source = cause.source();
    }
    text
}

impl NodeClient for HttpNodeClient {
    async fn describe(&self, addr: &str) -> Result<NodeDescription, NodeError> {
        let url = format!("{}://{addr}/info", self.scheme);
        let body = body_of(self.client.get(url)).await?;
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
        let url = format!("{}://{addr}/cluster/prepare", self.scheme);
        let request = self
            .client
            .post(url)
            .header(CONTENT_TYPE, "application/json");
        let _: serde_json::Value = answer(request.body(body)).await?;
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
    use super::*;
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
        let client = HttpNodeClient::new(None, None).unwrap();
        let refused = client.prepare("127.0.0.1:1", &request).await.unwrap_err();
        let NodeError::Refused { code, message } = refused else {
            panic!("{refused}");
        };
        assert_eq!(code, RefusalCode::Invalid);
        assert!(message.contains("no more than 67108864"), "{message}");
    }
}
