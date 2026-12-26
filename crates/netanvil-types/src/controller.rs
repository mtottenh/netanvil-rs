//! Types for mid-test rate controller introspection and parameter updates.

use serde::{Deserialize, Serialize};

/// Controller type discriminant for introspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum ControllerType {
    Static,
    Step,
    Arbiter,
}

/// Structured description of a rate controller's current state.
/// Returned by `RateController::controller_info()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ControllerInfo {
    /// Controller type discriminant.
    pub controller_type: ControllerType,
    /// Current output RPS.
    pub current_rps: f64,
    /// Actions that can be sent via PUT /controller.
    pub editable_actions: Vec<String>,
    /// Controller-specific parameters (opaque JSON).
    pub params: serde_json::Value,
}

/// A number that a rate controller exports for Prometheus.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControllerMetric {
    /// That of a counter ends with `_total`. All others are gauges.
    pub name: &'static str,
    /// What it means, in a sentence.
    pub help: &'static str,
    pub value: f64,
}

impl ControllerMetric {
    /// Whether it only goes up, so that it still says something after the test.
    pub fn is_counter(&self) -> bool {
        self.name.ends_with("_total")
    }
}

/// Full controller state returned by GET /tests/{id}/controller.
/// Wraps `ControllerInfo` with hold state from the coordinator.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ControllerView {
    #[serde(flatten)]
    pub info: ControllerInfo,
    /// Whether the rate is currently held.
    pub held: bool,
    /// The held RPS value (if held).
    pub held_rps: Option<f64>,
    /// What a hold at 0 has replaced. Only for this program: the API does not say it.
    #[serde(skip)]
    pub before_pause: Option<BeforePause>,
}

/// The rate of a test before somebody held it at 0.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BeforePause {
    pub rps: f64,
    /// Whether somebody held it there. Otherwise, the controller wanted it.
    pub held: bool,
}

/// Hold state for coordinator-level rate override.
#[derive(Debug, Clone, Default)]
pub enum HoldState {
    /// Normal operation: controller.update() runs each tick.
    #[default]
    Released,
    /// Rate is held: skip controller.update(), distribute held_rps.
    Held { rps: f64 },
}

/// Commands for hold/release sent from API to coordinator.
#[derive(Debug, Clone)]
pub enum HoldCommand {
    Hold(f64),
    Release,
}
