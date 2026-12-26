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
    /// Requests that have one of the connections.
    connected: usize,
    /// Requests that wait for a connection.
    queued: VecDeque<u64>,
    replies: Replies,
    last_arrival: Time,
    next_arrival: Option<Time>,
}

/// What a client knows about replies, roughly as `netanvil-net` does. It needs that
/// if requests have to wait for a connection.
#[derive(Default)]
struct Replies {
    /// One request at a time is timed: how long it took, and when it ended.
    probes: VecDeque<(Time, Time)>,
    probe: Option<u64>,
    /// The slowest reply in this timeout, by its number, and in the one before.
    slowest: (Time, [Time; 2]),
    /// Whether a request got none since one with nearly all of its time was sent.
    missed: bool,
}

impl Replies {
    fn answered(&mut self, id: u64, took: Time, now: Time, timeout: Time) {
        if self.probe == Some(id) {
            self.probe = None;
            self.probes.push_front((took, now));
            self.probes.truncate(15);
        }
        self.start_period(now, timeout);
        self.slowest.1[0] = self.slowest.1[0].max(took);
    }

    fn start_period(&mut self, now: Time, timeout: Time) {
        let period = now / timeout;
        let [this, last] = self.slowest.1;
        match period - self.slowest.0 {
            0 => {}
            1 => self.slowest.1 = [0, this.max(last / 2)],
            _ => self.slowest.1 = [0, 0],
        }
        self.slowest.0 = period;
    }

    /// How much of the timeout a request has to have left to be sent.
    fn time_to_reply(&self, now: Time, timeout: Time) -> Time {
        let recent = self
            .probes
            .iter()
            .filter(|p| now - p.1 < 10 * SECOND as Time);
        let mut times: Vec<_> = recent.map(|p| p.0.min(timeout)).collect();
        times.sort_unstable();
        match times.len() {
            0..3 => 0,
            n => {
                let usual = times[(n - 1) / 2];
                usual + (usual / 4).min((timeout - usual) / 2)
            }
        }
    }
}

struct Request {
    arrival: Time,
    client: usize,
    /// Still waited for by the client.
    open: bool,
    /// Never answered.
    lost: bool,
    /// When it was sent, if it got a connection.
    sent: Option<Time>,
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
    /// Connections of each client. A request without one waits for it, and gives up
    /// if it gets one so late that the reply would be too late.
    pub connections: usize,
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
            connections: usize::MAX,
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
            c.queued.push_back(self.first + self.requests.len() as u64);
            self.requests.push_back(Request {
                arrival: self.now,
                client,
                open: true,
                lost,
                sent: None,
            });
            self.send(client);
        }
    }

    /// Send requests on the connections that are free.
    fn send(&mut self, client: usize) {
        let (now, timeout) = (self.now, (self.timeout_s * SECOND) as Time);
        while self.clients[client].connected < self.connections {
            let c = &mut self.clients[client];
            let Some(&oldest) = c.queued.front() else {
                break;
            };
            let waited_long = now - self.request(oldest).arrival > timeout / 8;
            let c = &mut self.clients[client];
            // A request with nearly all of its time finds out if replies take longer.
            let newest = c.replies.missed && waited_long && self.noise.uniform() < 0.25;
            let id = match newest {
                true => c.queued.pop_back(),
                false => c.queued.pop_front(),
            };
            let id = id.expect("one is waiting");
            c.replies.missed &= !newest;
            let needed = c.replies.time_to_reply(now, timeout);
            let request = self.request(id);
            let waited = now - request.arrival;
            if waited > 0 && waited + needed > timeout {
                request.open = false;
                let c = &mut self.clients[client];
                c.in_flight -= 1;
                c.counts.add_outcome(Outcome::GaveUp);
                continue;
            }
            request.sent = Some(now);
            if !request.lost {
                self.waiting.push_back(id);
            }
            let c = &mut self.clients[client];
            c.connected += 1;
            c.replies.probe.get_or_insert(id);
        }
        self.serve();
    }

    fn complete(&mut self) {
        let Some(Reverse((now, id))) = self.serving.pop() else {
            return;
        };
        let request = self.request(id);
        if request.open {
            request.open = false;
            let (client, taken) = (request.client, now - request.arrival);
            let served = now - request.sent.expect("only what was sent is served");
            let timeout = (self.timeout_s * SECOND) as Time;
            let c = &mut self.clients[client];
            c.in_flight -= 1;
            c.connected -= 1;
            c.replies.answered(id, served, now, timeout);
            c.counts.add_outcome(Outcome::Success);
            c.histograms.response_time.saturating_record(taken);
            c.histograms.service_time.saturating_record(served);
            self.send(client);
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
        let (id, now) = (self.timeout_from, self.now);
        let timeout = (self.timeout_s * SECOND) as Time;
        let request = self.request(id);
        request.open = false;
        let (client, arrival, sent) = (request.client, request.arrival, request.sent);
        let c = &mut self.clients[client];
        c.in_flight -= 1;
        c.replies.start_period(now, timeout);
        let [a, b] = c.replies.slowest.1;
        let outcome = match sent {
            // The oldest of those that wait.
            None => {
                c.queued.pop_front();
                Outcome::GaveUp
            }
            // Its wait may be to blame.
            Some(sent) if sent > arrival && now - sent < a.max(b) => Outcome::GaveUp,
            Some(_) => Outcome::TimedOut,
        };
        c.counts.add_outcome(outcome);
        if sent.is_some() {
            c.connected -= 1;
            c.replies.missed = true;
            if c.replies.probe == Some(id) {
                c.replies.probe = None;
            }
        }
        self.send(client);
    }

    /// Forget requests that nobody will ask for.
    fn forget(&mut self) {
        let served = self.serving.iter().map(|Reverse((_, id))| *id).min();
        let oldest = [served, self.waiting.iter().copied().min()];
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
