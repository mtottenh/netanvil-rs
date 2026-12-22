use netanvil_types::{
    ControllerInfo, ControllerType, MetricsSummary, RateController, RateDecision,
};

/// Rate controller that maintains a constant request rate.
pub struct StaticRateController {
    rps: f64,
}

impl StaticRateController {
    pub fn new(rps: f64) -> Self {
        Self { rps }
    }
}

impl RateController for StaticRateController {
    fn update(&mut self, _summary: &MetricsSummary) -> RateDecision {
        RateDecision {
            target_rps: self.rps,
        }
    }

    fn current_rate(&self) -> f64 {
        self.rps
    }

    fn controller_info(&self) -> ControllerInfo {
        ControllerInfo {
            controller_type: ControllerType::Static,
            current_rps: self.rps,
            editable_actions: vec!["set_rate".into()],
            params: serde_json::json!({
                "rps": self.rps,
            }),
        }
    }

    fn apply_update(
        &mut self,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        match action {
            "set_rate" => {
                let rps = super::non_negative_number(params, "rps")?;
                let old = std::mem::replace(&mut self.rps, rps);
                Ok(serde_json::json!({
                    "ok": true,
                    "previous_rps": old,
                    "new_rps": rps,
                }))
            }
            _ => Err(format!(
                "action '{}' is not valid for controller type 'static'",
                action
            )),
        }
    }
}
