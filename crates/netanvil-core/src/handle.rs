use crate::command::WorkerControl;
use crate::leftover::leave_behind;
use netanvil_topology::CpuId;
use netanvil_types::{Counts, MetricsSnapshot};

/// Coordinator's view of an I/O worker in the timer thread architecture.
///
/// Rate, target and stop commands are routed through the timer thread. The
/// coordinator collects metrics, and uses `control_tx` only for what cannot
/// wait for the timer thread, which may be gone after a failure.
///
/// A thread that still runs when its handle is dropped is told to end, and counts
/// as left behind until it does.
pub struct IoWorkerHandle {
    pub metrics_rx: flume::Receiver<MetricsSnapshot>,
    /// If the test has limits: what the worker has counted since the end of the
    /// warmup. Each message replaces the one before.
    pub counts_rx: flume::Receiver<Counts>,
    /// Returns consumed snapshots, so that the worker can reuse their buffers.
    pub recycle_tx: flume::Sender<MetricsSnapshot>,
    pub control_tx: flume::Sender<WorkerControl>,
    pub thread: Option<netanvil_clock::thread::JoinHandle>,
    pub core_id: usize,
    /// The CPU that the worker is pinned to.
    pub cpu: Option<CpuId>,
}

impl Drop for IoWorkerHandle {
    /// The channels do not close by themselves if the timer thread hangs, because
    /// it has the other ends.
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = self.control_tx.send(WorkerControl::Abort);
            leave_behind(thread);
        }
    }
}

/// Life signs of the engine's threads, sent to the coordinating thread.
#[derive(Debug)]
pub enum ThreadEvent {
    /// A worker has built its request pipeline and accepts requests, or a timer
    /// thread has its CPU and priority and waits for its schedule.
    Ready,
    /// A worker or the timer thread has ended.
    Exited(ThreadExit),
}

#[derive(Debug)]
pub struct ThreadExit {
    pub thread: String,
    /// Why the thread failed, or `None` if it ended as intended.
    pub error: Option<String>,
}

impl ThreadExit {
    pub(crate) fn describe(&self) -> String {
        let reason = self.error.as_deref().unwrap_or("exited unexpectedly");
        format!("thread {}: {reason}", self.thread)
    }
}
