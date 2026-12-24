use serde::{Deserialize, Serialize};

/// Where the workers of one engine stand among all workers of a test.
///
/// Every worker schedules on its own. Knowing its place, it sends between the
/// others instead of together with them, and draws other random numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    /// Number of the first worker, from 0. The others follow it.
    pub first_worker: usize,
    /// Workers of the whole test.
    pub total_workers: usize,
}

impl Placement {
    /// For a test whose only workers are these.
    pub fn alone(workers: usize) -> Self {
        Self {
            first_worker: 0,
            total_workers: workers,
        }
    }

    /// Whether there is room for so many workers from the first one on.
    pub fn has_room_for(&self, workers: usize) -> bool {
        let end = self.first_worker.checked_add(workers);
        end.is_some_and(|end| end <= self.total_workers)
    }
}
