//! How the leader reaches its agents.

use std::future::Future;

use netanvil_proto::cluster::{
    NodeDescription, PrepareRequest, RateRequest, Refusal, RefusalCode, ReportRequest, TestOutcome,
    TestReport, TestRequest,
};
use netanvil_types::TlsConfig;
use serde::de::DeserializeOwned;
use serde::Serialize;

/// Largest accepted answer. The longest are reports, usually with less than
/// 100 KB.
const MAX_ANSWER_BYTES: usize = 8 * 1024 * 1024;

/// Why a request to an agent had no success.
#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    /// It is unknown whether the agent carried the request out.
    #[error("{0}")]
    NoAnswer(String),
    /// The agent did not carry the request out.
    #[error("{message}")]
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
        request: &RateRequest,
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
        request: &TestRequest,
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
    pub fn new(tls: Option<&TlsConfig>) -> Result<Self, String> {
        // Agents are not web sites: a proxy for those cannot reach them.
        let builder = reqwest::Client::builder().no_proxy();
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

async fn answer<T: DeserializeOwned>(request: reqwest::RequestBuilder) -> Result<T, NodeError> {
    let no_answer = |e: reqwest::Error| NodeError::NoAnswer(chain(&e));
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
        return serde_json::from_slice(&body)
            .map_err(|e| NodeError::NoAnswer(format!("cannot understand the answer: {e}")));
    }
    match serde_json::from_slice::<Refusal>(&body) {
        Ok(refusal) => Err(NodeError::Refused {
            code: refusal.code,
            message: refusal.error,
        }),
        Err(_) => Err(NodeError::NoAnswer(format!("HTTP status {status}"))),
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
        answer(self.client.get(url)).await
    }

    async fn prepare(&self, addr: &str, request: &PrepareRequest) -> Result<(), NodeError> {
        self.order(addr, "prepare", request).await
    }

    async fn start(&self, addr: &str, request: &RateRequest) -> Result<(), NodeError> {
        self.order(addr, "start", request).await
    }

    async fn set_rate(&self, addr: &str, request: &RateRequest) -> Result<(), NodeError> {
        self.order(addr, "rate", request).await
    }

    async fn report(&self, addr: &str, request: &ReportRequest) -> Result<TestReport, NodeError> {
        self.command(addr, "report", request).await
    }

    async fn stop(&self, addr: &str, request: &TestRequest) -> Result<(), NodeError> {
        self.order(addr, "stop", request).await
    }

    async fn result(&self, addr: &str, request: &TestRequest) -> Result<TestOutcome, NodeError> {
        self.command(addr, "result", request).await
    }
}
