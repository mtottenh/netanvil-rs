use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use netanvil_types::{
    ControllerInfo, ControllerType, MetricsSummary, RateController, RateDecision,
};

use super::clock::Clock;

/// Rate controller that changes rates at predefined time offsets.
///
/// Steps are `(offset_from_start, rps)` pairs in increasing order of offset.
/// The first step also applies before its offset.
pub struct StepRateController {
    steps: Vec<(Duration, f64)>,
    /// The highest rate of all steps.
    highest_rps: f64,
    current_rps: f64,
    /// Index of the step that `current_rps` is from.
    applied: usize,
    /// Somebody has changed the rate since the coordinator last asked for it.
    was_edited: bool,
    began: Instant,
    /// Moment and schedule position from which elapsed time is counted.
    reference: (Instant, Duration),
    clock: Arc<dyn Clock>,
}

impl StepRateController {
    /// Create a controller whose schedule began at `start_time`. Returns an
    /// error if `steps` is empty or not in increasing time order.
    pub fn new(
        steps: Vec<(Duration, f64)>,
        start_time: Instant,
        clock: Arc<dyn Clock>,
    ) -> netanvil_types::Result<Self> {
        let config = netanvil_types::RateConfig::Step { steps };
        config.validate()?;
        let netanvil_types::RateConfig::Step { steps } = config else {
            unreachable!("constructed as Step above");
        };
        Ok(Self {
            highest_rps: highest(&steps),
            current_rps: steps[0].1,
            applied: 0,
            was_edited: false,
            steps,
            began: start_time,
            reference: (start_time, Duration::ZERO),
            clock,
        })
    }

    /// Jump to the given step index, adjusting the internal time reference
    /// so the step plays out from its full duration.
    fn jump_to_step(&mut self, index: usize) -> Result<f64, String> {
        self.check_index(index)?;
        self.reference = (self.clock.now(), self.steps[index].0);
        self.apply(index);
        self.was_edited = true;
        Ok(self.current_rps)
    }

    fn apply(&mut self, index: usize) {
        self.applied = index;
        self.current_rps = self.steps[index].1;
    }

    fn check_index(&self, index: usize) -> Result<(), String> {
        if index < self.steps.len() {
            Ok(())
        } else {
            Err(format!(
                "step_index {index} out of range (0..{})",
                self.steps.len()
            ))
        }
    }

    /// How far the schedule is.
    fn position(&self) -> Duration {
        self.reference.1 + self.clock.elapsed_since(self.reference.0)
    }

    fn current_step_index(&self) -> usize {
        let position = self.position();
        self.steps
            .partition_point(|(offset, _)| *offset <= position)
            .saturating_sub(1)
    }

    /// When a step begins or has begun, in seconds since the start. `None` if somebody has
    /// jumped to a later one: then it was at another time, or never.
    fn begins(&self, index: usize) -> Option<f64> {
        let (at, position) = self.reference;
        let later = self.steps[index].0.checked_sub(position)?;
        Some((at.saturating_duration_since(self.began) + later).as_secs_f64())
    }

    /// What there is to know, with these steps.
    fn info(&self, steps: Range<usize>) -> ControllerInfo {
        let steps_json: Vec<serde_json::Value> = self.steps[steps]
            .iter()
            .map(|(offset, rps)| {
                serde_json::json!({
                    "offset_secs": offset.as_secs_f64(),
                    "rps": rps,
                })
            })
            .collect();

        ControllerInfo {
            controller_type: ControllerType::Step,
            current_rps: self.current_rps,
            editable_actions: vec!["jump_to_step".into(), "set_step_rps".into()],
            params: serde_json::json!({
                "current_step_index": self.current_step_index(),
                "steps": steps_json,
            }),
        }
    }
}

/// Of a longer schedule, somebody who asks in brief gets so many steps.
const NEAR: usize = 100;

fn highest(steps: &[(Duration, f64)]) -> f64 {
    steps.iter().map(|(_, rps)| *rps).fold(0.0, f64::max)
}

/// Read the `step_index` parameter, if present.
fn step_index(params: &serde_json::Value) -> Result<Option<usize>, String> {
    match params.get("step_index") {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .map(|i| Some(i as usize))
            .ok_or_else(|| "'step_index' must be a non-negative integer".into()),
    }
}

impl RateController for StepRateController {
    fn update(&mut self, _summary: &MetricsSummary) -> RateDecision {
        self.apply(self.current_step_index());
        self.was_edited = false;
        RateDecision {
            target_rps: self.current_rps,
        }
    }

    fn current_rate(&self) -> f64 {
        self.current_rps
    }

    fn until_next_change(&self) -> Option<Duration> {
        if self.was_edited {
            return Some(Duration::ZERO);
        }
        let (offset, _) = self.steps.get(self.applied + 1)?;
        Some(offset.saturating_sub(self.position()))
    }

    fn take_change(&mut self) -> Option<f64> {
        let index = self.current_step_index();
        if index == self.applied && !self.was_edited {
            return None;
        }
        self.apply(index);
        self.was_edited = false;
        Some(self.current_rps)
    }

    /// The schedule went on meanwhile.
    fn resume_from(&mut self, _rps: f64) {
        self.was_edited = true;
    }

    fn controller_info(&self) -> ControllerInfo {
        self.info(0..self.steps.len())
    }

    /// The steps around the current one, and what is needed to tell that there are more.
    fn controller_info_in_brief(&self) -> ControllerInfo {
        let count = self.steps.len();
        let first = self.current_step_index().saturating_sub(NEAR / 2);
        let first = first.min(count.saturating_sub(NEAR));
        let near = first..count.min(first + NEAR);
        let mut info = self.info(near.clone());
        info.params["begins_secs"] = near.map(|index| self.begins(index)).collect();
        info.params["first_step_index"] = first.into();
        info.params["step_count"] = count.into();
        info.params["highest_rps"] = self.highest_rps.into();
        info
    }

    fn apply_update(
        &mut self,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        match action {
            "jump_to_step" => {
                let index = step_index(params)?.ok_or("missing 'step_index' field")?;
                let rps = self.jump_to_step(index)?;
                Ok(serde_json::json!({
                    "ok": true,
                    "step_index": index,
                    "step_rps": rps,
                }))
            }
            // Edits the schedule, so the new rate lasts as long as the step.
            "set_step_rps" => {
                let rps = super::non_negative_number(params, "rps")?;
                let index = step_index(params)?.unwrap_or_else(|| self.current_step_index());
                self.check_index(index)?;
                let previous = std::mem::replace(&mut self.steps[index].1, rps);
                self.highest_rps = highest(&self.steps);
                self.apply(self.current_step_index());
                self.was_edited = true;
                Ok(serde_json::json!({
                    "ok": true,
                    "step_index": index,
                    "previous_rps": previous,
                    "new_rps": rps,
                }))
            }
            _ => Err(format!(
                "action '{}' is not valid for controller type 'step'",
                action
            )),
        }
    }
}
