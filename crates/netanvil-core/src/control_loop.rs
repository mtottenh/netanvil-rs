//! What the coordinator of a single node and that of several have in common:
//! asking the rate controller, unless somebody has taken over.

use std::time::Duration;

use netanvil_types::{
    ControllerMetric, ControllerView, HoldCommand, HoldState, MetricsSummary, RateController,
};

/// The rate controller of a test and the hold that can override it.
pub struct ControlLoop {
    /// `None` until load generation starts.
    controller: Option<Box<dyn RateController>>,
    hold: HoldState,
    rate: f64,
    /// Somebody has given a command that can change the rate, and that has not
    /// taken effect yet.
    commanded: bool,
}

impl Default for ControlLoop {
    fn default() -> Self {
        Self {
            controller: None,
            hold: HoldState::Released,
            rate: 0.0,
            commanded: false,
        }
    }
}

impl ControlLoop {
    /// Begin with the controller's rate, or with the one that is held already.
    pub fn start(&mut self, mut controller: Box<dyn RateController>) {
        self.rate = controller.current_rate();
        if let HoldState::Held { rps } = self.hold {
            controller.pause(rps);
        }
        self.controller = Some(controller);
        self.commanded = false;
        self.apply_hold();
    }

    /// The total rate that applies now.
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// In how much time to call [`update`](Self::update) at the latest, even
    /// without new measurements. Each coordinator and the controller may have a
    /// clock of their own, so this is not a point in time.
    pub fn until_next_change(&self) -> Option<Duration> {
        let controller = self.controller.as_ref()?;
        match self.hold {
            _ if self.commanded => Some(Duration::ZERO),
            HoldState::Held { .. } => None,
            HoldState::Released => controller.until_next_change(),
        }
    }

    /// Decide on the rate. Without new measurements it stays the same, unless
    /// a command or a schedule changes it. A controller does not see what happens
    /// during a hold.
    pub fn update(&mut self, summary: Option<&MetricsSummary>) -> f64 {
        let commanded = std::mem::take(&mut self.commanded);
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
        self.commanded = true;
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
                self.commanded = true;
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
    pub fn state(&self) -> Vec<ControllerMetric> {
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
        log_signals(&summary.external_signals);
    }
}

/// Say what a rate controller gets, which happens in each control interval.
pub fn log_signals(signals: &[(String, f64)]) {
    if !signals.is_empty() {
        let signals = Shown(signals);
        tracing::info!(%signals, "external signals for rate controller");
    }
}

/// The first few signals. Nobody asks for more in a test.
struct Shown<'a>(&'a [(String, f64)]);

impl Shown<'_> {
    const MOST: usize = 10;
}

impl std::fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, (name, value)) in self.0.iter().take(Self::MOST).enumerate() {
            let comma = if i > 0 { ", " } else { "" };
            write!(f, "{comma}{name:?}: {value}")?;
        }
        match self.0.len().saturating_sub(Self::MOST) {
            0 => Ok(()),
            others => write!(f, " and {others} others"),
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
        let rate = |control: &ControlLoop| control.controller.as_ref().unwrap().current_rate();
        assert_eq!(rate(&control), -1.0, "the controller knows about it");
        assert_eq!(control.update(Some(&window)), 5.0);

        control.hold(HoldCommand::Release);
        assert_eq!(control.update(None), 5.0, "no reason to change it");
        assert_eq!(control.update(Some(&window)), 6.0, "from where it was");
        control.hold(HoldCommand::Hold(50.0));
        assert_eq!(control.update(None), 50.0);
        assert_eq!(control.view().unwrap().held_rps, Some(50.0));
        assert_eq!(rate(&control), -1.0, "the controller knows about it");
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
        assert_eq!(control.until_next_change(), None);
        control.start(Box::new(Scheduled(Some(Duration::ZERO))));
        control.hold(HoldCommand::Hold(5.0));
        assert_eq!(control.update(None), 5.0);
        assert_eq!(control.until_next_change(), None);
        control.hold(HoldCommand::Release);
        assert!(control.until_next_change() == Some(Duration::ZERO));
        assert_eq!(control.update(None), 7.0);
        assert_eq!(control.until_next_change(), None);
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
        assert_eq!(control.until_next_change(), Some(secs(5)));
        clock.advance(secs(4));
        assert_eq!(control.until_next_change(), Some(secs(1)));
    }

    /// All that change the rate without a look at measurements.
    #[test]
    fn commands_need_no_measurements() {
        use crate::controller::StaticRateController;
        let mut control = ControlLoop::default();
        control.hold(HoldCommand::Hold(5.0));
        assert_eq!(control.until_next_change(), None, "it has not started");
        control.start(Box::new(StaticRateController::new(100.0)));
        assert_eq!(control.until_next_change(), None);
        let mut check = |command: &dyn Fn(&mut ControlLoop), rate| {
            command(&mut control);
            assert!(control.until_next_change() == Some(Duration::ZERO));
            assert_eq!(control.update(None), rate);
            assert_eq!(control.until_next_change(), None);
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
        assert_eq!(control.until_next_change(), None);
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
