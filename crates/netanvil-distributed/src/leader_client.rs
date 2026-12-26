//! How somebody elsewhere reaches a leader with an API.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use netanvil_proto::cluster::RELEASE;
use netanvil_serve::{ClientTls, Kind};
use netanvil_types::text::printable;
use reqwest::{Client, RequestBuilder, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::json;

use crate::client::{Https, NoAnswer, Origin, OtherError, Sides, MAX_REPORT_BYTES};
use crate::live::{Answer, Question};
use crate::test_info::{TestId, TestInfo};

/// How long a leader may say nothing before its answer is there. It answers at once,
/// so then something is wrong.
const PATIENCE: Duration = Duration::from_secs(5);

/// Why a request had no success. Often in the leader's own words.
#[derive(Debug, thiserror::Error)]
pub enum LeaderError {
    /// It is unknown whether the leader has done what was asked for.
    #[error("{}", printable(.0))]
    NoAnswer(String),
    /// The leader has not done it.
    #[error("{}", printable(.0))]
    Refused(String),
    #[error("there is no such test")]
    NotFound,
}

/// A leader that is another program, and mostly on another machine.
pub struct LeaderClient {
    https: Https,
    tests: Url,
}

impl LeaderClient {
    /// The `address` is a host and a port. `tls` has the certificate of somebody who has
    /// logged in there, and decides who is believed to be that leader. `again` is the command
    /// for the next login.
    pub fn new(address: &str, again: String, tls: Arc<dyn ClientTls>) -> Result<Self, String> {
        let sides = Sides {
            this: "this machine",
            certificate: "your certificate",
            origin: Origin::Login(again),
            other: "a leader-server",
            other_kind: Kind::Server,
        };
        let tests = Url::parse(&format!("https://{address}/tests"));
        Ok(Self {
            tests: tests.map_err(|e| format!("cannot use the address {address}: {e}"))?,
            https: Https::new(tls, sides, Some(PATIENCE))?,
        })
    }

    /// Where a test is, or something about it.
    pub fn url(&self, id: &TestId, what: &str) -> String {
        self.of(id, what).into()
    }

    fn of(&self, id: &TestId, what: &str) -> Url {
        let mut url = self.tests.clone();
        // Never fails for an address with a host.
        if let Ok(mut path) = url.path_segments_mut() {
            path.push(&id.0);
            if !what.is_empty() {
                path.push(what);
            }
        }
        url
    }

    /// All tests that the leader knows, oldest first.
    pub async fn tests(&self) -> Result<Vec<TestInfo>, LeaderError> {
        #[derive(Deserialize)]
        struct List {
            tests: Vec<TestInfo>,
        }
        let list = self.send(|client| client.get(self.tests.clone()));
        let list: List = read(&list.await?)?;
        Ok(list.tests)
    }

    /// What is new about a test.
    pub async fn look(&self, id: &TestId, question: &Question) -> Result<Answer, LeaderError> {
        let answer = self.send(|client| client.get(self.of(id, "live")).query(question));
        read(&answer.await?)
    }

    pub async fn hold(&self, id: &TestId, rps: f64) -> Result<(), LeaderError> {
        let rate = json!({ "rps": rps });
        self.send(|client| client.put(self.of(id, "hold")).json(&rate))
            .await?;
        Ok(())
    }

    pub async fn release(&self, id: &TestId) -> Result<(), LeaderError> {
        self.send(|client| client.delete(self.of(id, "hold")))
            .await?;
        Ok(())
    }

    /// End a test, `now` or after its last requests.
    pub async fn stop(&self, id: &TestId, now: bool) -> Result<(), LeaderError> {
        self.send(|client| client.delete(self.of(id, "")).query(&[("now", now)]))
            .await?;
        Ok(())
    }

    /// The body of a successful answer.
    async fn send(
        &self,
        request: impl FnOnce(Client) -> RequestBuilder,
    ) -> Result<Vec<u8>, LeaderError> {
        let client = self.https.client().map_err(LeaderError::Refused)?;
        let answer = self.https.send(request(client)).await.map_err(no_answer)?;
        let status = answer.status();
        let body = self.https.body(answer, MAX_REPORT_BYTES).await;
        let body = body.map_err(no_answer)?;
        let body = body.map_err(LeaderError::NoAnswer)?;
        if status.is_success() {
            return Ok(body);
        }
        let why = match serde_json::from_slice(&body) {
            Ok(OtherError { error }) => error,
            Err(_) => format!("HTTP status {status}"),
        };
        Err(match status {
            StatusCode::NOT_FOUND => LeaderError::NotFound,
            // It does not know which command helps here.
            StatusCode::FORBIDDEN => LeaderError::Refused(self.https.end_of_login().unwrap_or(why)),
            StatusCode::SERVICE_UNAVAILABLE => LeaderError::Refused(why),
            status if status.is_client_error() => LeaderError::Refused(why),
            _ => LeaderError::NoAnswer(why),
        })
    }
}

fn no_answer(no_answer: NoAnswer) -> LeaderError {
    let NoAnswer {
        meaning,
        was_sent,
        error,
    } = no_answer;
    let why = meaning.unwrap_or_else(|| match error.is_timeout() {
        true => format!("it says nothing for {} s", PATIENCE.as_secs()),
        // The errors around it only say what somebody wanted to do.
        false => {
            let error: &(dyn Error + 'static) = &error;
            let causes = std::iter::successors(Some(error), |&error| error.source());
            causes.last().map_or(String::new(), ToString::to_string)
        }
    });
    match was_sent {
        true => LeaderError::NoAnswer(why),
        false => LeaderError::Refused(why),
    }
}

fn read<T: DeserializeOwned>(body: &[u8]) -> Result<T, LeaderError> {
    /// The one thing that every release says.
    #[derive(Deserialize)]
    struct Release {
        release: String,
    }
    serde_json::from_slice(body).map_err(|e| {
        let other = serde_json::from_slice(body).ok();
        let other = other.filter(|Release { release }| release != RELEASE);
        LeaderError::NoAnswer(match other {
            Some(Release { release }) => format!(
                "it is of release {release}, and this program of {RELEASE}, which does not \
                 understand it: use the same release"
            ),
            None => format!("cannot understand the answer: {e}"),
        })
    })
}
