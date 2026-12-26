//! Rate controller implementations.
//!
//! [`builder::build_rate_controller`] maps a [`netanvil_types::RateConfig`] to a
//! `Box<dyn RateController>`: `Static` and `Step` follow a fixed plan, `Adaptive`
//! is the feedback controller, [`Arbiter`].
//!
//! The arbiter evaluates a set of [`constraint::Constraint`]s every control
//! interval and applies the lowest rate that any of them asks for:
//!
//! - [`threshold::ThresholdConstraint`] enforces a limit (AIMD): it lets the
//!   rate grow while its metric is below the limit and cuts it when not.
//! - [`setpoint::SetpointConstraint`] tracks a target with a PID law on the
//!   logarithm of the rate; [`autotune`] can measure its gains.
//!
//! What concerns the rate as a whole lives in the arbiter: growth, cooldown,
//! rate-of-change limits, one cut per feedback delay, the known-good floor, the
//! ceiling ramp, warmup, and the response to a target that stops answering.
//!
//! All time-dependent behaviour is computed from the clock, not by counting
//! updates, so it does not depend on the control interval.

pub(crate) mod arbiter;
mod attainment;
pub mod autotune;
pub mod builder;
mod ceiling;
pub mod clock;
pub mod constraint;
mod evidence;
mod floor;
mod golden;
mod growth;
mod history;
mod metric;
mod presence;
mod reaction;
pub mod setpoint;
mod shortfall;
pub mod smoothing;
mod static_rate;
mod step_rate;
pub mod threshold;
pub mod trace;
mod wrong_way;

pub use arbiter::{Arbiter, STALL_PATIENCE};
pub use static_rate::StaticRateController;
pub use step_rate::StepRateController;
pub use wrong_way::PATIENCE as WRONG_WAY_PATIENCE;

/// Read a required numeric parameter of a control action.
fn number(params: &serde_json::Value, name: &str) -> Result<f64, String> {
    params
        .get(name)
        .and_then(|v| v.as_f64())
        .ok_or_else(|| format!("'{name}' must be given as a number"))
}

fn positive_number(params: &serde_json::Value, name: &str) -> Result<f64, String> {
    match number(params, name)? {
        v if v > 0.0 && v.is_finite() => Ok(v),
        v => Err(format!("'{name}' must be a positive number, got {v}")),
    }
}

fn non_negative_number(params: &serde_json::Value, name: &str) -> Result<f64, String> {
    match number(params, name)? {
        v if v >= 0.0 && v.is_finite() => Ok(v),
        v => Err(format!(
            "'{name}' must be zero or a positive number, got {v}"
        )),
    }
}

/// How many [`netanvil_types::POLICY_TICK`]s `dt` seconds are.
fn policy_ticks(dt: f64) -> f64 {
    dt / netanvil_types::POLICY_TICK.as_secs_f64()
}

/// What a constraint asks for when its signal is gone for good. If the rate is
/// going to be held, it first goes down to `retreat`.
fn lost_signal(
    behavior: netanvil_types::MissingSignalBehavior,
    rate: f64,
    retreat: Option<f64>,
    hard_backoff: f64,
) -> constraint::Evaluation {
    use constraint::RateRequest;
    use netanvil_types::MissingSignalBehavior;
    let (request, severity) = match behavior {
        MissingSignalBehavior::Ignore => (RateRequest::Absent, 0.0),
        MissingSignalBehavior::Hold => match retreat {
            Some(lower) if lower < rate => (RateRequest::Track(lower), 1.0),
            _ => (RateRequest::Hold, 1.0),
        },
        MissingSignalBehavior::Backoff => {
            (RateRequest::Cut(hard_backoff), threshold::EXTREME_SEVERITY)
        }
    };
    constraint::Evaluation {
        request,
        severity,
        momentary: severity,
        violated: behavior == MissingSignalBehavior::Backoff,
        healthy: false,
    }
}
