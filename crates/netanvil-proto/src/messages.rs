//! JSON bodies of the HTTP APIs for people and scripts: of a test, an agent and a
//! leader daemon.

use netanvil_types::{check_rps, Result, SignalName};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The test that is running, or the last one if that is over.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct TestStatus {
    /// `running`, also before there are any numbers, `draining` while the test
    /// waits for its last requests and takes no more changes, and `completed`.
    /// An agent also has `starting` while it prepares a test or waits for the
    /// leader to start it, `stuck` if threads of an earlier test keep it from
    /// working, and nothing here if there is no test.
    pub state: String,
    pub elapsed_secs: f64,
    pub remaining_secs: f64,
    pub target_rps: f64,
    /// Completed requests per second, in the latest window.
    pub request_rate_rps: f64,
    pub total_requests: u64,
    pub total_errors: u64,
}

/// Body of `PUT /rate` and `PUT /hold`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateRateRequest {
    /// 0 pauses the load.
    pub rps: f64,
}

impl UpdateRateRequest {
    /// The rate, if it is one that a test can have.
    pub fn checked(&self) -> Result<f64> {
        check_rps("rps", self.rps).map(|()| self.rps)
    }
}

/// Answer to `PUT /hold`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct HoldResponse {
    pub ok: bool,
    pub held_rps: f64,
    pub controller_paused: bool,
}

impl HoldResponse {
    pub fn held_at(rps: f64) -> Self {
        Self {
            ok: true,
            held_rps: rps,
            controller_paused: true,
        }
    }
}

/// Answer to `DELETE /hold`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ReleaseResponse {
    pub ok: bool,
    pub resumed: bool,
}

impl ReleaseResponse {
    pub fn resumed() -> Self {
        Self {
            ok: true,
            resumed: true,
        }
    }
}

/// Body of `PUT /controller`. The other fields depend on the action.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateControllerRequest {
    pub action: String,
    #[serde(flatten)]
    #[schema(value_type = Object, additional_properties)]
    pub params: serde_json::Map<String, serde_json::Value>,
}

/// Body of `PUT /targets`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateTargetsRequest {
    pub targets: Vec<String>,
}

/// Body of `PUT /headers`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateMetadataRequest {
    pub headers: Vec<(String, String)>,
}

/// Body of `PUT /signal`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct PushSignalRequest {
    pub name: SignalName,
    pub value: f64,
}
