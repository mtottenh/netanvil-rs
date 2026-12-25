//! A queue in front of some servers, simulated request by request.
//!
//! The smooth curves of the other models hide what makes a queue hard to
//! control: percentiles are those of samples, a pool of servers gives hardly any
//! warning before it is overloaded, latency shows only when requests complete,
//! timeouts show only when they expire, and a backlog has to be worked off.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::time::Duration;

use netanvil_metrics::{summarize, LatencyHistograms};
use netanvil_types::{Counts, MetricsSummary, Outcome};

use super::Noise;

/// In nanoseconds, so that events can be sorted.
type Time = u64;

const SECOND: f64 = 1e9;
/// How often a queue notices that it has more servers.
const POLL: Time = 50_000_000;

/// Something that changes during a test, as a function of the time in seconds.
pub type Course = Box<dyn Fn(f64) -> f64>;

pub fn during(from: f64, to: f64, inside: f64, outside: f64) -> Course {
    Box::new(move |t| if t >= from && t < to { inside } else { outside })
}

/// One source of load, and what it measures.
#[derive(Default)]
pub struct Client {
    pub rate: f64,
    pub counts: Counts,
    pub histograms: LatencyHistograms,
    pub in_flight: usize,
    last_arrival: Time,
    next_arrival: Option<Time>,
}

struct Request {
    arrival: Time,
    client: usize,
    /// Still waited for by the client.
    open: bool,
}

/// Open-loop clients in front of a first-come, first-served queue.
pub struct RequestQueue {
    pub clients: Vec<Client>,
    /// How many requests are served at a time. With 0, the target hangs.
    pub servers: Course,
    /// Factor for the time that a request takes.
    pub slowness: Course,
    /// Part of the requests that are turned down at once.
    pub refused: Course,
    /// Part of the requests that never get an answer.
    pub lost: Course,
    pub timeout_s: f64,
    /// Requests that all clients together may have in flight.
    pub limit: usize,
    /// Median in seconds, and spread in terms of the logarithm.
    service: (f64, f64),
    /// Requests arrive at random instead of evenly.
    random_arrivals: bool,
    noise: Noise,

    now: Time,
    next_poll: Time,
    /// Requests by number. The first one has the number `first`.
    requests: VecDeque<Request>,
    first: u64,
    /// The oldest request that may still time out.
    timeout_from: u64,
    waiting: VecDeque<u64>,
    /// Ends of the requests that are being served.
    serving: BinaryHeap<Reverse<(Time, u64)>>,
}

impl RequestQueue {
    fn new(seed: u64, servers: f64, service: (f64, f64)) -> Self {
        Self {
            clients: vec![Client::default()],
            servers: Box::new(move |_| servers),
            slowness: Box::new(|_| 1.0),
            refused: Box::new(|_| 0.0),
            lost: Box::new(|_| 0.0),
            timeout_s: 30.0,
            limit: 4096,
            service,
            random_arrivals: false,
            noise: Noise(seed),
            now: 0,
            next_poll: 0,
            requests: VecDeque::new(),
            first: 0,
            timeout_from: 0,
            waiting: VecDeque::new(),
            serving: BinaryHeap::new(),
        }
    }

    /// 20 servers that need 20 ms each: 1000 rps, and hardly any sign before.
    pub fn pool(seed: u64) -> Self {
        Self::new(seed, 20.0, (0.0191, 0.3))
    }

    /// One server that needs 1 ms: 1000 rps, with a latency that rises early.
    pub fn single(seed: u64) -> Self {
        Self {
            random_arrivals: true,
            ..Self::new(seed, 1.0, (0.000_607, 1.0))
        }
    }

    fn gap(&mut self, rate: f64) -> Time {
        let mean = SECOND / rate;
        let gap = match self.random_arrivals {
            true => -mean * (1.0 - self.noise.uniform()).ln(),
            false => mean,
        };
        gap.max(1.0) as Time
    }

    fn at(course: &Course, now: Time) -> f64 {
        course(now as f64 / SECOND)
    }

    fn request(&mut self, id: u64) -> &mut Request {
        &mut self.requests[(id - self.first) as usize]
    }

    fn serve(&mut self) {
        let servers = Self::at(&self.servers, self.now) as usize;
        while self.serving.len() < servers {
            let Some(id) = self.waiting.pop_front() else {
                return;
            };
            let (median, spread) = self.service;
            let slowness = Self::at(&self.slowness, self.now);
            let secs = median * slowness * (spread * self.noise.next()).exp();
            let end = self.now + (secs * SECOND) as Time;
            self.serving.push(Reverse((end, id)));
        }
    }

    fn arrive(&mut self, client: usize) {
        let gap = self.gap(self.clients[client].rate);
        let refused = self.noise.uniform() < Self::at(&self.refused, self.now);
        let lost = Self::at(&self.lost, self.now);
        let lost = lost > 0.0 && self.noise.uniform() < lost;
        let limit = self.limit / self.clients.len();
        let c = &mut self.clients[client];
        c.last_arrival = self.now;
        c.next_arrival = Some(self.now + gap);
        if c.in_flight >= limit {
            c.counts.in_flight_drops += 1;
        } else if refused {
            c.counts.add_outcome(Outcome::NotConnected);
        } else {
            c.in_flight += 1;
            if !lost {
                let id = self.first + self.requests.len() as u64;
                self.waiting.push_back(id);
            }
            self.requests.push_back(Request {
                arrival: self.now,
                client,
                open: true,
            });
            self.serve();
        }
    }

    fn complete(&mut self) {
        let Some(Reverse((now, id))) = self.serving.pop() else {
            return;
        };
        let request = self.request(id);
        if request.open {
            request.open = false;
            let (client, taken) = (request.client, now - request.arrival);
            let c = &mut self.clients[client];
            c.in_flight -= 1;
            c.counts.add_outcome(Outcome::Success);
            c.histograms.response_time.saturating_record(taken);
            c.histograms.service_time.saturating_record(taken);
        }
        self.serve();
    }

    /// When the oldest request that is still waited for times out.
    fn next_timeout(&mut self) -> Time {
        while let Some(r) = self.requests.get((self.timeout_from - self.first) as usize) {
            if r.open {
                return r.arrival + (self.timeout_s * SECOND) as Time;
            }
            self.timeout_from += 1;
        }
        Time::MAX
    }

    fn time_out(&mut self) {
        let request = self.request(self.timeout_from);
        request.open = false;
        let client = request.client;
        self.clients[client].in_flight -= 1;
        self.clients[client].counts.add_outcome(Outcome::TimedOut);
    }

    /// Forget requests that nobody will ask for.
    fn forget(&mut self) {
        let served = self.serving.iter().map(|Reverse((_, id))| *id).min();
        let oldest = [served, self.waiting.front().copied()];
        let oldest = oldest.into_iter().flatten().min().unwrap_or(u64::MAX);
        while self.first < oldest.min(self.timeout_from) && self.requests.pop_front().is_some() {
            self.first += 1;
        }
    }

    pub fn set_rate(&mut self, client: usize, rate: f64) {
        if rate == self.clients[client].rate {
            return;
        }
        let next = match rate > 0.0 {
            true => Some((self.clients[client].last_arrival + self.gap(rate)).max(self.now)),
            false => None,
        };
        let c = &mut self.clients[client];
        (c.rate, c.next_arrival) = (rate, next);
    }

    /// Let the time pass until `secs` after the start.
    pub fn run_to(&mut self, secs: f64) {
        let until = (secs * SECOND).round() as Time;
        loop {
            let arrivals = self.clients.iter().enumerate();
            let arrival = arrivals
                .filter_map(|(i, c)| Some((c.next_arrival?, i)))
                .min()
                .unwrap_or((Time::MAX, 0));
            let completion = self.serving.peek().map_or(Time::MAX, |Reverse(e)| e.0);
            let timeout = self.next_timeout();
            let next = arrival.0.min(completion).min(timeout).min(self.next_poll);
            if next >= until {
                self.now = until;
                return;
            }
            self.now = next;
            if next == completion {
                self.complete();
            } else if next == timeout {
                self.time_out();
            } else if next == arrival.0 {
                self.arrive(arrival.1);
            } else {
                self.next_poll += POLL;
                self.serve();
                self.forget();
            }
        }
    }

    /// What a single node measures in the next `dt` seconds.
    pub fn window(&mut self, rate: f64, dt: f64) -> MetricsSummary {
        self.clients[0].counts = Counts::default();
        self.clients[0].histograms.reset();
        self.set_rate(0, rate);
        self.run_to(self.now as f64 / SECOND + dt);
        let c = &self.clients[0];
        MetricsSummary {
            in_flight: Some(c.in_flight as u64),
            ..summarize(&c.counts, &c.histograms, Duration::from_secs_f64(dt))
        }
    }
}
