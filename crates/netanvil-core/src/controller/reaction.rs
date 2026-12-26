//! PROTOTYPE for the assessment of the rate control. Not for main.
//!
//! What the arbiter remembers about cuts, commands and violations, as one value
//! with named transitions. It replaces five fields of `Arbiter` (`backoff`,
//! `descent`, `cut_severity`, `episode`, `culprit`) and the functions `may_cut`,
//! `awaits_command`, `wait_for_command`, `see_command`,
//! `stop_waiting_for_command` and the state half of `start_backoff`.
//!
//! With `LIFETIMES_AS_TODAY` it makes the same decisions as the code it
//! replaces, tick by tick, which the recorded decisions of all closed-loop tests
//! prove. Without it, what belongs to an episode of violations ends with it.
//!
//! Each field has one of three lifetimes, and that is the whole design:
//!
//! * the wait: until the effect of a lower rate can show (`Slot::since`,
//!   `Slot::until`, `Cause::Command`),
//! * the episode: from the first cut until a window without a violation
//!   (`Slot::peak`, `Slot::worse`, `Cause::Cut`, `cut_severity`, `since`),
//! * the violation: while a limit is exceeded (`culprit`).

use std::time::{Duration, Instant};

use super::threshold::EXTREME_SEVERITY;

/// A violation that shrank to this part of what it was at the last cut is
/// recovering, so it does not need another cut yet.
const RECOVERING: f64 = 0.8;
/// A violation that grew by this factor since the last cut is not waited out...
const ESCALATING: f64 = 2.0;
/// ... if it is not just one bad window.
const ESCALATING_WINDOWS: u32 = 2;

/// Keep what today's code keeps after an episode has ended: everything, until
/// the next cut or command replaces it. This is open fault B.
pub const LIFETIMES_AS_TODAY: bool = true;

/// What becomes of a cut that a constraint or a stalled target asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing stands in its way.
    Cut,
    /// The rate was lowered less than a feedback delay ago, but it has got much
    /// worse since, for more than one window. Allowed once per event.
    CutAhead,
    /// The rate was lowered less than a feedback delay ago: what the metrics
    /// show may still be the old rate.
    OldNews,
    /// Only the smoothing still remembers the violation.
    Over,
    /// The violation shrinks. Another delay, and the next step is judged from
    /// here.
    Recovering,
}

impl Verdict {
    pub fn cuts(self) -> bool {
        matches!(self, Self::Cut | Self::CutAhead)
    }
}

/// Why the rate was lowered.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Cause {
    /// A limit was exceeded, or the target stalled.
    Cut {
        /// How bad it was, by the worst metric. One event shows in several of
        /// them, and not in all at the same time.
        level: f64,
        /// It did not wait for the effect of the cut before. The same news must
        /// not lead to a third.
        ahead: bool,
        /// The known-good floor reduced it.
        floored: bool,
    },
    /// Somebody lowered the rate; no constraint asked for it.
    Command(Seen),
}

/// What the first window after a command has shown.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Seen {
    NotYet,
    /// A limit was exceeded already. The requests from before can get slower for
    /// as long as the target works on their queue: the wait follows the latency,
    /// and it does not matter how bad it gets.
    Violated { level: f64 },
    /// All was well. What gets bad now is news, and must neither prolong the wait
    /// nor be ignored.
    Well,
}

impl Cause {
    fn level(&self) -> Option<f64> {
        match *self {
            Self::Cut { level, .. } | Self::Command(Seen::Violated { level }) => Some(level),
            Self::Command(Seen::Well) => Some(1.0),
            Self::Command(Seen::NotYet) => None,
        }
    }

    /// Whether a cut may come before the wait is over.
    fn allows_a_cut_ahead(&self) -> bool {
        match self {
            Self::Cut { ahead, .. } => !ahead,
            Self::Command(seen) => !matches!(seen, Seen::Violated { .. }),
        }
    }
}

/// One constraint, or the stalled target, after the rate was lowered.
#[derive(Debug, Clone, Copy)]
struct Slot {
    /// When it started to wait for the effect: when the rate reached the intended
    /// value, or when its violation was last found to be shrinking.
    since: Instant,
    /// When that ends, if it does not depend on the latency any more.
    until: Option<Instant>,
    /// Highest momentary severity while it waited.
    peak: f64,
    /// For how many windows it has been much worse than at the cut.
    worse: u32,
}

impl Slot {
    fn waits(&self, delay: Duration, now: Instant) -> bool {
        match self.until {
            Some(end) => now < end,
            None => now.duration_since(self.since) < delay,
        }
    }

    fn wait_again(&mut self, now: Instant) {
        self.since = now;
        self.until = None;
    }
}

struct Lowered {
    cause: Cause,
    slots: Vec<Slot>,
}

/// A cut that rate-of-change limits spread over several ticks.
pub struct Descent {
    pub target: f64,
    pub binding: usize,
}

pub struct Reaction {
    /// The last time the rate was lowered.
    lowered: Option<Lowered>,
    descent: Option<Descent>,
    /// Severity of each slot at the last cut, or when it was last found to be
    /// recovering.
    cut_severity: Vec<f64>,
    /// Start of the current run of violations, from its first cut.
    since: Option<Instant>,
    /// The rate that caused the violation that is going on.
    culprit: Option<f64>,
}

impl Reaction {
    /// `slots`: one per constraint, and one for missing completions.
    pub fn new(slots: usize) -> Self {
        Self {
            lowered: None,
            descent: None,
            cut_severity: vec![0.0; slots],
            since: None,
            culprit: None,
        }
    }

    // ── Questions ──

    pub fn culprit(&self) -> Option<f64> {
        self.culprit
    }

    pub fn descent(&self) -> Option<&Descent> {
        self.descent.as_ref()
    }

    pub fn last_cut_was_floored(&self) -> bool {
        matches!(
            self.lowered,
            Some(Lowered {
                cause: Cause::Cut { floored: true, .. },
                ..
            })
        )
    }

    /// Whether the metrics of `slot` may still show the rate before it was
    /// lowered by a command.
    pub fn awaits_command(&self, slot: usize, delay: Duration, now: Instant) -> bool {
        self.lowered.as_ref().is_some_and(|lowered| {
            matches!(lowered.cause, Cause::Command(_)) && lowered.slots[slot].waits(delay, now)
        })
    }

    /// What becomes of a cut that `slot` asks for now. `delay` is the time until
    /// its metric shows the effect of a rate change.
    pub fn judge(
        &self,
        slot: usize,
        severity: f64,
        momentary: f64,
        delay: Duration,
        now: Instant,
    ) -> Verdict {
        let Some(lowered) = &self.lowered else {
            return Verdict::Cut;
        };
        let state = &lowered.slots[slot];
        if state.waits(delay, now) {
            let much_worse = severity >= EXTREME_SEVERITY && state.worse >= ESCALATING_WINDOWS;
            return match lowered.cause.allows_a_cut_ahead() && much_worse {
                true => Verdict::CutAhead,
                false => Verdict::OldNews,
            };
        }
        if momentary < 1.0 {
            return Verdict::Over;
        }
        let shrinking = severity <= RECOVERING * self.cut_severity[slot]
            || (severity >= EXTREME_SEVERITY && momentary < RECOVERING * state.peak);
        match shrinking && momentary.is_finite() {
            true => Verdict::Recovering,
            false => Verdict::Cut,
        }
    }

    // ── Transitions ──

    /// `judge`, and remember what it was based on.
    pub fn consider_cut(
        &mut self,
        slot: usize,
        severity: f64,
        momentary: f64,
        delay: Duration,
        now: Instant,
    ) -> Verdict {
        let verdict = self.judge(slot, severity, momentary, delay, now);
        let Some(lowered) = &mut self.lowered else {
            return verdict;
        };
        let state = &mut lowered.slots[slot];
        match verdict {
            // It may still get worse before the cut shows.
            Verdict::OldNews | Verdict::CutAhead => state.peak = state.peak.max(momentary),
            Verdict::Recovering => {
                state.wait_again(now);
                state.peak = momentary;
                self.cut_severity[slot] = severity;
            }
            Verdict::Cut | Verdict::Over => {}
        }
        verdict
    }

    /// A window has ended. `momentary` and `delays` are those of all slots.
    pub fn window(&mut self, momentary: &[f64], delays: &[Duration], now: Instant) {
        let Some(lowered) = &mut self.lowered else {
            return;
        };
        // After a command, the level is only known from this window on, and
        // nothing can be worse than it yet.
        let level = lowered.cause.level();
        if let Cause::Command(seen) = &mut lowered.cause {
            let is_first = *seen == Seen::NotYet;
            if is_first {
                let worst = momentary.iter().copied().fold(0.0, f64::max);
                *seen = match worst >= 1.0 {
                    true => Seen::Violated { level: worst },
                    false => Seen::Well,
                };
            }
            let follows_latency = matches!(seen, Seen::Violated { .. });
            for (state, delay) in lowered.slots.iter_mut().zip(delays) {
                if state.until.is_some() {
                    continue;
                }
                if is_first && !follows_latency {
                    state.until = Some(state.since + *delay);
                } else if !state.waits(*delay, now) {
                    // A wait that is over stays over.
                    state.until = Some(now);
                }
            }
        }
        let Some(level) = level else {
            return;
        };
        for (state, momentary) in lowered.slots.iter_mut().zip(momentary) {
            // What is infinitely bad counts as worse than itself, since nothing
            // shows whether it did get worse.
            let is_worse = *momentary >= ESCALATING * level && *momentary > 1.0;
            state.worse = if is_worse { state.worse + 1 } else { 0 };
        }
    }

    /// Requests pile up at the rate of the command as well. So it is not only the
    /// old ones that are slow, and the metrics can be judged.
    pub fn requests_pile_up(&mut self, now: Instant) {
        if let Some(lowered) = &mut self.lowered {
            if matches!(lowered.cause, Cause::Command(_)) {
                for state in &mut lowered.slots {
                    state.until = Some(state.until.map_or(now, |end| end.min(now)));
                }
            }
        }
    }

    /// A limit is exceeded, or not. `culprit` finds the rate that caused it.
    pub fn violation(&mut self, violated: bool, culprit: impl FnOnce() -> Option<f64>) {
        if !violated {
            self.culprit = None;
        } else if self.culprit.is_none() {
            self.culprit = culprit();
        }
    }

    /// A window with answers and without a violation ends the episode. Returns
    /// how long it took since the first cut.
    pub fn violation_over(&mut self, now: Instant) -> Option<Duration> {
        let start = self.since.take()?;
        self.cut_severity.fill(0.0);
        if !LIFETIMES_AS_TODAY {
            self.forget_the_episode();
        }
        Some(now.duration_since(start))
    }

    /// What was learned about a violation says nothing about the next one. The
    /// waits go on: they are about the rate, not about the violation.
    fn forget_the_episode(&mut self) {
        if let Some(lowered) = &mut self.lowered {
            for state in &mut lowered.slots {
                state.peak = 0.0;
                state.worse = 0;
            }
            if let Cause::Cut { ahead, floored, .. } = &mut lowered.cause {
                (*ahead, *floored) = (false, false);
            }
        }
    }

    /// The rate is cut for `slot`. Returns whether that begins an episode.
    pub fn cut(
        &mut self,
        slot: usize,
        floored: bool,
        severities: &[f64],
        momentary: &[f64],
        delay: Duration,
        now: Instant,
    ) -> bool {
        self.cut_severity.copy_from_slice(severities);
        let ahead = self
            .lowered
            .as_ref()
            .is_some_and(|lowered| lowered.slots[slot].waits(delay, now));
        // What the cut was made for. If smoothing still hid how bad it is, the
        // cut was too gentle, and another one has to be possible.
        let worst = severities.iter().copied().fold(0.0, f64::max);
        let level = match worst >= EXTREME_SEVERITY {
            true => momentary.iter().copied().fold(worst, f64::max),
            false => worst,
        };
        self.lowered = Some(Lowered {
            cause: Cause::Cut {
                level,
                ahead,
                floored,
            },
            slots: momentary
                .iter()
                .map(|peak| Slot {
                    since: now,
                    until: None,
                    peak: *peak,
                    worse: 0,
                })
                .collect(),
        });
        let begins = self.since.is_none();
        self.since.get_or_insert(now);
        begins
    }

    /// The cut leads to `target`, perhaps over several ticks.
    pub fn descend_to(&mut self, target: f64, binding: usize) {
        self.descent = Some(Descent { target, binding });
    }

    /// The rate of the next window is `rate`; `lowest` is the lowest permitted.
    /// While a cut is under way, the wait for its effect has not begun.
    pub fn applied(&mut self, rate: f64, lowest: f64, now: Instant) {
        let Some(descent) = &self.descent else {
            return;
        };
        if let Some(lowered) = &mut self.lowered {
            lowered.slots.iter_mut().for_each(|s| s.wait_again(now));
        }
        if rate <= descent.target.max(lowest) * 1.001 {
            self.descent = None;
        }
    }

    /// A command has lowered the rate to `rate`. A clearly higher rate was last
    /// applied at `since`, so commands that hardly change the rate do not put off
    /// a cut again and again.
    pub fn command(&mut self, rate: f64, since: Option<Instant>, delays: &[Duration], now: Instant) {
        // A cut that is still under way may lead further down.
        if self.descent.as_ref().is_some_and(|d| d.target >= rate) {
            self.descent = None;
        }
        let Some(since) = since else {
            return;
        };
        if delays.iter().all(|delay| now.duration_since(since) >= *delay) {
            return;
        }
        let mut waiting_since = vec![since; delays.len()];
        if let Some(lowered) = &self.lowered {
            if lowered.slots.iter().all(|state| state.since >= since) {
                return;
            }
            for (at, old) in waiting_since.iter_mut().zip(&lowered.slots) {
                *at = since.max(old.since);
            }
        }
        self.lowered = Some(Lowered {
            cause: Cause::Command(Seen::NotYet),
            slots: waiting_since
                .into_iter()
                .map(|since| Slot {
                    since,
                    until: None,
                    peak: 0.0,
                    worse: 0,
                })
                .collect(),
        });
    }

    /// Control was handed back: whatever was in progress belongs to the time
    /// before the hold.
    pub fn resume(&mut self) {
        *self = Self::new(self.cut_severity.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DELAY: Duration = Duration::from_secs(6);

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    /// One slot that was cut at `start` for a violation as severe as `severity`.
    fn after_a_cut(severity: f64, start: Instant) -> Reaction {
        let mut reaction = Reaction::new(1);
        assert_eq!(reaction.judge(0, severity, severity, DELAY, start), Verdict::Cut);
        assert!(reaction.cut(0, false, &[severity], &[severity], DELAY, start));
        reaction
    }

    #[test]
    fn one_cut_per_feedback_delay() {
        let start = Instant::now();
        let reaction = after_a_cut(1.6, start);
        assert_eq!(reaction.judge(0, 1.6, 1.6, DELAY, start + secs(3)), Verdict::OldNews);
        assert_eq!(reaction.judge(0, 1.6, 1.6, DELAY, start + secs(6)), Verdict::Cut);
    }

    #[test]
    fn a_violation_that_shrinks_is_given_another_delay() {
        let start = Instant::now();
        let mut reaction = after_a_cut(2.0, start);
        let later = start + secs(6);
        assert_eq!(reaction.consider_cut(0, 1.5, 1.5, DELAY, later), Verdict::Recovering);
        assert_eq!(reaction.judge(0, 1.5, 1.5, DELAY, later + secs(3)), Verdict::OldNews);
        // From there on it has to shrink again.
        assert_eq!(reaction.judge(0, 1.4, 1.4, DELAY, later + secs(6)), Verdict::Cut);
    }

    #[test]
    fn what_only_smoothing_remembers_is_not_cut() {
        let start = Instant::now();
        let reaction = after_a_cut(2.0, start);
        assert_eq!(reaction.judge(0, 2.0, 0.4, DELAY, start + secs(6)), Verdict::Over);
    }

    #[test]
    fn much_worse_for_two_windows_is_cut_ahead_of_the_feedback_once() {
        let start = Instant::now();
        let mut reaction = after_a_cut(1.5, start);
        for window in 1..=2 {
            reaction.window(&[4.0], &[DELAY], start + secs(window));
        }
        let now = start + secs(2);
        assert_eq!(reaction.judge(0, 4.0, 4.0, DELAY, now), Verdict::CutAhead);
        reaction.cut(0, false, &[4.0], &[4.0], DELAY, now);
        for window in 3..=4 {
            reaction.window(&[9.0], &[DELAY], start + secs(window));
        }
        assert_eq!(reaction.judge(0, 9.0, 9.0, DELAY, start + secs(4)), Verdict::OldNews);
    }

    #[test]
    fn a_command_is_waited_for_like_a_cut() {
        let start = Instant::now();
        let mut reaction = Reaction::new(1);
        reaction.command(500.0, Some(start), &[DELAY], start);
        assert!(reaction.awaits_command(0, DELAY, start + secs(3)));
        // All is well in the first window: what gets bad later is news, but one
        // window is not enough.
        reaction.window(&[0.5], &[DELAY], start + secs(3));
        assert_eq!(reaction.judge(0, 4.0, 4.0, DELAY, start + secs(3)), Verdict::OldNews);
        assert!(!reaction.awaits_command(0, DELAY, start + secs(6)));
        assert_eq!(reaction.judge(0, 4.0, 4.0, DELAY, start + secs(6)), Verdict::Cut);
    }

    /// Open fault B, in the unit that causes it: an outage that is long over makes
    /// the first cut of the next violation wait.
    #[test]
    fn the_peak_of_an_episode_that_is_over_delays_the_next_first_cut() {
        let start = Instant::now();
        // An outage: nothing is answered, which is infinitely bad.
        let mut reaction = after_a_cut(f64::INFINITY, start);
        reaction.consider_cut(0, 10.0, f64::INFINITY, DELAY, start + secs(3));
        // It ends.
        assert_eq!(reaction.violation_over(start + secs(30)), Some(secs(30)));
        // Ten minutes later, another severe violation.
        let later = start + secs(630);
        let verdict = reaction.judge(0, 5.0, 5.0, DELAY, later);
        match LIFETIMES_AS_TODAY {
            true => assert_eq!(verdict, Verdict::Recovering),
            false => assert_eq!(verdict, Verdict::Cut),
        }
    }
}
