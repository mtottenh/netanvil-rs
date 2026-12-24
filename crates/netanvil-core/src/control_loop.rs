//! What the coordinator of a single node and that of several have in common:
//! asking the rate controller, unless somebody has taken over.

use netanvil_types::{ControllerView, HoldCommand, HoldState, MetricsSummary, RateController};

/// The rate controller of a test and the hold that can override it.
pub struct ControlLoop {
    /// `None` until load generation starts.
    controller: Option<Box<dyn RateController>>,
    hold: HoldState,
    rate: f64,
}

impl Default for ControlLoop {
    fn default() -> Self {
        Self {
            controller: None,
            hold: HoldState::Released,
            rate: 0.0,
        }
    }
}

impl ControlLoop {
    /// Begin with the controller's rate, or with the one that is held already.
    pub fn start(&mut self, controller: Box<dyn RateController>) {
        self.rate = controller.current_rate();
        self.controller = Some(controller);
        self.apply_hold();
    }

    /// The total rate that applies now.
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Decide on the rate. Without new measurements it stays the same, unless
    /// another one is held. A controller does not see what happens during a
    /// hold.
    pub fn update(&mut self, summary: Option<&MetricsSummary>) -> f64 {
        if let (HoldState::Released, Some(controller), Some(summary)) =
            (&self.hold, &mut self.controller, summary)
        {
            self.rate = controller.update(summary).target_rps;
        }
        self.apply_hold();
        self.rate
    }

    fn apply_hold(&mut self) {
        if let HoldState::Held { rps } = self.hold {
            self.rate = rps;
        }
    }

    /// Takes effect with the next update.
    pub fn hold(&mut self, command: HoldCommand) {
        match command {
            HoldCommand::Hold(rps) => {
                tracing::info!(rps, "rate hold engaged");
                self.hold = HoldState::Held { rps };
                if let Some(controller) = &mut self.controller {
                    controller.pause();
                }
            }
            HoldCommand::Release => {
                if let HoldState::Held { rps } = self.hold {
                    tracing::info!(rps, "rate hold released, resuming controller");
                    if let Some(controller) = &mut self.controller {
                        controller.resume_from(rps);
                    }
                }
                self.hold = HoldState::Released;
            }
        }
    }

    /// Complete what the controller has recorded about its decisions. Fails if
    /// some of that is lost.
    pub fn finish(&mut self) -> Result<(), String> {
        let controller = self.controller.as_mut();
        controller.map_or(Ok(()), |controller| controller.finish())
    }

    /// What the user has to know about the control so far.
    pub fn warnings(&self) -> Vec<String> {
        let controller = self.controller.as_ref();
        controller.map_or(Vec::new(), |controller| controller.warnings())
    }

    /// Change a parameter of the controller.
    pub fn reconfigure(
        &mut self,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        match &mut self.controller {
            Some(controller) => controller.apply_update(action, params),
            None => Err("the test has not started yet".into()),
        }
    }

    /// `None` before the start.
    pub fn view(&self) -> Option<ControllerView> {
        let held_rps = match self.hold {
            HoldState::Held { rps } => Some(rps),
            HoldState::Released => None,
        };
        Some(ControllerView {
            info: self.controller.as_ref()?.controller_info(),
            held: held_rps.is_some(),
            held_rps,
        })
    }

    /// Controller-specific values for Prometheus.
    pub fn state(&self) -> Vec<(&'static str, f64)> {
        let controller = self.controller.as_ref();
        controller.map_or(Vec::new(), |controller| controller.controller_state())
    }
}

/// Sources of external signals, by priority.
#[derive(Default)]
pub(crate) struct Signals {
    pub polled: Option<crate::SignalSourceFn>,
    pub pushed: Option<crate::SignalSourceFn>,
}

impl Signals {
    /// Add their values to those from response headers.
    pub fn add_to(&mut self, summary: &mut MetricsSummary) {
        for source in [&mut self.polled, &mut self.pushed].into_iter().flatten() {
            override_signals(&mut summary.external_signals, source());
        }
        if !summary.external_signals.is_empty() {
            tracing::info!(signals = ?summary.external_signals, "external signals for rate controller");
        }
    }
}

/// Add signals. A new value replaces one with the same name.
pub fn override_signals(
    signals: &mut Vec<(String, f64)>,
    new: impl IntoIterator<Item = (String, f64)>,
) {
    for (name, value) in new {
        match signals.iter_mut().find(|(known, _)| *known == name) {
            Some((_, known)) => *known = value,
            None => signals.push((name, value)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_types::RateDecision;

    /// One more for every update.
    struct Counting(f64);

    impl RateController for Counting {
        fn update(&mut self, _: &MetricsSummary) -> RateDecision {
            self.0 += 1.0;
            RateDecision { target_rps: self.0 }
        }
        fn current_rate(&self) -> f64 {
            self.0
        }
        fn resume_from(&mut self, rps: f64) {
            self.0 = rps;
        }
        fn pause(&mut self) {
            self.0 = -1.0;
        }
        fn finish(&mut self) -> Result<(), String> {
            Err("no space".into())
        }
    }

    #[test]
    fn a_hold_overrides_the_controller_until_it_is_released() {
        let window = MetricsSummary::default();
        let mut control = ControlLoop::default();
        assert!(control.view().is_none());
        control.hold(HoldCommand::Hold(5.0));
        control.start(Box::new(Counting(100.0)));
        assert_eq!(control.rate(), 5.0, "held before the start");
        assert_eq!(control.update(Some(&window)), 5.0);

        control.hold(HoldCommand::Release);
        assert_eq!(control.update(None), 5.0, "no reason to change it");
        assert_eq!(control.update(Some(&window)), 6.0, "from where it was");
        control.hold(HoldCommand::Hold(50.0));
        assert_eq!(control.update(None), 50.0);
        assert_eq!(control.view().unwrap().held_rps, Some(50.0));
        let rate = control.controller.as_ref().map(|c| c.current_rate());
        assert_eq!(rate, Some(-1.0), "the controller knows about it");
    }

    #[test]
    fn the_controller_can_say_that_its_record_is_incomplete() {
        let mut control = ControlLoop::default();
        assert_eq!(control.finish(), Ok(()), "it has not started");
        control.start(Box::new(Counting(1.0)));
        assert_eq!(control.finish(), Err("no space".into()));
    }

    #[test]
    fn later_signals_replace_earlier_ones() {
        let signal = |name: &str, value| (name.to_string(), value);
        let mut signals = vec![signal("a", 1.0), signal("b", 2.0)];
        override_signals(&mut signals, [signal("b", 3.0), signal("c", 4.0)]);
        override_signals(&mut signals, [signal("c", 5.0)]);
        assert_eq!(
            signals,
            [signal("a", 1.0), signal("b", 3.0), signal("c", 5.0)]
        );
    }
}
