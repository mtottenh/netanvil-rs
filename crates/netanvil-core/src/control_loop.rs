//! What the coordinator of a single node and that of several have in common:
//! asking the rate controller, unless somebody has taken over.

use std::time::Duration;

use netanvil_types::{
    BeforePause, ControllerInfo, ControllerMetric, ControllerView, HoldCommand, HoldState,
    MetricsSummary, RateController,
};

/// The rate controller of a test and the hold that can override it.
pub struct ControlLoop {
    /// `None` until load generation starts.
    controller: Option<Box<dyn RateController>>,
    hold: HoldState,
    /// What a hold at 0 has replaced, so that whoever ends it can go back to that.
    before_pause: Option<BeforePause>,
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
            before_pause: None,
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
            if self.is_paused() {
                let (rps, held) = (self.rate, false);
                let _ = self.before_pause.get_or_insert(BeforePause { rps, held });
            }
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

    fn is_paused(&self) -> bool {
        matches!(self.hold, HoldState::Held { rps } if rps == 0.0)
    }

    /// The rate that is meant to apply now, even if it has not taken effect yet.
    fn chosen(&self) -> Option<BeforePause> {
        let (rps, held) = match self.hold {
            HoldState::Held { rps } => (rps, true),
            HoldState::Released => (self.controller.as_ref()?.current_rate(), false),
        };
        Some(BeforePause { rps, held })
    }

    /// Takes effect with the next update.
    pub fn hold(&mut self, command: HoldCommand) {
        self.commanded = true;
        let is_pause = matches!(command, HoldCommand::Hold(rps) if rps == 0.0);
        // Another pause goes on with the first one.
        if !(is_pause && self.is_paused()) {
            self.before_pause = self.chosen().filter(|_| is_pause);
        }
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
        let controller = self.controller.as_ref()?;
        Some(self.view_of(controller.controller_info()))
    }

    /// The same without all steps of a long schedule.
    pub fn view_in_brief(&self) -> Option<ControllerView> {
        let controller = self.controller.as_ref()?;
        Some(self.view_of(controller.controller_info_in_brief()))
    }

    fn view_of(&self, info: ControllerInfo) -> ControllerView {
        let held_rps = match self.hold {
            HoldState::Held { rps } => Some(rps),
            HoldState::Released => None,
        };
        ControllerView {
            info,
            held: held_rps.is_some(),
            held_rps,
            before_pause: self.before_pause,
        }
    }

    /// Controller-specific values for Prometheus.
    pub fn state(&self) -> Vec<ControllerMetric> {
        let controller = self.controller.as_ref();
        controller.map_or(Vec::new(), |controller| controller.controller_state())
    }
}

/// When somebody held the rate. The result says so, because it is not only about the rate
/// that the test asked for then.
///
/// All times are from the beginning of the load, by the clock of the coordinator.
#[derive(Debug, Default)]
pub struct Holds {
    /// The present rate, and since when.
    now: Option<(f64, Duration)>,
    /// The lowest and the highest one before.
    rates: Option<(f64, f64)>,
    /// How long they were held together.
    time: Duration,
}

/// What nobody notices, such as the rate at which an adaptive test goes on after a pause.
const SHORT_HOLD: Duration = Duration::from_millis(50);

impl Holds {
    /// Somebody has given a command to `control`.
    pub fn follow(&mut self, control: &ControlLoop, at: Duration) {
        self.end(at);
        if let HoldState::Held { rps } = control.hold {
            self.now = Some((rps, at));
        }
    }

    fn end(&mut self, at: Duration) {
        let Some((rate, since)) = self.now.take() else {
            return;
        };
        let time = at.saturating_sub(since);
        if time >= SHORT_HOLD {
            let (lowest, highest) = self.rates.unwrap_or((rate, rate));
            self.rates = Some((lowest.min(rate), highest.max(rate)));
            self.time += time;
        }
    }

    /// What the result has to say about it, if the load has ended `at`.
    pub fn note(&mut self, at: Duration) -> Option<String> {
        self.end(at);
        let rate = |rate: f64| match rate >= 1.0 {
            true => (rate * 10.0).round() / 10.0,
            false => rate,
        };
        let (lowest, highest) = self.rates?;
        let (lowest, highest) = (rate(lowest), rate(highest));
        let time = self.time.as_secs_f64();
        Some(match lowest == highest {
            true => format!("somebody held the rate at {lowest} requests/s for {time:.1} s"),
            false => format!(
                "somebody held the rate at {lowest} to {highest} requests/s, for {time:.1} s in \
                 total"
            ),
        })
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

    /// Whatever has happened since then.
    #[test]
    fn a_pause_knows_what_it_has_replaced() {
        let before = |early: &[Option<f64>], commands: &[Option<f64>]| {
            let mut control = ControlLoop::default();
            let command = |rate: &Option<f64>| rate.map_or(HoldCommand::Release, HoldCommand::Hold);
            early.iter().for_each(|rate| control.hold(command(rate)));
            control.start(Box::new(Counting(100.0)));
            commands.iter().for_each(|rate| control.hold(command(rate)));
            let before = control.view().unwrap().before_pause;
            before.map(|before| (before.rps, before.held))
        };
        let (pause, hold, release) = (Some(0.0), Some(7.0), None);
        for commands in [&[][..], &[hold], &[pause, hold], &[hold, pause, release]] {
            assert_eq!(before(&[], commands), None, "{commands:?}");
        }
        assert_eq!(before(&[], &[pause]), Some((100.0, false)));
        // Without a tick between them, too.
        assert_eq!(before(&[], &[hold, pause]), Some((7.0, true)));
        assert_eq!(before(&[], &[hold, release, pause]), Some((7.0, false)));
        assert_eq!(before(&[], &[hold, pause, pause]), Some((7.0, true)));
        assert_eq!(before(&[], &[pause, hold, pause]), Some((7.0, true)));
        assert_eq!(before(&[pause], &[]), Some((100.0, false)));
        assert_eq!(before(&[hold, pause], &[pause]), Some((7.0, true)));
    }

    #[test]
    fn a_result_says_that_somebody_held_the_rate() {
        let secs = Duration::from_secs_f64;
        let note = |commands: &[(f64, Option<f64>)], end| {
            let (mut control, mut holds) = (ControlLoop::default(), Holds::default());
            for (at, rate) in commands {
                control.hold(rate.map_or(HoldCommand::Release, HoldCommand::Hold));
                holds.follow(&control, secs(*at));
            }
            holds.note(secs(end)).unwrap_or_default()
        };
        assert_eq!(note(&[], 60.0), "");
        assert_eq!(note(&[(3.0, None)], 60.0), "");
        let paused = "somebody held the rate at 0 requests/s for 45.0 s";
        assert_eq!(note(&[(5.0, Some(0.0)), (50.0, None)], 60.0), paused);
        assert_eq!(note(&[(15.0, Some(0.0))], 60.0), paused, "until the end");
        // An adaptive rate goes on from a given one after a pause.
        let goes_on = [
            (5.0, Some(0.0)),
            (50.0, Some(1234.5)),
            (50.001, None),
            (55.0, None),
        ];
        assert_eq!(note(&goes_on, 60.0), paused);
        let several = [
            (0.0, Some(0.5)),
            (10.0, Some(1234.56)),
            (20.0, None),
            (30.0, Some(200.0)),
        ];
        let expected = "somebody held the rate at 0.5 to 1234.6 requests/s, for 50.0 s in total";
        assert_eq!(note(&several, 60.0), expected);
        // The same rate again does not begin another hold.
        let again = [(15.0, Some(0.0)), (30.0, Some(0.0))];
        assert_eq!(note(&again, 60.0), paused);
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
        // The clock of this thread says that the change is long overdue.
        let _sim = netanvil_clock::sim::Sim::start();
        netanvil_clock::blocking::sleep(secs(60));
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
