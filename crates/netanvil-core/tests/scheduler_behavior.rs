use std::time::{Duration, Instant};

use netanvil_core::{ConstantRateScheduler, PoissonScheduler};
use netanvil_types::{NextRequest, RequestScheduler};

// ---------------------------------------------------------------------------
// ConstantRateScheduler behavioral tests
// ---------------------------------------------------------------------------

#[test]
fn constant_rate_produces_correct_number_of_requests_over_time() {
    let start = Instant::now();
    let mut sched = ConstantRateScheduler::new(1000.0, start, Some(Duration::from_secs(1)));

    let mut count = 0;
    while sched.next_request_time().is_some() {
        count += 1;
    }

    // 1000 RPS for 1 second should produce exactly 1000 requests
    assert_eq!(count, 1000);
}

#[test]
fn constant_rate_spacing_is_uniform() {
    let start = Instant::now();
    let mut sched = ConstantRateScheduler::new(100.0, start, Some(Duration::from_secs(1)));

    let mut times = Vec::new();
    while let Some(t) = sched.next_request_time() {
        times.push(t);
    }

    // Check inter-arrival times are all equal
    let expected_interval = Duration::from_millis(10); // 1/100 = 10ms
    for pair in times.windows(2) {
        let gap = pair[1].duration_since(pair[0]);
        assert_eq!(gap, expected_interval, "spacing should be exactly 10ms");
    }
}

#[test]
fn constant_rate_update_changes_spacing_for_subsequent_requests() {
    let start = Instant::now();
    let mut sched = ConstantRateScheduler::new(100.0, start, None);

    // Consume 10 requests at 100 RPS: t = 0, 10, ... 90ms.
    for _ in 0..10 {
        sched.next_request_time().unwrap();
    }

    // Double the rate halfway through the wait for t = 100ms: the remaining
    // 5ms shrink to 2.5ms, and later gaps are 5ms.
    sched.update_rate(200.0, start + Duration::from_millis(95));
    let t0 = sched.next_request_time().unwrap();
    assert_eq!(t0 - start, Duration::from_micros(97_500));
    let t1 = sched.next_request_time().unwrap();
    let t2 = sched.next_request_time().unwrap();

    assert_eq!(t1.duration_since(t0), Duration::from_millis(5));
    assert_eq!(t2.duration_since(t1), Duration::from_millis(5));
}

#[test]
fn constant_rate_terminates_at_duration() {
    let start = Instant::now();
    let mut sched = ConstantRateScheduler::new(10.0, start, Some(Duration::from_millis(500)));

    let mut count = 0;
    while sched.next_request_time().is_some() {
        count += 1;
    }

    // 10 RPS for 0.5s = 5 requests
    assert_eq!(count, 5);
}

#[test]
fn zero_rate_pauses_until_the_rate_changes() {
    let start = Instant::now();
    let end = start + Duration::from_secs(10);
    let mut sched = ConstantRateScheduler::new(0.0, start, Some(Duration::from_secs(10)));
    assert_eq!(sched.peek(), NextRequest::IdleUntil(Some(end)));
    assert_eq!(sched.next_request_time(), None);

    let resume = start + Duration::from_secs(3);
    sched.update_rate(10.0, resume);
    // Nothing was sent yet, so the first request is due at once.
    assert_eq!(sched.next_request_time(), Some(resume));
    assert_eq!(
        sched.next_request_time(),
        Some(resume + Duration::from_millis(100))
    );
}

#[test]
fn pausing_does_not_cause_a_burst_or_a_lost_interval() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut sched = ConstantRateScheduler::new(10.0, start, None);
    assert_eq!(sched.next_request_time(), Some(at(0)));
    // Paused after 40 of 100ms, resumed much later: 60ms remain.
    sched.update_rate(0.0, at(40));
    sched.update_rate(10.0, at(5_000));
    assert_eq!(sched.next_request_time(), Some(at(5_060)));
}

#[test]
fn rate_increase_shortens_the_pending_wait() {
    let start = Instant::now();
    let mut sched = ConstantRateScheduler::new(0.01, start, None);
    sched.next_request_time();
    // The next request would be due in 100s. At 1000 RPS that is 1ms.
    sched.update_rate(1000.0, start);
    assert_eq!(
        sched.next_request_time(),
        Some(start + Duration::from_millis(1))
    );
}

#[test]
fn overdue_requests_keep_their_intended_time() {
    let start = Instant::now();
    let mut sched = ConstantRateScheduler::new(100.0, start, None);
    sched.next_request_time();
    sched.update_rate(50.0, start + Duration::from_secs(1));
    assert_eq!(
        sched.next_request_time(),
        Some(start + Duration::from_millis(10))
    );
}

#[test]
fn a_schedule_past_its_last_request_can_still_be_sped_up() {
    let start = Instant::now();
    let duration = Duration::from_secs(1);
    let mut sched = ConstantRateScheduler::new(0.5, start, Some(duration));
    sched.next_request_time().unwrap();
    assert_eq!(sched.peek(), NextRequest::IdleUntil(Some(start + duration)));
    sched.update_rate(100.0, start + Duration::from_millis(500));
    assert!(sched.next_request_time().is_some());
}

#[test]
fn extreme_rates_never_panic_and_invalid_ones_are_ignored() {
    let start = Instant::now();
    let rates = [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        -1.0,
        -0.0,
        0.0,
        f64::MIN_POSITIVE,
        1e-300,
        f64::MAX,
    ];
    for initial in rates {
        for update in rates {
            let schedulers: [Box<dyn RequestScheduler>; 2] = [
                Box::new(ConstantRateScheduler::new(initial, start, None)),
                Box::new(PoissonScheduler::with_seed(initial, start, None, 1)),
            ];
            for mut sched in schedulers {
                sched.next_request_time();
                sched.update_rate(update, start);
                sched.next_request_time();
                sched.next_request_time();
            }
        }
    }

    let mut sched = ConstantRateScheduler::new(100.0, start, None);
    sched.next_request_time();
    for invalid in [f64::NAN, f64::INFINITY, -5.0] {
        sched.update_rate(invalid, start);
    }
    assert_eq!(
        sched.next_request_time(),
        Some(start + Duration::from_millis(10))
    );
}

#[test]
fn schedule_always_advances_at_absurd_rates() {
    let start = Instant::now();
    let mut sched = ConstantRateScheduler::new(1e18, start, None);
    let first = sched.next_request_time().unwrap();
    assert!(sched.next_request_time().unwrap() > first);
}

// ---------------------------------------------------------------------------
// PoissonScheduler behavioral tests
// ---------------------------------------------------------------------------

#[test]
fn poisson_produces_approximately_correct_number_of_requests() {
    let start = Instant::now();
    let target_rps = 500.0;
    let duration = Duration::from_secs(10);
    let mut sched = PoissonScheduler::with_seed(target_rps, start, Some(duration), 42);

    let mut count = 0;
    while sched.next_request_time().is_some() {
        count += 1;
    }

    let expected = (target_rps * duration.as_secs_f64()) as i64;
    let deviation = ((count as i64 - expected).abs() as f64) / expected as f64;

    // Poisson: for 5000 expected events, standard deviation is sqrt(5000) ≈ 70.
    // Allow 10% tolerance (very generous for this sample size).
    assert!(
        deviation < 0.10,
        "expected ~{expected} requests, got {count} (deviation {:.1}%)",
        deviation * 100.0
    );
}

#[test]
fn poisson_inter_arrival_times_are_exponentially_distributed() {
    let start = Instant::now();
    let target_rps = 1000.0;
    let duration = Duration::from_secs(5);
    let mut sched = PoissonScheduler::with_seed(target_rps, start, Some(duration), 123);

    let mut times = Vec::new();
    while let Some(t) = sched.next_request_time() {
        times.push(t);
    }

    // Compute inter-arrival times
    let intervals: Vec<f64> = times
        .windows(2)
        .map(|w| w[1].duration_since(w[0]).as_secs_f64())
        .collect();

    // Mean should be approximately 1/rate = 1ms = 0.001s
    let mean: f64 = intervals.iter().sum::<f64>() / intervals.len() as f64;
    let expected_mean = 1.0 / target_rps;
    let mean_deviation = (mean - expected_mean).abs() / expected_mean;
    assert!(
        mean_deviation < 0.05,
        "mean inter-arrival {mean:.6}s, expected {expected_mean:.6}s (deviation {:.1}%)",
        mean_deviation * 100.0
    );

    // Coefficient of variation for exponential distribution should be ~1.0
    let variance: f64 =
        intervals.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / intervals.len() as f64;
    let cv = variance.sqrt() / mean;
    assert!(
        (cv - 1.0).abs() < 0.10,
        "CV should be ~1.0 for exponential, got {cv:.3}"
    );
}

#[test]
fn poisson_times_are_monotonically_increasing() {
    let start = Instant::now();
    let mut sched = PoissonScheduler::with_seed(500.0, start, Some(Duration::from_secs(2)), 99);

    let mut prev = start;
    while let Some(t) = sched.next_request_time() {
        assert!(t >= prev, "times must be monotonically increasing");
        prev = t;
    }
}

#[test]
fn poisson_rate_update_changes_average_interval() {
    let start = Instant::now();
    let mut sched = PoissonScheduler::with_seed(100.0, start, None, 77);

    // Sample 500 intervals at 100 RPS
    let mut intervals_before = Vec::new();
    let mut prev = sched.next_request_time().unwrap();
    for _ in 0..500 {
        let t = sched.next_request_time().unwrap();
        intervals_before.push(t.duration_since(prev).as_secs_f64());
        prev = t;
    }

    // Change to 400 RPS
    sched.update_rate(400.0, prev);

    // Sample 500 more intervals
    let mut intervals_after = Vec::new();
    prev = sched.next_request_time().unwrap();
    for _ in 0..500 {
        let t = sched.next_request_time().unwrap();
        intervals_after.push(t.duration_since(prev).as_secs_f64());
        prev = t;
    }

    let mean_before: f64 = intervals_before.iter().sum::<f64>() / intervals_before.len() as f64;
    let mean_after: f64 = intervals_after.iter().sum::<f64>() / intervals_after.len() as f64;

    // After 4x rate increase, mean interval should be ~4x smaller
    let ratio = mean_before / mean_after;
    assert!(
        (ratio - 4.0).abs() < 1.0,
        "expected ~4x ratio, got {ratio:.2} (before={mean_before:.6}, after={mean_after:.6})"
    );
}

#[test]
fn poisson_deterministic_with_same_seed() {
    let start = Instant::now();
    let duration = Some(Duration::from_secs(1));

    let mut sched1 = PoissonScheduler::with_seed(200.0, start, duration, 42);
    let mut sched2 = PoissonScheduler::with_seed(200.0, start, duration, 42);

    let times1: Vec<_> = std::iter::from_fn(|| sched1.next_request_time()).collect();
    let times2: Vec<_> = std::iter::from_fn(|| sched2.next_request_time()).collect();

    assert_eq!(times1.len(), times2.len());
    for (a, b) in times1.iter().zip(times2.iter()) {
        assert_eq!(a, b);
    }
}

#[test]
fn poisson_first_request_is_not_at_the_start() {
    // A Poisson process has no event at t = 0. The mean first gap is 1/rate.
    let start = Instant::now();
    let n = 2000;
    let total: f64 = (0..n)
        .map(|seed| {
            let mut sched = PoissonScheduler::with_seed(10.0, start, None, seed);
            (sched.next_request_time().unwrap() - start).as_secs_f64()
        })
        .sum();
    let mean = total / n as f64;
    assert!((mean - 0.1).abs() < 0.01, "mean first gap {mean}");
}

#[test]
fn a_rate_too_low_to_matter_does_not_lose_the_remaining_wait() {
    let start = Instant::now();
    let mut scheduler = ConstantRateScheduler::new(1.0, start, None);
    assert_eq!(scheduler.next_request_time(), Some(start));
    scheduler.update_rate(1e-12, start);
    assert_eq!(scheduler.peek(), NextRequest::IdleUntil(None));
    scheduler.update_rate(1.0, start);
    let next = scheduler.next_request_time().unwrap() - start;
    assert!(next.abs_diff(Duration::from_secs(1)) < Duration::from_micros(1));
}

/// Whether the interval is a whole number of nanoseconds or not.
#[test]
fn the_number_of_requests_is_exact() {
    let start = Instant::now();
    let count = |rps: f64, secs, phase, change: bool| {
        let duration = Some(Duration::from_secs(secs));
        let mut scheduler = ConstantRateScheduler::with_phase(rps, start, duration, phase);
        let mut n = 0;
        while let Some(at) = scheduler.next_request_time() {
            n += 1;
            if change && n % 7 == 0 {
                // A pause and other rates take nothing from the wait.
                for rps in [rps * 3.0, 0.0, rps] {
                    scheduler.update_rate(rps, at);
                }
            }
        }
        n
    };
    for change in [false, true] {
        assert_eq!(count(3.0, 10, 0.0, change), 30);
        assert_eq!(count(3.0, 3600, 0.0, change), 10_800);
        assert_eq!(count(7.0, 1000, 0.0, change), 7_000);
        assert_eq!(count(1.0 / 3.0, 9, 0.0, change), 3);
        assert_eq!(count(30_000.0, 100, 0.0, change), 3_000_000);
        // Three workers of a test with one request per second.
        let of_worker = |i| count(1.0 / 3.0, 10, i as f64 / 3.0, change);
        assert_eq!([0, 1, 2].map(of_worker), [4, 3, 3]);
    }

    // The same if it falls behind.
    let duration = Some(Duration::from_secs(10));
    let mut scheduler = ConstantRateScheduler::new(3.0, start, duration);
    let skipped = scheduler.skip_overdue(start + Duration::from_secs(4));
    let rest = std::iter::from_fn(|| scheduler.next_request_time()).count();
    assert_eq!((skipped, rest), (12, 18));
}

#[test]
fn skipping_overdue_requests_counts_each_once() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let duration = Some(Duration::from_secs(2));

    let mut scheduler = ConstantRateScheduler::new(100.0, start, duration);
    assert_eq!(scheduler.skip_overdue(start), 0);
    // Due at 0, 10, .. 990. The one at 1000 is not overdue yet.
    assert_eq!(scheduler.skip_overdue(at(1000)), 100);
    let next = scheduler.next_request_time().unwrap();
    assert!((next - start).abs_diff(Duration::from_secs(1)) < Duration::from_micros(1));
    // Nothing is due after the end, however late it is.
    assert_eq!(scheduler.skip_overdue(at(60_000)), 99);
    assert_eq!(scheduler.next_request_time(), None);
    assert_eq!(scheduler.skip_overdue(at(60_000)), 0);

    let mut paused = ConstantRateScheduler::new(0.0, start, duration);
    assert_eq!(paused.skip_overdue(at(1000)), 0);
}
