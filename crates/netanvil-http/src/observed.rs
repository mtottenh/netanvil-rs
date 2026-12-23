//! Sampled observations of the sockets that carry the load.

use std::os::fd::{AsRawFd, RawFd};

use netanvil_metrics::{HealthCounters, TcpTotals};
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};

/// What to observe on the sockets of one core, and where to count it.
#[derive(Clone)]
pub struct ObserveConfig {
    /// Fraction of reads followed by an observation, from 0.0 to 1.0.
    pub sample_rate: f64,
    /// Shared with the metrics collector of the same core.
    pub counters: HealthCounters,
}

/// Looks at one socket after some of its reads. Every connection has its own.
///
/// An observation is two `getsockopt` calls that take well under a
/// microsecond together. io_uring can only do the first of them: the kernel
/// limits its `getsockopt` command to the `SOL_SOCKET` level, which excludes
/// `TCP_INFO`.
pub(crate) struct Observer {
    config: ObserveConfig,
    rng: SmallRng,
    totals: TcpTotals,
}

impl Observer {
    pub(crate) fn new(config: ObserveConfig) -> Self {
        Self {
            config,
            rng: SmallRng::from_entropy(),
            totals: TcpTotals::default(),
        }
    }

    /// Called when a read on `socket` completed.
    pub(crate) fn after_read(&mut self, socket: &impl AsRawFd) {
        if self.rng.gen::<f64>() >= self.config.sample_rate {
            return;
        }
        let fd = socket.as_raw_fd();
        let counters = &self.config.counters;
        // The CPU this thread is on, whichever core it was pinned to.
        // SAFETY: the call takes no arguments and touches no memory of ours.
        let worker_cpu = unsafe { libc::sched_getcpu() };
        match getsockopt::<i32>(fd, libc::SOL_SOCKET, libc::SO_INCOMING_CPU) {
            Ok(cpu) if worker_cpu >= 0 => counters.affinity.record(cpu, worker_cpu as usize),
            _ => counters.affinity.record(-1, 0),
        }
        match getsockopt::<libc::tcp_info>(fd, libc::IPPROTO_TCP, libc::TCP_INFO) {
            Ok(info) => counters.tcp_health.record(&info, &mut self.totals),
            Err(e) => tracing::debug!("cannot read TCP_INFO: {e}"),
        }
    }
}

/// Plain C data for which any bytes, zeros included, are a valid value.
trait SockOpt: Copy {}
impl SockOpt for i32 {}
impl SockOpt for libc::tcp_info {}

fn getsockopt<T: SockOpt>(fd: RawFd, level: i32, name: i32) -> std::io::Result<T> {
    // SAFETY: `SockOpt` types may be all zeros. An older kernel that knows
    // fewer fields than `T` leaves the others at zero.
    let mut value: T = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<T>() as libc::socklen_t;
    // SAFETY: the kernel writes at most `len` bytes to `value`.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            level,
            name,
            (&mut value as *mut T).cast(),
            &mut len as *mut _,
        )
    };
    if rc == 0 {
        Ok(value)
    } else {
        Err(std::io::Error::last_os_error())
    }
}
