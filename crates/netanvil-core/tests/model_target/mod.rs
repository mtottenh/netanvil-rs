//! A target that exists only in the test, behind `RequestExecutor`.
//!
//! It is a model of a server: it serves a number of requests at a time, each
//! for a fixed time, lets some wait for their turn, and refuses the others at
//! once. All of that happens on the clock of the engine (`netanvil_clock`), so
//! on a simulated clock a test knows the answer to every request beforehand,
//! and takes no time.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use netanvil_types::{
    ExecutionResult, HttpRequestSpec, NoopPacketSource, RequestContext, RequestExecutor,
    TimingBreakdown,
};

/// Status of a request that the target has no room for.
pub const REFUSED: u16 = 503;

#[derive(Debug, Clone, Copy)]
pub struct TargetConfig {
    /// How many requests are served at the same time.
    pub places: usize,
    /// How long it takes to serve one.
    pub service_time: Duration,
    /// How many requests may wait for a place, in the order of their arrival.
    /// One more is refused at once.
    pub queue: usize,
}

/// What the target has seen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TargetStats {
    pub served: u64,
    pub refused: u64,
    /// The most requests that waited for a place at the same time.
    pub most_waiting: usize,
}

/// One target for the executors of all workers, as a server is one for all its
/// clients.
#[derive(Clone)]
pub struct Target(Arc<Mutex<State>>);

struct State {
    config: TargetConfig,
    /// When each place is free for the next request.
    free_at: BinaryHeap<Reverse<Instant>>,
    /// When each waiting request gets its place, in that order.
    waiting: VecDeque<Instant>,
    stats: TargetStats,
}

impl Target {
    pub fn new(config: TargetConfig) -> Self {
        assert!(config.places > 0, "a target without a place serves nothing");
        let now = netanvil_clock::now();
        Self(Arc::new(Mutex::new(State {
            config,
            free_at: (0..config.places).map(|_| Reverse(now)).collect(),
            waiting: VecDeque::new(),
            stats: TargetStats::default(),
        })))
    }

    pub fn executor(&self) -> ModelExecutor {
        ModelExecutor(self.clone())
    }

    pub fn stats(&self) -> TargetStats {
        self.0.lock().unwrap().stats
    }

    /// A request arrives. When its response is complete, or `None` if it is
    /// refused.
    fn arrive(&self, now: Instant) -> Option<Instant> {
        let mut state = self.0.lock().unwrap();
        while state.waiting.front().is_some_and(|start| *start <= now) {
            state.waiting.pop_front();
        }
        let Reverse(free) = *state.free_at.peek().expect("there are places");
        if free > now && state.waiting.len() >= state.config.queue {
            state.stats.refused += 1;
            return None;
        }
        state.free_at.pop();
        let start = free.max(now);
        if start > now {
            state.waiting.push_back(start);
            state.stats.most_waiting = state.stats.most_waiting.max(state.waiting.len());
        }
        let done = start + state.config.service_time;
        state.free_at.push(Reverse(done));
        state.stats.served += 1;
        Some(done)
    }
}

/// Sends the requests of one worker to a [`Target`].
pub struct ModelExecutor(Target);

impl RequestExecutor for ModelExecutor {
    type Spec = HttpRequestSpec;
    type PacketSource = NoopPacketSource;

    async fn execute(&self, _spec: &HttpRequestSpec, context: &RequestContext) -> ExecutionResult {
        let arrived = netanvil_clock::now();
        let (status, done) = match self.0.arrive(arrived) {
            Some(done) => (200, done),
            None => (REFUSED, arrived),
        };
        netanvil_clock::sleep_until(done).await;
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: TimingBreakdown {
                total: done.saturating_duration_since(context.dispatch_time),
                ..Default::default()
            },
            status: Some(status),
            bytes_sent: 0,
            bytes_received: 256,
            response_size: 256,
            error: None,
            response_headers: None,
            response_body: None,
        }
    }
}
