//! What the coordinator of a single node and that of several have in common:
//! asking the rate controller, unless somebody has taken over.

use std::time::Instant;

use netanvil_types::{ControllerView, HoldCommand, HoldState, MetricsSummary, RateController};

/// The rate controller of a test and the hold that can override it.
pub struct ControlLoop {
    /// `None` until load generation starts.
    controller: Option<Box<dyn RateController>>,
    hold: HoldState,
    rate: f64,
    /// When somebody has given a command that can change the rate, until that has
    /// taken effect.
    commanded: Option<Instant>,
}

impl Default for ControlLoop {
    fn default() -> Self {
        Self {
            controller: None,
            hold: HoldState::Released,
            rate: 0.0,
            commanded: None,
        }
    }
}

impl ControlLoop {
    /// Begin with the controller's rate, or with the one that is held already.
    pub fn start(&mut self, controller: Box<dyn RateController>) {
        self.rate = controller.current_rate();
        self.controller = Some(controller);
        self.commanded = None;
        self.apply_hold();
    }

    /// The total rate that applies now.
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// When to call [`update`](Self::update) at the latest, even without new
    /// measurements.
    pub fn next_change(&self) -> Option<Instant> {
        let controller = self.controller.as_ref()?;
        let scheduled = match self.hold {
            HoldState::Held { .. } => None,
            // `None` also if it is too far away to be represented.
            HoldState::Released => controller
                .until_next_change()
                .and_then(|time| Instant::now().checked_add(time)),
        };
        self.commanded.into_iter().chain(scheduled).min()
    }

    /// Decide on the rate. Without new measurements it stays the same, unless
    /// a command or a schedule changes it. A controller does not see what happens
    /// during a hold.
    pub fn update(&mut self, summary: Option<&MetricsSummary>) -> f64 {
        let commanded = self.commanded.take().is_some();
        if let (HoldState::Released, Some(controller)) = (&self.hold, &mut self.controller) {
            self.rate = match summary {
                Some(summary) => controller.update(summary).target_rps,
                None => match controller.take_change() {
                    Some(rate) => rate,
                    None if commanded => controller.current_rate(),
                    None => self.rate,
                },
            };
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
        self.commanded = Some(Instant::now());
        match command {
            HoldCommand::Hold(rps) => {
                tracing::info!(rps, "rate hold engaged");
                self.hold = HoldState::Held { rps };
                if let Some(controller) = &mut self.controller {
                    controller.pause(rps);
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

    /// Change a parameter of the controller. If that changes the rate, it takes
    /// effect with the next update.
    pub fn reconfigure(
        &mut self,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        match &mut self.controller {
            Some(controller) => {
                let answer = controller.apply_update(action, params)?;
                self.commanded = Some(Instant::now());
                Ok(answer)
            }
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
    use std::time::Duration;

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
        fn pause(&mut self, _rps: f64) {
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

    /// Changes to 7 at its time.
    struct Scheduled(Option<Duration>);

    impl RateController for Scheduled {
        fn update(&mut self, _: &MetricsSummary) -> RateDecision {
            unreachable!("nothing was measured")
        }
        fn current_rate(&self) -> f64 {
            1.0
        }
        fn until_next_change(&self) -> Option<Duration> {
            self.0
        }
        fn take_change(&mut self) -> Option<f64> {
            self.0.take().map(|_| 7.0)
        }
    }

    #[test]
    fn a_scheduled_change_needs_no_measurements_but_waits_for_the_end_of_a_hold() {
        let mut control = ControlLoop::default();
        assert_eq!(control.next_change(), None);
        control.start(Box::new(Scheduled(Some(Duration::ZERO))));
        control.hold(HoldCommand::Hold(5.0));
        assert_eq!(control.update(None), 5.0);
        assert_eq!(control.next_change(), None);
        control.hold(HoldCommand::Release);
        assert!(control.next_change().unwrap() <= Instant::now());
        assert_eq!(control.update(None), 7.0);
        assert_eq!(control.next_change(), None);
        assert_eq!(control.update(None), 7.0);
    }

    /// The clock of a controller stands still until the test starts, however long
    /// the setup takes.
    #[test]
    fn a_change_is_due_when_the_clock_of_the_controller_says_so() {
        use crate::{Clock, StepRateController, TestClock};
        let clock = std::sync::Arc::new(TestClock::new());
        let secs = Duration::from_secs;
        let steps = vec![(secs(0), 1.0), (secs(5), 2.0)];
        let controller = StepRateController::new(steps, clock.now(), clock.clone()).unwrap();
        let mut control = ControlLoop::default();
        control.start(Box::new(controller));
        std::thread::sleep(Duration::from_millis(5));
        let now = Instant::now();
        assert!(control.next_change().unwrap() >= now + secs(5));
        clock.advance(secs(4));
        let change = control.next_change().unwrap();
        assert!(change >= now + secs(1) && change < now + secs(5));
    }

    /// All that change the rate without a look at measurements.
    #[test]
    fn commands_need_no_measurements() {
        use crate::controller::StaticRateController;
        let mut control = ControlLoop::default();
        control.hold(HoldCommand::Hold(5.0));
        assert_eq!(control.next_change(), None, "it has not started");
        control.start(Box::new(StaticRateController::new(100.0)));
        assert_eq!(control.next_change(), None);
        let mut check = |command: &dyn Fn(&mut ControlLoop), rate| {
            command(&mut control);
            assert!(control.next_change().unwrap() <= Instant::now());
            assert_eq!(control.update(None), rate);
            assert_eq!(control.next_change(), None);
        };
        check(&|c| c.hold(HoldCommand::Release), 100.0);
        let set_rate = |rps: f64| {
            move |c: &mut ControlLoop| {
                let params = serde_json::json!({ "rps": rps });
                c.reconfigure("set_rate", &params).unwrap();
            }
        };
        check(&set_rate(200.0), 200.0);
        check(&|c| c.hold(HoldCommand::Hold(0.0)), 0.0);
        check(&set_rate(300.0), 0.0);
        check(&|c| c.hold(HoldCommand::Release), 300.0);
        assert!(control.reconfigure("no", &serde_json::json!({})).is_err());
        assert_eq!(control.next_change(), None);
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
