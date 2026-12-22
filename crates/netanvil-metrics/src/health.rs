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
/// Produced by connection health sampling (`ObservedTcpStream` writes),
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
    pub retransmits: Cell<u64>,
    pub lost: Cell<u64>,
}

impl TcpHealthCounters {
    pub fn new() -> Self {
        Self {
            rtt_sum_us: Cell::new(0),
            rtt_count: Cell::new(0),
            rtt_max_us: Cell::new(0),
            retransmits: Cell::new(0),
            lost: Cell::new(0),
        }
    }

    /// Record a TCP_INFO observation.
    #[inline]
    pub fn record(&self, info: &libc::tcp_info) {
        let rtt = info.tcpi_rtt as u64;
        self.rtt_sum_us.set(self.rtt_sum_us.get() + rtt);
        self.rtt_count.set(self.rtt_count.get() + 1);
        if rtt > self.rtt_max_us.get() {
            self.rtt_max_us.set(rtt);
        }
        self.retransmits
            .set(self.retransmits.get() + info.tcpi_total_retrans as u64);
        self.lost.set(self.lost.get() + info.tcpi_lost as u64);
    }

    /// Read and reset all counters.
    pub fn drain(&self) -> TcpHealthSnapshot {
        let snap = TcpHealthSnapshot {
            rtt_sum_us: self.rtt_sum_us.get(),
            rtt_count: self.rtt_count.get(),
            rtt_max_us: self.rtt_max_us.get(),
            retransmits: self.retransmits.get(),
            lost: self.lost.get(),
        };
        self.rtt_sum_us.set(0);
        self.rtt_count.set(0);
        self.rtt_max_us.set(0);
        self.retransmits.set(0);
        self.lost.set(0);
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
