//! Splitting the rate of a test between its agents.

use netanvil_types::MIN_RPS;

/// What decides about an agent's share.
#[derive(Debug, Clone, Copy)]
pub struct Capacity {
    /// I/O workers. Shares are proportional to them.
    pub workers: usize,
    /// The rate that the agent can keep up with, if it was seen to fall behind.
    pub limit: Option<f64>,
}

/// If all agents are limited, the rest is divided by their limits, but none counts as
/// weaker than this part of its fair share. An agent that got nothing done for a while is
/// only found to be well again if it gets something to do.
const WEAKEST: f64 = 0.25;

/// Split `total` into one share per agent.
///
/// What an agent cannot take because of its limit goes to those without one. If
/// all have reached their limits, they all get more in proportion to these, so that none
/// is much further behind than the others: how much load a test asks for is up to its
/// rate controller.
pub fn allocate(total: f64, agents: &[Capacity]) -> Vec<f64> {
    let mut shares = vec![0.0; agents.len()];
    let mut open: Vec<usize> = (0..agents.len()).collect();
    let mut rest = total;
    loop {
        let fair = split(rest, open.iter().map(|&i| agents[i].workers as f64));
        let (full, still_open): (Vec<_>, Vec<_>) = open
            .iter()
            .copied()
            .zip(fair)
            .partition(|&(i, share)| agents[i].limit.is_some_and(|limit| share > limit));
        if full.is_empty() {
            for (i, share) in still_open {
                shares[i] = share;
            }
            break;
        }
        for (i, _) in full {
            shares[i] = agents[i].limit.unwrap_or(0.0);
            rest -= shares[i];
        }
        open = still_open.into_iter().map(|(i, _)| i).collect();
        if open.is_empty() {
            // Now these are the limits. What they can do is not taken from any of them.
            let fair = split(total, agents.iter().map(|a| a.workers as f64));
            let strength = shares.iter().zip(&fair).map(|(l, f)| l.max(WEAKEST * f));
            let more = split(rest, strength);
            for (share, more) in shares.iter_mut().zip(more) {
                *share += more;
            }
            break;
        }
    }
    for share in &mut shares {
        // An agent cannot schedule less, and an endless wait is a pause.
        if *share < MIN_RPS {
            *share = 0.0;
        }
    }
    shares
}

/// Divide `available` requests between agents that could each use the `wanted`
/// number. If there are not enough, everyone gets its proportion.
pub fn divide(available: u64, wanted: &[u64]) -> Vec<u64> {
    let mut rest_wanted: u128 = wanted.iter().map(|&n| u128::from(n)).sum();
    let mut rest = u128::from(available).min(rest_wanted);
    let mut parts = Vec::with_capacity(wanted.len());
    for &n in wanted {
        // Of what is left, so that nothing is lost by rounding.
        let part = (rest * u128::from(n)).div_ceil(rest_wanted.max(1));
        rest -= part;
        rest_wanted -= u128::from(n);
        parts.push(part as u64);
    }
    parts
}

/// Proportional parts of `total`.
fn split(total: f64, weights: impl Iterator<Item = f64> + Clone) -> Vec<f64> {
    let all: f64 = weights.clone().sum();
    weights
        .map(|weight| total * weight / all.max(f64::MIN_POSITIVE))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agents(list: &[(usize, Option<f64>)]) -> Vec<Capacity> {
        list.iter()
            .map(|&(workers, limit)| Capacity { workers, limit })
            .collect()
    }

    #[test]
    fn shares_follow_the_number_of_workers() {
        let shares = allocate(100.0, &agents(&[(1, None), (3, None)]));
        assert_eq!(shares, [25.0, 75.0]);
        assert!(allocate(100.0, &[]).is_empty());
    }

    #[test]
    fn others_take_what_a_saturated_agent_cannot() {
        let shares = allocate(300.0, &agents(&[(1, Some(40.0)), (1, None), (1, None)]));
        assert_eq!(shares, [40.0, 130.0, 130.0]);
        // The second agent only reaches its limit because of the first.
        let shares = allocate(
            300.0,
            &agents(&[(1, Some(40.0)), (1, Some(110.0)), (1, None)]),
        );
        assert_eq!(shares, [40.0, 110.0, 150.0]);
        // A limit that is not reached changes nothing.
        let shares = allocate(100.0, &agents(&[(1, Some(60.0)), (1, None)]));
        assert_eq!(shares, [50.0, 50.0]);
    }

    #[test]
    fn the_total_does_not_shrink_when_all_are_saturated() {
        let shares = allocate(100.0, &agents(&[(1, Some(20.0)), (1, Some(30.0))]));
        assert_eq!(shares, [40.0, 60.0]);
    }

    /// So that it shows when it is well again. But not at the expense of the others.
    #[test]
    fn an_agent_that_does_nothing_gets_some_of_what_nobody_can_do() {
        let shares = allocate(100.0, &agents(&[(1, Some(0.0)), (1, Some(50.0))]));
        assert_eq!(shares, [10.0, 90.0]);
        let shares = allocate(100.0, &agents(&[(1, Some(0.0)), (1, Some(94.0))]));
        assert!(shares[1] > 94.0, "{shares:?}");
        let shares = allocate(100.0, &agents(&[(1, Some(0.0)), (3, Some(0.0))]));
        assert_eq!(shares, [25.0, 75.0]);
    }

    #[test]
    fn requests_are_divided_without_a_rest() {
        assert_eq!(divide(100, &[10, 20]), [10, 20]);
        assert_eq!(divide(10, &[100, 100, 100]).iter().sum::<u64>(), 10);
        assert_eq!(divide(50, &[300, 100]), [38, 12]);
        assert_eq!(divide(1, &[0, 5, 5]), [0, 1, 0]);
        assert_eq!(divide(5, &[0, 0]), [0, 0]);
        let parts = divide(u64::MAX, &[u64::MAX, u64::MAX]);
        assert_eq!(parts[0] + parts[1], u64::MAX);
    }

    #[test]
    fn a_share_too_small_to_schedule_is_a_pause() {
        let shares = allocate(10.0, &agents(&[(1_000_000_000, None), (1, None)]));
        assert!(shares[0] > 9.9);
        assert_eq!(shares[1], 0.0);
    }
}
