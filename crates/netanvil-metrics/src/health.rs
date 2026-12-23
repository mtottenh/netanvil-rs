//! Live connection-health counters.
//!
//! Shared by the HTTP executor, which records sampled socket observations, and
//! the metrics collector, which drains them once per snapshot. Both run on the
//! same core, so `Cell` and `Rc` are sufficient.

use std::cell::Cell;
use std::rc::Rc;

use netanvil_types::TcpHealthSnapshot;

/// Shared CPU affinity observation counters.
///
/// Produced by connection health sampling (the HTTP executor writes),
/// consumed by the metrics collector (`snapshot()` reads and resets).
/// Both live on the same core — `Cell` is sufficient.
pub struct CpuAffinityCounters {
    pub hits: Cell<u64>,
    pub misses: Cell<u64>,
    pub unknown: Cell<u64>,
}

impl CpuAffinityCounters {
    pub fn new() -> Self {
        Self {
            hits: Cell::new(0),
            misses: Cell::new(0),
            unknown: Cell::new(0),
        }
    }

    /// Record a single observation.
    #[inline]
    pub fn record(&self, incoming_cpu: i32, worker_cpu: usize) {
        if incoming_cpu < 0 {
            self.unknown.set(self.unknown.get() + 1);
        } else if incoming_cpu as usize == worker_cpu {
            self.hits.set(self.hits.get() + 1);
        } else {
            self.misses.set(self.misses.get() + 1);
        }
    }

    /// Read and reset all counters. Returns (hits, misses, unknown).
    pub fn drain(&self) -> (u64, u64, u64) {
        let result = (self.hits.get(), self.misses.get(), self.unknown.get());
        self.hits.set(0);
        self.misses.set(0);
        self.unknown.set(0);
        result
    }
}

impl Default for CpuAffinityCounters {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared TCP health observation counters from sampled getsockopt(TCP_INFO).
///
/// Same thread-per-core model as `CpuAffinityCounters` — `Cell` is sufficient.
pub struct TcpHealthCounters {
    pub rtt_sum_us: Cell<u64>,
    pub rtt_count: Cell<u64>,
    pub rtt_max_us: Cell<u64>,
    pub segments_sent: Cell<u64>,
    pub retransmits: Cell<u64>,
}

/// The kernel's running totals of one connection at its latest observation.
#[derive(Debug, Clone, Copy, Default)]
pub struct TcpTotals {
    segments_sent: u32,
    retransmits: u32,
}

impl TcpHealthCounters {
    pub fn new() -> Self {
        Self {
            rtt_sum_us: Cell::new(0),
            rtt_count: Cell::new(0),
            rtt_max_us: Cell::new(0),
            segments_sent: Cell::new(0),
            retransmits: Cell::new(0),
        }
    }

    /// Record a TCP_INFO observation of the connection to which `totals`
    /// belongs. Only what is new since the last one is counted.
    #[inline]
    pub fn record(&self, info: &libc::tcp_info, totals: &mut TcpTotals) {
        let rtt = info.tcpi_rtt as u64;
        self.rtt_sum_us.set(self.rtt_sum_us.get() + rtt);
        self.rtt_count.set(self.rtt_count.get() + 1);
        if rtt > self.rtt_max_us.get() {
            self.rtt_max_us.set(rtt);
        }
        let now = TcpTotals {
            segments_sent: info.tcpi_segs_out,
            retransmits: info.tcpi_total_retrans,
        };
        let add = |sum: &Cell<u64>, now: u32, before: u32| {
            sum.set(sum.get() + u64::from(now.wrapping_sub(before)));
        };
        add(&self.segments_sent, now.segments_sent, totals.segments_sent);
        add(&self.retransmits, now.retransmits, totals.retransmits);
        *totals = now;
    }

    /// Read and reset all counters.
    pub fn drain(&self) -> TcpHealthSnapshot {
        let snap = TcpHealthSnapshot {
            rtt_sum_us: self.rtt_sum_us.get(),
            rtt_count: self.rtt_count.get(),
            rtt_max_us: self.rtt_max_us.get(),
            segments_sent: self.segments_sent.get(),
            retransmits: self.retransmits.get(),
        };
        self.rtt_sum_us.set(0);
        self.rtt_count.set(0);
        self.rtt_max_us.set(0);
        self.segments_sent.set(0);
        self.retransmits.set(0);
        snap
    }
}

impl Default for TcpHealthCounters {
    fn default() -> Self {
        Self::new()
    }
}

/// Bundle of per-core health counter references.
///
/// Passed from the engine to the executor factory so the executor
/// and the metrics collector share the same counters.
#[derive(Clone)]
pub struct HealthCounters {
    pub affinity: Rc<CpuAffinityCounters>,
    pub tcp_health: Rc<TcpHealthCounters>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retransmits_are_counted_once_and_relative_to_what_was_sent() {
        let counters = TcpHealthCounters::new();
        let observe = |totals: &mut TcpTotals, sent, retransmitted| {
            // SAFETY: plain C data, for which zeros are valid.
            let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
            info.tcpi_segs_out = sent;
            info.tcpi_total_retrans = retransmitted;
            counters.record(&info, totals);
        };
        let (mut a, mut b) = (TcpTotals::default(), TcpTotals::default());
        // The same two retransmits are seen by every later observation.
        for sent in [10, 20, 30, 40] {
            observe(&mut a, sent, 2);
        }
        observe(&mut b, 60, 3);
        let seen = counters.drain();
        assert_eq!((seen.segments_sent, seen.retransmits), (100, 5));

        observe(&mut a, 50, 2);
        let seen = counters.drain();
        assert_eq!((seen.segments_sent, seen.retransmits), (10, 0));
    }
}
