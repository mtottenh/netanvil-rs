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

/// Split `total` into one share per agent.
///
/// What an agent cannot take because of its limit goes to those without one. If
/// all have reached their limits, the rest is split between all of them: how much
/// load a test asks for is up to its rate controller.
pub fn allocate(total: f64, agents: &[Capacity]) -> Vec<f64> {
    let mut shares = vec![0.0; agents.len()];
    let mut open: Vec<usize> = (0..agents.len()).collect();
    let mut rest = total;
    loop {
        let fair = split(rest, open.iter().map(|&i| agents[i].workers));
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
            let extra = split(rest, agents.iter().map(|a| a.workers));
            for (share, extra) in shares.iter_mut().zip(extra) {
                *share += extra;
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

/// Proportional parts of `total`.
fn split(total: f64, workers: impl Iterator<Item = usize> + Clone) -> Vec<f64> {
    let all: usize = workers.clone().sum();
    workers
        .map(|n| total * n as f64 / all.max(1) as f64)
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
        let shares = allocate(100.0, &agents(&[(1, Some(10.0)), (1, Some(30.0))]));
        assert_eq!(shares, [40.0, 60.0]);
    }

    #[test]
    fn a_share_too_small_to_schedule_is_a_pause() {
        let shares = allocate(10.0, &agents(&[(1_000_000_000, None), (1, None)]));
        assert!(shares[0] > 9.9);
        assert_eq!(shares[1], 0.0);
    }
}
