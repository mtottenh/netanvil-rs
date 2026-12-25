//! PROTOTYPE, to be thrown away: sessions of one I/O worker and their next steps.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use hdrhistogram::Histogram;
use netanvil_types::{ExecutionResult, SessionNext};

/// Results on their way from the request tasks to the loop. On the same thread,
/// and nothing is dropped: there is at most one for each session.
#[derive(Default)]
pub(crate) struct Completed {
    results: RefCell<VecDeque<(u32, ExecutionResult)>>,
    waker: RefCell<Option<Waker>>,
}

impl Completed {
    pub fn push(&self, slot: u32, result: ExecutionResult) {
        self.results.borrow_mut().push_back((slot, result));
        if let Some(waker) = self.waker.borrow_mut().take() {
            waker.wake();
        }
    }

    pub fn pop(&self) -> Option<(u32, ExecutionResult)> {
        self.results.borrow_mut().pop_front()
    }

    /// When the oldest one was complete.
    pub fn oldest(&self) -> Option<Instant> {
        let results = self.results.borrow();
        results.front().map(|(_, r)| r.dispatch_time + r.timing.total)
    }

    pub fn poll_any(&self, cx: &mut Context<'_>) -> Poll<()> {
        if !self.results.borrow().is_empty() {
            return Poll::Ready(());
        }
        *self.waker.borrow_mut() = Some(cx.waker().clone());
        Poll::Pending
    }
}

pub(crate) struct Session<S> {
    pub id: u64,
    pub started: Instant,
    pub thinking: Duration,
    /// The next request, unless the session ends at its next time.
    pub next: Option<S>,
    pub steps: u32,
    in_use: bool,
}

pub(crate) struct Sessions<S> {
    slab: Vec<Session<S>>,
    free: Vec<u32>,
    due: BinaryHeap<Reverse<(Instant, u32)>>,
    pub completed: Rc<Completed>,
    pub active: usize,
    most_active: usize,
    started: u64,
    finished: u64,
    given_up: u64,
    /// Of the first steps, and of the later ones.
    pub delays: [Histogram<u64>; 2],
    durations: Histogram<u64>,
    waits: Histogram<u64>,
    pub resumed: (u64, Duration),
    pub longest_resume: Duration,
    /// Tenths of a second in which a request was late by more than 10 ms, with
    /// the time of the first one, how many there were, and the latest of them.
    pub late: Vec<(Instant, u32, Duration)>,
}

fn histogram() -> Histogram<u64> {
    Histogram::new_with_bounds(1, 3_600_000_000_000, 3).unwrap()
}

impl<S> Sessions<S> {
    pub fn new() -> Self {
        Self {
            slab: Vec::new(),
            free: Vec::new(),
            due: BinaryHeap::new(),
            completed: Rc::default(),
            active: 0,
            most_active: 0,
            started: 0,
            finished: 0,
            given_up: 0,
            delays: [histogram(), histogram()],
            durations: histogram(),
            waits: histogram(),
            resumed: (0, Duration::ZERO),
            longest_resume: Duration::ZERO,
            late: Vec::new(),
        }
    }

    pub fn note_delay(&mut self, at: Instant, delay: Duration) {
        if delay < Duration::from_millis(10) {
            return;
        }
        match self.late.last_mut() {
            Some((from, n, most)) if at.saturating_duration_since(*from).as_millis() < 100 => {
                *n += 1;
                *most = delay.max(*most);
            }
            _ => self.late.push((at, 1, delay)),
        }
    }

    pub fn add(&mut self, id: u64, started: Instant) -> u32 {
        let session = Session {
            id,
            started,
            thinking: Duration::ZERO,
            next: None,
            steps: 0,
            in_use: true,
        };
        self.active += 1;
        self.most_active = self.most_active.max(self.active);
        self.started += 1;
        match self.free.pop() {
            Some(slot) => {
                self.slab[slot as usize] = session;
                slot
            }
            None => {
                self.slab.push(session);
                self.slab.len() as u32 - 1
            }
        }
    }

    pub fn session(&mut self, slot: u32) -> &mut Session<S> {
        &mut self.slab[slot as usize]
    }

    /// Its clock stands at `clock`.
    pub fn plan(&mut self, slot: u32, clock: Instant, next: SessionNext<S>) {
        let session = &mut self.slab[slot as usize];
        let (request, pause) = match next {
            SessionNext::Request(request, pause) => (Some(request), pause),
            SessionNext::Done(pause) => (None, pause),
        };
        session.next = request;
        session.thinking += pause;
        self.due.push(Reverse((clock + pause, slot)));
    }

    pub fn next_due(&self) -> Option<Instant> {
        self.due.peek().map(|Reverse((due, _))| *due)
    }

    pub fn take_next(&mut self) -> Option<(Instant, u32)> {
        self.due.pop().map(|Reverse(next)| next)
    }

    pub fn end(&mut self, slot: u32, at: Instant, finished: bool) {
        let session = &mut self.slab[slot as usize];
        assert!(session.in_use);
        session.in_use = false;
        if finished {
            self.finished += 1;
            let duration = at - session.started;
            self.durations.saturating_record(duration.as_nanos() as u64);
            let wait = duration.saturating_sub(session.thinking);
            self.waits.saturating_record(wait.as_nanos() as u64);
        } else {
            self.given_up += 1;
        }
        self.active -= 1;
        self.free.push(slot);
    }

    /// No steps are started any more.
    pub fn stop(&mut self) {
        self.due.clear();
    }

    pub fn print(&self, core_id: usize) {
        let ms = |h: &Histogram<u64>, q| h.value_at_quantile(q) as f64 / 1e6;
        eprintln!(
            "worker {core_id}: {} sessions started, {} finished, {} given up, {} cut off; most active {}\n  duration p50 {:.1} ms, p99 {:.1} ms; without think time p50 {:.2} ms, p99 {:.2} ms\n  resumed {} times, {:?} on average, at most {:?}",
            self.started, self.finished, self.given_up, self.active, self.most_active,
            ms(&self.durations, 0.5), ms(&self.durations, 0.99),
            ms(&self.waits, 0.5), ms(&self.waits, 0.99),
            self.resumed.0,
            self.resumed.1.checked_div(self.resumed.0 as u32).unwrap_or_default(),
            self.longest_resume,
        );
        for (from, n, most) in &self.late {
            let at = std::time::SystemTime::now() - from.elapsed();
            let at = at.duration_since(std::time::UNIX_EPOCH).unwrap();
            eprintln!("late {core_id} {:.2} {n} {most:.0?}", at.as_secs_f64());
        }
        print_delays(core_id, "first steps (scheduled)", &self.delays[0]);
        print_delays(core_id, "later steps (queue)", &self.delays[1]);
    }
}

pub(crate) fn print_delays(core_id: usize, what: &str, h: &Histogram<u64>) {
    let us = |q| h.value_at_quantile(q) as f64 / 1e3;
    eprintln!(
        "worker {core_id}: delay of {what}: n {}, mean {:.1} us, p50 {:.1}, p90 {:.1}, p99 {:.1}, p99.9 {:.1}, p99.99 {:.1}, max {:.1} us",
        h.len(), h.mean() / 1e3, us(0.5), us(0.9), us(0.99), us(0.999), us(0.9999), us(1.0),
    );
}

pub(crate) fn new_delays() -> Option<Rc<RefCell<Histogram<u64>>>> {
    std::env::var_os("PRINT_DELAYS").map(|_| Rc::new(RefCell::new(histogram())))
}

/// How long the parts of the loop take.
pub(crate) struct Parts(Option<Vec<(&'static str, Histogram<u64>)>>, Vec<Row>);

/// What a tenth of a second was used for: name, time in ns, number of times.
struct Row(Instant, Vec<(&'static str, u64, u32)>, (u64, u64));

impl Parts {
    pub fn new() -> Self {
        Self(std::env::var_os("PRINT_DELAYS").map(|_| Vec::new()), Vec::new())
    }

    fn trace(&mut self, what: &'static str, time: u64) {
        let now = Instant::now();
        let gc = netanvil_types::proto_trace::GC_IN_CALLS.get();
        if self.1.last().is_none_or(|r| (now - r.0).as_millis() >= 100) {
            self.1.push(Row(now, Vec::new(), gc));
        }
        let row = self.1.last_mut().unwrap();
        match row.1.iter_mut().find(|(name, ..)| *name == what) {
            Some((_, sum, n)) => {
                *sum += time;
                *n += 1;
            }
            None => row.1.push((what, time, 1)),
        }
    }

    pub fn print_trace(&self, core_id: usize) {
        if std::env::var_os("TRACE_PARTS").is_none() {
            return;
        }
        for (k, Row(from, parts, gc)) in self.1.iter().enumerate() {
            let at = std::time::SystemTime::now() - from.elapsed();
            let at = at.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
            let gc_after = self.1.get(k + 1).map_or(*gc, |r| r.2);
            let mut line = format!("trace {core_id} {at:.2} gc_in_calls={:.1}/{}", (gc_after.0 - gc.0) as f64 / 1e6, gc_after.1 - gc.1);
            for (name, sum, n) in parts {
                line += &format!(" {}={:.1}/{n}", name.replace(' ', "_"), *sum as f64 / 1e6);
            }
            eprintln!("{line}");
        }
    }

    pub fn begin(&self) -> Option<Instant> {
        self.0.as_ref().map(|_| Instant::now())
    }

    pub fn end(&mut self, what: &'static str, begin: Option<Instant>) {
        let Some((parts, begin)) = self.0.as_mut().zip(begin) else {
            return;
        };
        let time = begin.elapsed().as_nanos() as u64;
        match parts.iter_mut().find(|(name, _)| *name == what) {
            Some((_, h)) => h.saturating_record(time),
            None => {
                let mut h = histogram();
                h.saturating_record(time);
                parts.push((what, h));
            }
        }
        self.trace(what, time);
    }

    pub fn print(&self, core_id: usize) {
        for (what, h) in self.0.iter().flatten() {
            let us = |q| h.value_at_quantile(q) as f64 / 1e3;
            eprintln!(
                "worker {core_id}: part {what:20} n {:8}, total {:6.2} s, mean {:7.1} us, p99 {:7.1}, p99.9 {:7.1}, p99.99 {:7.1}, max {:7.1} us; longer than 0.5 ms: {}, together {:.2} s",
                h.len(), h.mean() * h.len() as f64 / 1e9, h.mean() / 1e3, us(0.99), us(0.999), us(0.9999), us(1.0),
                h.iter_recorded().filter(|v| v.value_iterated_to() > 500_000).map(|v| v.count_at_value()).sum::<u64>(),
                h.iter_recorded().filter(|v| v.value_iterated_to() > 500_000).map(|v| v.count_at_value() as f64 * v.value_iterated_to() as f64 / 1e9).sum::<f64>(),
            );
        }
    }
}
