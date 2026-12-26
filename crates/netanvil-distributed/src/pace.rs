//! What rate an agent can keep up with.
//!
//! An agent that says that it is saturated is not always too weak for its share: it may
//! start every request, but some a bit late. And one that starts everything does not
//! start the same number in every window. With requests at random times, half of the
//! windows have fewer than expected. So the agent is only limited if it has started fewer
//! than can be explained like that, and the limit rises again as long as it keeps up.

use std::collections::VecDeque;

use netanvil_types::MIN_RPS;

/// An agent that starts this part of its requests keeps up. The rest is not worth
/// changing the shares.
const ENOUGH: f64 = 0.95;
/// How far the number of requests at random times can be from the expected one, in
/// standard deviations. This is asked with every window, and a limit that is wrong takes
/// minutes to rise, longer if the rate has grown since. So the answer has to be safe.
const DEVIATIONS: f64 = 4.0;
/// How many requests have to be due to say what an agent can do. With fewer, that is
/// far off if it is wrong.
const NEEDED: f64 = 50.0;
/// How many seconds the requests of a report can be older than its time. In a short
/// window that is a large part, but it does not add up over several.
const SKEW: f64 = 0.1;
/// If these are not enough, the rate is so low that the shares do not matter.
const MOST_WINDOWS: usize = 100;

/// How fast the limit of an agent rises with every window that it is not saturated.
const GROWTH: f64 = 1.1;
/// The same if it says that it is, but starts everything. It may be at its limit, where
/// more only means that requests start late or never. So this is slow: after something
/// else has kept the agent busy for a while, it takes minutes until it has its share
/// again. The others do the rest meanwhile.
const CAREFUL_GROWTH: f64 = 1.02;

/// The requests of one window.
#[derive(Debug, Clone, Copy)]
struct Window {
    secs: f64,
    due: f64,
    started: f64,
}

/// What a leader knows about the pace of one agent.
#[derive(Debug, Default)]
pub struct Pace {
    /// See [`Capacity::limit`](crate::allocation::Capacity::limit).
    limit: Option<f64>,
    rps: f64,
    /// The lowest rate since the last window was judged, and in the time between the two
    /// before. A report is older than the time at which it is judged, so the window may
    /// have begun in the latter.
    lowest: Option<f64>,
    lowest_before: Option<f64>,
    /// The latest is the first.
    windows: VecDeque<Window>,
    /// The number of the report at the end of the last one.
    seen: u64,
}

impl Pace {
    pub fn limit(&self) -> Option<f64> {
        self.limit
    }

    /// The rate that the agent was told last.
    pub fn rps(&self) -> f64 {
        self.rps
    }

    /// The agent is told to send at this rate from now on. It is told again and again,
    /// also if nothing changes.
    pub fn tell(&mut self, rps: f64) {
        self.rps = rps;
        self.lowest = Some(self.lowest.map_or(rps, |lowest| lowest.min(rps)));
        // It does not matter any more.
        if self.limit.is_some_and(|limit| limit > rps) {
            self.limit = None;
        }
    }

    /// The agent has started so many requests in the `secs` before its report `seq`, and
    /// says whether it is saturated.
    pub fn judge(&mut self, seq: u64, started: u64, secs: f64, is_saturated: bool) {
        if seq == self.seen {
            return;
        }
        self.seen = seq;
        // When the agent changed its rate is not known exactly. So only what was due in
        // any case counts.
        let since_last = self.lowest.take().unwrap_or(self.rps);
        let before = self.lowest_before.replace(since_last);
        let lowest = before.map_or(since_last, |before| before.min(since_last));
        let (due, started) = (lowest * secs, started as f64);
        self.windows.push_front(Window { secs, due, started });
        self.windows.truncate(MOST_WINDOWS);

        let keeps_up = started >= ENOUGH * due;
        let growth = match (is_saturated, self.behind()) {
            (true, Some(started_rate)) => {
                // Never so low that it takes very long until it has its share again.
                let can_do = started_rate.max(self.rps / 10.0).max(MIN_RPS);
                self.limit = Some(can_do);
                // They were about a higher rate.
                self.windows.clear();
                return;
            }
            // Until it does not matter any more or the agent falls behind.
            (true, None) if keeps_up => CAREFUL_GROWTH,
            (true, None) => return,
            (false, _) => GROWTH,
        };
        // It may have been told more than its limit, if the others have one as well. Then
        // it has just shown what it can do.
        let shown = if keeps_up { lowest } else { 0.0 };
        self.limit = self.limit.map(|limit| (limit * growth).max(shown));
    }

    /// The rate at which the agent has started requests in the shortest time until now
    /// that proves that these are too few.
    fn behind(&self) -> Option<f64> {
        let (mut secs, mut due, mut started) = (0.0, 0.0, 0.0);
        for window in &self.windows {
            secs += window.secs;
            due += window.due;
            started += window.started;
            let unexplained = started + DEVIATIONS * f64::sqrt(due) + SKEW * due / secs;
            if due >= NEEDED && unexplained < ENOUGH * due {
                return Some(started / secs);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocation::{allocate, Capacity};

    /// In seconds.
    const STEP: f64 = 0.1;
    /// Between two reports that are judged, and until that.
    const STEPS: u64 = 30;
    const STEPS_LATE: u64 = 12;
    const STEPS_PER_TICK: u64 = 10;

    /// SplitMix64
    struct Random(u64);

    impl Random {
        fn uniform(&mut self) -> f64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
        }

        /// How many requests at random times there are if `mean` are expected.
        fn poisson(&mut self, mean: f64) -> f64 {
            if mean > 100.0 {
                let normal = (0..12).map(|_| self.uniform()).sum::<f64>() - 6.0;
                return (mean + mean.sqrt() * normal).round();
            }
            let (mut n, mut product) = (0.0, self.uniform());
            while product > (-mean).exp() {
                n += 1.0;
                product *= self.uniform();
            }
            n
        }
    }

    /// Two agents with a worker each. This is about the second, as the first can do
    /// everything. Rates are parts of `scale`.
    struct Test {
        scale: f64,
        /// Seed of the times of the requests, if they are random.
        seed: Option<u64>,
        /// What each of both should get at a time in seconds.
        share: fn(f64) -> f64,
        /// What the agent can start at that time.
        capacity: fn(f64) -> f64,
        /// Whether it says that it is saturated although it can start everything.
        is_late: bool,
        secs: f64,
    }

    impl Default for Test {
        fn default() -> Self {
            Self {
                scale: 1000.0,
                seed: None,
                share: |_| 1.0,
                capacity: |_| f64::INFINITY,
                is_late: true,
                secs: 600.0,
            }
        }
    }

    /// The end of each control interval, and the part of its share that the agent got.
    fn run(test: Test) -> Vec<(f64, f64)> {
        let mut random = test.seed.map(Random);
        let mut pace = Pace::default();
        // What was due and what the agent could do of it, at even times.
        let (mut mean, mut whole) = (0.0, 0.0_f64);
        let mut report = (0, 0.0, 0.0);
        let mut result = Vec::new();
        for step in 0..(test.secs / STEP) as u64 {
            let time = step as f64 * STEP;
            let part = step % STEPS;
            if part == 0 && step > 0 {
                let (started, start, end) = report;
                let capacity = test.scale * (test.capacity)(end);
                let is_saturated = test.is_late || pace.rps() > capacity;
                let told_at = time - STEPS_PER_TICK as f64 * STEP;
                let share = test.scale * (test.share)(told_at);
                result.push((time, pace.rps() / share));
                pace.judge(step / STEPS, started, end - start, is_saturated);
            }
            // The rate is told more often than reports are judged.
            if part.is_multiple_of(STEPS_PER_TICK) {
                let capacity = |limit| Capacity { workers: 1, limit };
                let total = 2.0 * test.scale * (test.share)(time);
                let shares = allocate(total, &[capacity(None), capacity(pace.limit())]);
                pace.tell(shares[1]);
            }
            let capacity = test.scale * (test.capacity)(time);
            mean += pace.rps().min(capacity) * STEP;
            if part == STEPS - STEPS_LATE - 1 {
                let started = match &mut random {
                    Some(random) => random.poisson(mean),
                    None => {
                        let before = whole.floor();
                        whole += mean;
                        whole.floor() - before
                    }
                };
                report = (started as u64, report.2, time + STEP);
                mean = 0.0;
            }
        }
        result
    }

    fn mean(values: impl ExactSizeIterator<Item = f64>) -> f64 {
        let n = values.len() as f64;
        values.sum::<f64>() / n
    }

    fn lowest(shares: &[(f64, f64)]) -> f64 {
        shares.iter().map(|s| s.1).fold(f64::MAX, f64::min)
    }

    /// Requests at even times, and at random ones with some seeds.
    fn schedules() -> impl Iterator<Item = Option<u64>> {
        std::iter::once(None).chain((1..=50).map(Some))
    }

    const SCALES: [f64; 4] = [50.0, 500.0, 5000.0, 50_000.0];

    /// Although it says that it is saturated, and although there are never as many
    /// requests as expected. Also if the rate goes to nearly nothing and back, or changes
    /// all the time.
    #[test]
    fn an_agent_that_starts_everything_keeps_its_share() {
        let shares: [fn(f64) -> f64; 3] = [
            |_| 1.0,
            |time| match time {
                200.0..262.5 => 0.01,
                _ => 1.0,
            },
            |time| 1.0 + 0.8 * (time / 40.0).sin(),
        ];
        for (case, share) in shares.into_iter().enumerate() {
            for scale in SCALES {
                for seed in schedules() {
                    let result = run(Test {
                        scale,
                        seed,
                        share,
                        ..Default::default()
                    });
                    let lowest = lowest(&result);
                    assert_eq!(lowest, 1.0, "case {case}, {scale} rps, seed {seed:?}");
                }
            }
        }
    }

    /// It gets a bit more, to see if it can do more. That does not add up.
    #[test]
    fn an_agent_that_is_too_weak_gets_what_it_can_do() {
        for is_late in [true, false] {
            for scale in SCALES {
                for seed in schedules() {
                    let result = run(Test {
                        scale,
                        seed,
                        capacity: |_| 0.4,
                        is_late,
                        ..Default::default()
                    });
                    let case = format!("{is_late}, {scale} rps, seed {seed:?}");
                    // Four windows are enough at any of these rates.
                    let late = &result[4..];
                    let highest = late.iter().map(|s| s.1).fold(0.0, f64::max);
                    assert!(highest < 0.6, "{case}: {highest}");
                    let started = mean(late.iter().map(|s| s.1.min(0.4)));
                    assert!(started > 0.36, "{case}: {started}");
                }
            }
        }
    }

    /// 94% are not enough, but it takes many requests to see that, and the difference
    /// hardly matters. The agent must not lose more than that.
    #[test]
    fn an_agent_that_is_a_bit_too_weak_loses_little() {
        for capacity in [(|_| 0.94) as fn(f64) -> f64, |_| 0.97] {
            for scale in SCALES {
                for seed in schedules() {
                    let result = run(Test {
                        scale,
                        seed,
                        capacity,
                        ..Default::default()
                    });
                    let started = mean(result.iter().map(|s| s.1.min(capacity(0.0))));
                    let case = format!("{scale} rps, seed {seed:?}");
                    assert!(started > capacity(0.0) - 0.04, "{case}: {started}");
                }
            }
        }
    }

    /// Something else runs on its machine for a while, and requests start late ever after.
    #[test]
    fn an_agent_that_was_busy_gets_its_share_back() {
        for scale in SCALES {
            for seed in schedules() {
                let result = run(Test {
                    scale,
                    seed,
                    capacity: |time| match time {
                        60.0..69.0 => 0.3,
                        _ => 2.0,
                    },
                    ..Default::default()
                });
                let case = format!("{scale} rps, seed {seed:?}");
                assert!(lowest(&result) < 0.7, "{case}");
                let end = &result[result.len() - 30..];
                assert_eq!(lowest(end), 1.0, "{case}");
            }
        }
    }

    /// Chance can take away all requests of a single window.
    #[test]
    fn at_a_low_rate_it_takes_several_windows() {
        for scale in [0.5, 2.0, 5.0] {
            let shares = |capacity: fn(f64) -> f64| {
                let of_seed = |seed| {
                    let result = run(Test {
                        scale,
                        seed,
                        capacity,
                        ..Default::default()
                    });
                    let late = &result[100..];
                    let started = mean(late.iter().map(|s| s.1.min(capacity(0.0))));
                    (mean(late.iter().map(|s| s.1)), started)
                };
                let all: Vec<_> = schedules().map(of_seed).collect();
                (mean(all.iter().map(|s| s.0)), mean(all.iter().map(|s| s.1)))
            };
            let (strong, _) = shares(|_| f64::INFINITY);
            let (weak, started) = shares(|_| 0.4);
            assert!(strong > 0.98, "{scale} rps: {strong}");
            assert!((0.38..0.7).contains(&weak), "{scale} rps: {weak}");
            assert!(started > 0.38, "{scale} rps: {started}");
        }
    }

    /// The first time at which the agent has less than this part of its share.
    fn first_below(part: f64, shares: &[(f64, f64)]) -> f64 {
        let below = shares.iter().find(|s| s.1 < part);
        below.map_or(f64::INFINITY, |s| s.0)
    }

    #[test]
    fn a_weak_agent_is_noticed_soon() {
        for (scale, most) in [(20.0, 20.0), (50.0, 12.0), (1000.0, 6.0)] {
            let of_seed = |seed| {
                first_below(
                    0.85,
                    &run(Test {
                        scale,
                        seed,
                        capacity: |_| 0.7,
                        ..Default::default()
                    }),
                )
            };
            let all: Vec<_> = schedules().map(of_seed).collect();
            let secs = mean(all.into_iter());
            assert!(secs <= most, "{scale} rps: {secs}");
        }
    }

    /// It has no local ports for a while, for example.
    #[test]
    fn an_agent_that_started_nothing_gets_its_share_back() {
        let result = run(Test {
            capacity: |time| match time {
                60.0..66.0 => 0.0,
                _ => 2.0,
            },
            is_late: false,
            ..Default::default()
        });
        assert!(lowest(&result) < 0.2);
        assert_eq!(lowest(&result[result.len() - 100..]), 1.0);
    }

    /// Together they can do everything, but none can do it for the other. With and without
    /// starting late ever after.
    #[test]
    fn a_stalled_agent_gets_its_share_back_if_the_others_are_limited_too() {
        const STALL: std::ops::Range<u64> = 10..30;
        for is_late in [false, true] {
            let mut paces = [Pace::default(), Pace::default()];
            let mut enough_since = None;
            for seq in 1..=60 {
                let limits = paces.each_ref().map(|pace| Capacity {
                    workers: 1,
                    limit: pace.limit(),
                });
                for (pace, rps) in paces.iter_mut().zip(allocate(1000.0, &limits)) {
                    pace.tell(rps);
                }
                let mut all = 0.0;
                for (i, pace) in paces.iter_mut().enumerate() {
                    let capacity = if i == 0 && STALL.contains(&seq) {
                        0.0
                    } else {
                        600.0
                    };
                    let is_saturated = is_late || pace.rps() > capacity;
                    let started = pace.rps().min(capacity);
                    pace.judge(seq, (3.0 * started) as u64, 3.0, is_saturated);
                    all += started;
                }
                if all < 950.0 {
                    enough_since = None;
                } else {
                    enough_since.get_or_insert(seq);
                }
            }
            let windows = enough_since.expect("all is well again") - STALL.end;
            assert!(windows <= 15, "{windows} windows, late: {is_late}");
        }
    }

    #[test]
    fn only_a_rate_that_was_kept_up_with_is_the_least_that_it_can_do() {
        for (started, expected) in [(800, 800.0), (600, 440.0)] {
            let mut pace = Pace::default();
            pace.tell(1000.0);
            pace.judge(1, 400, 1.0, true);
            pace.tell(800.0);
            // This one may have begun before the new rate.
            pace.judge(2, 0, 0.0, true);
            pace.limit = Some(400.0);
            pace.judge(3, started, 1.0, false);
            let limit = pace.limit().unwrap();
            assert!((limit - expected).abs() < 1e-6, "{started}: {limit}");
        }
    }

    /// The rate has just risen. That everything was started says nothing about the new one.
    #[test]
    fn a_new_rate_is_not_one_that_it_has_kept_up_with() {
        let mut pace = Pace::default();
        pace.tell(1000.0);
        pace.judge(1, 400, 1.0, true);
        pace.tell(400.0);
        pace.judge(2, 400, 1.0, true);
        pace.tell(400.0);
        // During this window.
        pace.tell(800.0);
        pace.limit = Some(300.0);
        pace.judge(3, 800, 1.0, true);
        assert_eq!(pace.limit(), Some(400.0));
    }

    /// The limit was about another rate.
    #[test]
    fn a_limit_that_is_not_reached_is_forgotten() {
        let result = run(Test {
            share: |time| match time {
                80.0..100.0 => 0.1,
                _ => 1.0,
            },
            capacity: |time| match time {
                60.0..69.0 => 0.3,
                _ => 2.0,
            },
            ..Default::default()
        });
        assert!(first_below(0.7, &result) < 80.0);
        let after = result.iter().position(|s| s.0 > 101.0).unwrap();
        assert_eq!(lowest(&result[after..]), 1.0);
    }

    /// The requests of a report can be a bit older than its time.
    #[test]
    fn counts_that_are_a_bit_old_do_not_matter() {
        let judge = |parts: [f64; 2]| {
            let mut pace = Pace::default();
            for seq in 1..=100 {
                pace.tell(20_000.0);
                let part = parts[seq as usize % 2];
                pace.judge(seq, (20_000.0 * part) as u64, 1.0, true);
            }
            pace.limit()
        };
        assert_eq!(judge([0.9, 1.1]), None);
        assert!(judge([0.85, 0.85]).is_some());
    }

    /// Too few were started at the old rate, but it takes one more window to be sure.
    #[test]
    fn the_limit_is_not_a_part_of_a_rate_that_has_just_fallen() {
        let mut pace = Pace::default();
        pace.tell(100.0);
        pace.judge(1, 206, 3.0, true);
        assert_eq!(pace.limit(), None);
        pace.tell(2.0);
        pace.judge(2, 18, 9.0, true);
        assert_eq!(pace.limit(), Some(224.0 / 12.0));
        // It can do that anyway.
        pace.tell(2.0);
        assert_eq!(pace.limit(), None);
    }

    /// The agent has not sent another since.
    #[test]
    fn a_report_is_judged_once() {
        let mut pace = Pace::default();
        pace.tell(1000.0);
        pace.judge(1, 400, 1.0, true);
        pace.tell(400.0);
        for _ in 0..100 {
            pace.judge(1, 400, 1.0, true);
        }
        assert_eq!(pace.limit(), Some(400.0));
    }
}
