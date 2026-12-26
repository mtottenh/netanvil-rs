//! A target that exists only in the test, behind [`RequestExecutor`].
//!
//! It is a model of a server: it serves a number of requests at a time, each
//! for a time that the test chooses, lets some wait for their turn, and refuses
//! the others at once. Its client gives up after a timeout. All of that happens
//! on the clock of the engine (`netanvil_clock`), so on a simulated clock a
//! test knows what becomes of every request, to the nanosecond, and takes no
//! time. The model has no randomness of its own and no state outside a
//! [`Target`]: the same requests at the same instants give the same answers.
//!
//! A [`Target`] is one server for the executors of all workers, as a server is
//! one for all its clients. It needs no tasks of its own: when a request
//! arrives, it is certain when its response will be complete, and the executor
//! sleeps until then.
//!
//! ```
//! use std::time::Duration;
//!
//! use netanvil_clock::sim;
//! use netanvil_test_servers::model::{Service, Target, TargetConfig};
//! use netanvil_types::{HttpRequestSpec, RequestContext, RequestExecutor};
//!
//! sim::run(async {
//!     // One request at a time, 20 ms each.
//!     let target = Target::new(TargetConfig {
//!         places: 1,
//!         service: Service::Fixed(Duration::from_millis(20)),
//!         ..Default::default()
//!     });
//!     let executor = target.executor::<HttpRequestSpec>();
//!     let now = netanvil_clock::now();
//!     let context = RequestContext {
//!         request_id: 0,
//!         intended_time: now,
//!         sent_time: now,
//!         actual_time: now,
//!         dispatch_time: now,
//!         core_id: 0,
//!         is_sampled: false,
//!         session_id: None,
//!     };
//!
//!     let result = executor.execute(&HttpRequestSpec::default(), &context).await;
//!
//!     assert_eq!(result.status, Some(200));
//!     assert_eq!(result.timing.total, Duration::from_millis(20));
//!     assert_eq!(sim::elapsed(), Duration::from_millis(20));
//!     assert_eq!(target.served(), 1);
//! });
//! ```
//!
//! The engine takes a factory of executors, which [`Target::executors`] is:
//! `GenericTestBuilder::new(config, target.executors(), generators, transformers)`.

// The model runs on the threads of the engine, which a test may have put on a
// simulated clock. clippy.toml lists the calls that would ask the real one.
#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::future::pending;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use netanvil_types::{
    ExecutionError, ExecutionResult, NoopPacketSource, ProtocolSpec, RequestContext,
    RequestExecutor, TimingBreakdown,
};

/// Status of the answer to a request that the target has no room for.
pub const REFUSED: u16 = 503;

/// Size of every answer in bytes, also of a refusal.
pub const ANSWER_BYTES: u64 = 256;

/// How long the target works on a request that has a place.
///
/// The times are handed out in the order in which requests arrive, whichever
/// worker sends them. A request that is refused takes none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Service {
    /// Always this long.
    Fixed(Duration),
    /// These times in turn, and from the first one again after the last.
    Cycle(Vec<Duration>),
    /// Spread evenly from `min` to just below `max`. The times follow from
    /// the seed alone, so a target with the same seed hands out the same ones.
    Uniform {
        /// The shortest time.
        min: Duration,
        /// Longer than every time.
        max: Duration,
        /// Where the sequence of times starts.
        seed: u64,
    },
}

/// What a [`Target`] is like. The default is one that keeps nobody waiting: it
/// has a place for every request, and answers each with 200 after a
/// millisecond.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetConfig {
    /// How many requests are served at the same time. With 0, the target takes
    /// requests and never answers them, as one that hangs does.
    pub places: usize,
    /// How many requests may wait for a place, in the order of their arrival.
    /// One more is refused at once, with the status [`REFUSED`].
    pub backlog: usize,
    /// How long a request is served, from the moment at which it has a place.
    pub service: Service,
    /// The status of every answer that is not a refusal.
    pub status: u16,
    /// How long the client waits for the answer to a request. `None`: for as
    /// long as it takes. The target does not notice that a client has given
    /// up: the request keeps its place, or its turn to get one.
    pub timeout: Option<Duration>,
}

impl Default for TargetConfig {
    fn default() -> Self {
        Self {
            places: usize::MAX,
            backlog: usize::MAX,
            service: Service::Fixed(Duration::from_millis(1)),
            status: 200,
            timeout: None,
        }
    }
}

/// What a [`Target`] has counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TargetStats {
    /// Requests that got a place, at once or after waiting. They count from
    /// their arrival on, because it is certain then that they are served.
    pub served: u64,
    /// Requests that found the backlog full.
    pub refused: u64,
    /// The most requests that waited for a place at the same time.
    pub most_waiting: usize,
}

/// One request as the target saw it. Times are counted from the creation of
/// the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arrival {
    /// The number that the engine gave the request.
    pub request_id: u64,
    /// The worker that sent it.
    pub core_id: usize,
    /// When it arrived.
    pub arrived: Duration,
    /// What the target did with it.
    pub fate: Fate,
}

/// What a [`Target`] did with a request. Whether the client waited for it is
/// not the target's to know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// It had a place from `started` on, and its answer was complete at `done`.
    Served {
        /// When it got its place: its arrival, unless it had to wait.
        started: Duration,
        /// When the answer was complete.
        done: Duration,
    },
    /// The backlog was full, so it was answered at once with [`REFUSED`].
    Refused,
    /// It waits for a place of a target that has none.
    Unserved,
}

/// A model of a server. Cloning it gives another handle to the same one.
#[derive(Clone)]
pub struct Target(Arc<Mutex<State>>);

struct State {
    config: TargetConfig,
    created: Instant,
    /// When each place that was ever taken is free for the next request. A
    /// place is taken for the first time only when no other one is free, so
    /// there are never more of these than requests at a time.
    free_at: BinaryHeap<Reverse<Instant>>,
    /// When each waiting request gets its place, in that order.
    waiting: VecDeque<Instant>,
    /// Requests that wait for a place that never comes.
    unserved: usize,
    /// The state of the generator behind [`Service::Uniform`].
    random: u64,
    stats: TargetStats,
    log: Vec<Arrival>,
}

impl Target {
    /// A target on the clock of this thread, with nothing to do yet.
    ///
    /// # Panics
    ///
    /// If the service times are a cycle of none, or spread over less than
    /// nothing.
    pub fn new(config: TargetConfig) -> Self {
        let random = match &config.service {
            Service::Fixed(_) => 0,
            Service::Cycle(times) => {
                assert!(!times.is_empty(), "a cycle of service times needs one");
                0
            }
            Service::Uniform { min, max, seed } => {
                assert!(min <= max, "service times from {min:?} to {max:?}");
                *seed
            }
        };
        Self(Arc::new(Mutex::new(State {
            config,
            created: netanvil_clock::now(),
            free_at: BinaryHeap::new(),
            waiting: VecDeque::new(),
            unserved: 0,
            random,
            stats: TargetStats::default(),
            log: Vec::new(),
        })))
    }

    /// An executor that sends its requests to this target.
    pub fn executor<S>(&self) -> ModelExecutor<S> {
        ModelExecutor {
            target: self.clone(),
            spec: PhantomData,
        }
    }

    /// What `GenericTestBuilder::new` takes as its executors: called once for
    /// every worker, with something that a model has no use for.
    pub fn executors<S, A>(&self) -> impl Fn(A) -> ModelExecutor<S> + Send + Sync + 'static {
        let target = self.clone();
        move |_| target.executor()
    }

    /// How many requests got a place so far, see [`TargetStats::served`].
    pub fn served(&self) -> u64 {
        self.stats().served
    }

    /// What the target has counted so far.
    pub fn stats(&self) -> TargetStats {
        self.state().stats
    }

    /// Every request so far, in the order of arrival.
    pub fn log(&self) -> Vec<Arrival> {
        self.state().log.clone()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().expect("no request panics in the model")
    }
}

/// What a request has to wait for.
enum Answer {
    /// Its response is complete at this instant.
    At(Instant),
    Refused,
    Never,
}

impl State {
    /// A request arrives. The clock is read here, so that arrivals are in the
    /// order of their instants also when threads of the system send them.
    fn arrive(&mut self, context: &RequestContext) -> (Instant, Answer) {
        let now = netanvil_clock::now();
        while self.waiting.front().is_some_and(|start| *start <= now) {
            self.waiting.pop_front();
        }
        let (answer, fate) = match self.place(now) {
            Some(Place::From(started)) => {
                let done = started + self.service_time();
                self.free_at.push(Reverse(done));
                self.stats.served += 1;
                let fate = Fate::Served {
                    started: self.since_creation(started),
                    done: self.since_creation(done),
                };
                (Answer::At(done), fate)
            }
            Some(Place::Never) => (Answer::Never, Fate::Unserved),
            None => {
                self.stats.refused += 1;
                (Answer::Refused, Fate::Refused)
            }
        };
        let waiting = self.waiting.len() + self.unserved;
        self.stats.most_waiting = self.stats.most_waiting.max(waiting);
        self.log.push(Arrival {
            request_id: context.request_id,
            core_id: context.core_id,
            arrived: self.since_creation(now),
            fate,
        });
        (now, answer)
    }

    /// The place of a request that arrives now, or nothing if it is refused.
    /// Each request takes the place that is free first, so they are served in
    /// the order of their arrival.
    fn place(&mut self, now: Instant) -> Option<Place> {
        let free = self.free_at.peek().map(|Reverse(free)| *free);
        if free.is_some_and(|free| free <= now) {
            self.free_at.pop();
            return Some(Place::From(now));
        }
        if self.free_at.len() < self.config.places {
            return Some(Place::From(now));
        }
        if self.waiting.len() + self.unserved >= self.config.backlog {
            return None;
        }
        match free {
            Some(free) => {
                self.free_at.pop();
                self.waiting.push_back(free);
                Some(Place::From(free))
            }
            None => {
                self.unserved += 1;
                Some(Place::Never)
            }
        }
    }

    /// The time for the next request that is served.
    fn service_time(&mut self) -> Duration {
        match &self.config.service {
            Service::Fixed(time) => *time,
            // As many were served before this one.
            Service::Cycle(times) => times[self.stats.served as usize % times.len()],
            Service::Uniform { min, max, .. } => {
                // SplitMix64. Only integers are involved, so that the times are
                // the same on every machine.
                self.random = self.random.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = self.random;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                let span = (*max - *min).as_nanos();
                let part = (span * u128::from(z)) >> 64;
                *min + Duration::from_nanos(part as u64)
            }
        }
    }

    fn since_creation(&self, instant: Instant) -> Duration {
        instant.saturating_duration_since(self.created)
    }
}

/// Where a request is served.
enum Place {
    /// At a place that is free from this instant on.
    From(Instant),
    /// At none, because there is none.
    Never,
}

/// Sends the requests of one worker to a [`Target`], whatever they are: the
/// model does not look at them.
pub struct ModelExecutor<S> {
    target: Target,
    /// It executes requests of this kind, and owns none.
    spec: PhantomData<fn(&S)>,
}

impl<S: ProtocolSpec> RequestExecutor for ModelExecutor<S> {
    type Spec = S;
    type PacketSource = NoopPacketSource;

    async fn execute(&self, _spec: &S, context: &RequestContext) -> ExecutionResult {
        // A worker that has computed for a while is ahead of the clock of a
        // simulation. Its request must not arrive before those of the others.
        netanvil_clock::catch_up().await;
        let (arrived, answer, status, timeout) = {
            let mut state = self.target.state();
            let (arrived, answer) = state.arrive(context);
            (arrived, answer, state.config.status, state.config.timeout)
        };
        let deadline = timeout.and_then(|timeout| arrived.checked_add(timeout));
        // An answer that is complete at the deadline has come in time.
        let in_time = |done: Instant| deadline.is_none_or(|deadline| done <= deadline);
        let (end, status) = match (answer, deadline) {
            (Answer::Refused, _) => (arrived, Some(REFUSED)),
            (Answer::At(done), _) if in_time(done) => (done, Some(status)),
            (_, Some(deadline)) => (deadline, None),
            (_, None) => pending().await,
        };
        netanvil_clock::sleep_until(end).await;
        ExecutionResult {
            request_id: context.request_id,
            intended_time: context.intended_time,
            sent_time: context.sent_time,
            actual_time: context.actual_time,
            dispatch_time: context.dispatch_time,
            timing: TimingBreakdown {
                // As the worker sees it, which may be later than the answer
                // was there: a real client measures no differently.
                total: netanvil_clock::since(context.dispatch_time),
                ..Default::default()
            },
            status,
            bytes_sent: 0,
            bytes_received: status.map_or(0, |_| ANSWER_BYTES),
            response_size: status.map_or(0, |_| ANSWER_BYTES),
            error: status.is_none().then_some(ExecutionError::Timeout),
            response_headers: None,
            response_body: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use compio::runtime::{spawn, JoinHandle, Runtime};
    use netanvil_clock::sim::{self, Sim};
    use netanvil_clock::{blocking, thread};
    use netanvil_types::{DnsQueryType, DnsRequestSpec, HttpRequestSpec};

    use super::*;

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn context(request_id: u64, core_id: usize) -> RequestContext {
        let now = netanvil_clock::now();
        RequestContext {
            request_id,
            intended_time: now,
            sent_time: now,
            actual_time: now,
            dispatch_time: now,
            core_id,
            is_sampled: false,
            session_id: None,
        }
    }

    /// The status that came back, or none after a timeout, and how long the
    /// client waited for it.
    type Outcome = (Option<u16>, Duration);

    /// Send a request to `target` when `after` has passed. The task ends with
    /// the request.
    fn send(target: &Target, request_id: u64, after: Duration) -> JoinHandle<Outcome> {
        let executor = target.executor::<HttpRequestSpec>();
        spawn(async move {
            netanvil_clock::sleep(after).await;
            let context = context(request_id, 0);
            let result = executor
                .execute(&HttpRequestSpec::default(), &context)
                .await;
            // Who got an answer got all of it, and who got none has an error.
            let bytes = result.status.map_or(0, |_| ANSWER_BYTES);
            assert_eq!(result.bytes_received, bytes);
            let timed_out = matches!(result.error, Some(ExecutionError::Timeout));
            assert_eq!(timed_out, result.status.is_none(), "{:?}", result.error);
            // The time of the result is the time that passed.
            assert_eq!(
                context.dispatch_time + result.timing.total,
                netanvil_clock::now()
            );
            (result.status, result.timing.total)
        })
    }

    /// Send a request for each entry, in this order, after that time.
    async fn outcomes(target: &Target, after: &[Duration]) -> Vec<Outcome> {
        let requests: Vec<_> = (0..)
            .zip(after)
            .map(|(id, after)| send(target, id, *after))
            .collect();
        let mut outcomes = Vec::new();
        for request in requests {
            outcomes.push(request.await.unwrap());
        }
        outcomes
    }

    fn served(request_id: u64, [arrived, started, done]: [u64; 3]) -> Arrival {
        Arrival {
            request_id,
            core_id: 0,
            arrived: ms(arrived),
            fate: Fate::Served {
                started: ms(started),
                done: ms(done),
            },
        }
    }

    #[test]
    fn requests_are_served_in_the_order_of_their_arrival() {
        sim::run(async {
            let target = Target::new(TargetConfig {
                places: 1,
                service: Service::Cycle(vec![ms(30), ms(10), ms(20)]),
                ..Default::default()
            });
            // The second one is short, and still done before the third.
            let got = outcomes(&target, &[ms(0), ms(1), ms(2)]).await;
            assert_eq!(
                got,
                [
                    (Some(200), ms(30)),
                    (Some(200), ms(39)),
                    (Some(200), ms(58))
                ]
            );
            assert_eq!(sim::elapsed(), ms(60));

            // The cycle of times begins again, with a target that is idle.
            assert_eq!(send(&target, 3, ms(40)).await.unwrap(), (Some(200), ms(30)));
            assert_eq!(
                target.log(),
                [
                    served(0, [0, 0, 30]),
                    served(1, [1, 30, 40]),
                    served(2, [2, 40, 60]),
                    served(3, [100, 100, 130]),
                ]
            );
            let stats = TargetStats {
                served: 4,
                refused: 0,
                most_waiting: 2,
            };
            assert_eq!(target.stats(), stats);
            assert_eq!(target.served(), 4);
        });
    }

    #[test]
    fn requests_wait_when_all_places_are_taken() {
        sim::run(async {
            let target = Target::new(TargetConfig {
                places: 2,
                service: Service::Fixed(ms(10)),
                ..Default::default()
            });
            // Two at a time: the wait is part of what the client measures.
            let got = outcomes(&target, &[ms(0); 5]).await;
            let waited = [10, 10, 20, 20, 30].map(|time| (Some(200), ms(time)));
            assert_eq!(got, waited);
            assert_eq!(target.stats().most_waiting, 3);

            // At 35 ms both places are free again, and nobody waits.
            let got = outcomes(&target, &[ms(5); 2]).await;
            assert_eq!(got, [(Some(200), ms(10)); 2]);
            assert_eq!(target.log()[4], served(4, [0, 20, 30]));
            assert_eq!(
                target.log()[5..],
                [served(0, [35, 35, 45]), served(1, [35, 35, 45])]
            );
            assert_eq!(target.stats().most_waiting, 3);
            assert_eq!(target.served(), 7);
        });
    }

    #[test]
    fn a_place_is_taken_at_the_instant_at_which_it_is_free() {
        sim::run(async {
            let target = Target::new(TargetConfig {
                places: 1,
                backlog: 0,
                service: Service::Fixed(ms(10)),
                ..Default::default()
            });
            // Nobody may wait, and nobody has to: each comes as the one before
            // it goes.
            let got = outcomes(&target, &[ms(0), ms(10), ms(20)]).await;
            assert_eq!(got, [(Some(200), ms(10)); 3]);
            assert_eq!(target.stats().most_waiting, 0);
        });
    }

    #[test]
    fn a_request_is_refused_when_the_backlog_is_full() {
        sim::run(async {
            let target = Target::new(TargetConfig {
                places: 1,
                backlog: 2,
                service: Service::Fixed(ms(10)),
                ..Default::default()
            });
            // One is served, two wait, and the others are told at once.
            let got = outcomes(&target, &[ms(0); 5]).await;
            let expected = [
                (Some(200), ms(10)),
                (Some(200), ms(20)),
                (Some(200), ms(30)),
                (Some(REFUSED), ms(0)),
                (Some(REFUSED), ms(0)),
            ];
            assert_eq!(got, expected);
            assert_eq!(sim::elapsed(), ms(30));
            let refused = Arrival {
                request_id: 4,
                core_id: 0,
                arrived: ms(0),
                fate: Fate::Refused,
            };
            assert_eq!(target.log()[4], refused);
            let stats = TargetStats {
                served: 3,
                refused: 2,
                most_waiting: 2,
            };
            assert_eq!(target.stats(), stats);
        });
    }

    #[test]
    fn the_backlog_has_room_again_when_a_request_has_got_its_place() {
        sim::run(async {
            let target = Target::new(TargetConfig {
                places: 1,
                backlog: 1,
                service: Service::Fixed(ms(10)),
                ..Default::default()
            });
            // At 10 ms the second one gets the place, and the third one may
            // wait in its stead. There is no room for a fourth.
            let got = outcomes(&target, &[ms(0), ms(0), ms(10), ms(10)]).await;
            let expected = [
                (Some(200), ms(10)),
                (Some(200), ms(20)),
                (Some(200), ms(20)),
                (Some(REFUSED), ms(0)),
            ];
            assert_eq!(got, expected);
            assert_eq!(target.log()[2], served(2, [10, 20, 30]));
            // A refusal takes no service time of the cycle, and no place.
            assert_eq!(target.served(), 3);
        });
    }

    #[test]
    fn the_client_gives_up_after_its_timeout() {
        sim::run(async {
            let target = Target::new(TargetConfig {
                places: 1,
                service: Service::Fixed(ms(50)),
                timeout: Some(ms(100)),
                ..Default::default()
            });
            // The answer to the second one is complete at its deadline, which
            // is in time. The third one would have had to wait 150 ms.
            let got = outcomes(&target, &[ms(0); 3]).await;
            assert_eq!(
                got,
                [(Some(200), ms(50)), (Some(200), ms(100)), (None, ms(100))]
            );
            assert_eq!(sim::elapsed(), ms(100));

            // The target has not noticed, and serves the request that nobody
            // waits for: the next one gets the place 50 ms later.
            assert_eq!(send(&target, 3, ms(0)).await.unwrap(), (Some(200), ms(100)));
            assert_eq!(
                target.log()[2..],
                [served(2, [0, 100, 150]), served(3, [100, 150, 200])]
            );
            assert_eq!(target.served(), 4);
        });
    }

    #[test]
    fn a_target_without_places_answers_nobody() {
        sim::run(async {
            let hanging = |timeout| {
                Target::new(TargetConfig {
                    places: 0,
                    backlog: 2,
                    timeout,
                    ..Default::default()
                })
            };
            // It takes what its backlog holds, and the client waits in vain.
            let target = hanging(Some(ms(30)));
            let got = outcomes(&target, &[ms(0), ms(10), ms(20), ms(20)]).await;
            let expected = [
                (None, ms(30)),
                (None, ms(30)),
                (Some(REFUSED), ms(0)),
                (Some(REFUSED), ms(0)),
            ];
            assert_eq!(got, expected);
            assert_eq!(sim::elapsed(), ms(40));
            let fates: Vec<_> = target.log().iter().map(|request| request.fate).collect();
            let expected = [Fate::Unserved, Fate::Unserved, Fate::Refused, Fate::Refused];
            assert_eq!(fates, expected);
            let stats = TargetStats {
                served: 0,
                refused: 2,
                most_waiting: 2,
            };
            assert_eq!(target.stats(), stats);

            // A client without a timeout waits until somebody ends its request.
            let target = hanging(None);
            let request = send(&target, 0, ms(0));
            let waited = netanvil_clock::timeout(Duration::from_secs(600), request).await;
            assert!(waited.is_err(), "{waited:?}");
            assert_eq!(target.log()[0].fate, Fate::Unserved);
        });
    }

    #[test]
    fn the_default_target_keeps_nobody_waiting() {
        sim::run(async {
            let target = Target::new(TargetConfig::default());
            let got = outcomes(&target, &[ms(0); 100]).await;
            assert_eq!(got, [(Some(200), ms(1)); 100]);
            let stats = TargetStats {
                served: 100,
                refused: 0,
                most_waiting: 0,
            };
            assert_eq!(target.stats(), stats);
        });
    }

    #[test]
    fn every_answer_has_the_status_of_the_target() {
        sim::run(async {
            let target = Target::new(TargetConfig {
                status: 404,
                ..Default::default()
            });
            assert_eq!(
                outcomes(&target, &[ms(0); 2]).await,
                [(Some(404), ms(1)); 2]
            );
        });
    }

    #[test]
    fn seeded_service_times_repeat() {
        let times = |seed| {
            sim::run(async move {
                let target = Target::new(TargetConfig {
                    service: Service::Uniform {
                        min: ms(10),
                        max: ms(30),
                        seed,
                    },
                    ..Default::default()
                });
                let got = outcomes(&target, &[ms(0); 5]).await;
                got.into_iter()
                    .map(|(status, time)| {
                        assert_eq!(status, Some(200));
                        time.as_nanos()
                    })
                    .collect::<Vec<_>>()
            })
        };
        // Of the first numbers of SplitMix64 for the seed 0, which begin with
        // 0xe220a8397b1dcdaf, each as a part of the 20 ms between the bounds.
        let expected = [27_666_216, 18_630_559, 10_528_675, 29_417_639, 12_126_933];
        assert_eq!(times(0), expected);
        assert_eq!(times(0), expected);
        let other = [21_331_231, 24_915_635, 29_420_055, 18_887_184, 18_885_294];
        assert_eq!(times(1), other);
    }

    /// With the engine, each worker has an executor of its own, and there is one
    /// target. The requests can be of any protocol.
    #[test]
    fn the_executors_of_all_workers_send_to_the_same_target() {
        fn factory_of_the_engine<F>(factory: F) -> F
        where
            F: Fn(Option<()>) -> ModelExecutor<DnsRequestSpec> + Send + Sync + 'static,
        {
            factory
        }
        sim::run(async {
            let target = Target::new(TargetConfig {
                places: 1,
                service: Service::Fixed(ms(10)),
                ..Default::default()
            });
            let executors = factory_of_the_engine(target.executors());
            let spec = DnsRequestSpec {
                server: "127.0.0.1:53".parse().unwrap(),
                query_name: "model.test".into(),
                query_type: DnsQueryType::A,
                recursion: false,
                dnssec: false,
                txid: 0,
            };
            for core_id in 0..2 {
                let executor = executors(None);
                let context = context(7, core_id);
                let result = executor.execute(&spec, &context).await;
                assert_eq!(result.status, Some(200));
                assert_eq!(result.request_id, 7);
            }
            let cores: Vec<_> = target.log().iter().map(|r| r.core_id).collect();
            assert_eq!(cores, [0, 1]);
            assert_eq!(target.served(), 2);
        });
    }

    /// Otherwise a worker that was busy for 10 ms would have its request at
    /// the target before one that another worker sent after 5 ms.
    #[test]
    fn a_worker_that_is_ahead_of_the_clock_arrives_when_the_clock_is_there() {
        let sim = Sim::start();
        let target = Target::new(TargetConfig {
            places: 1,
            service: Service::Fixed(ms(20)),
            ..Default::default()
        });
        let worker = |core_id: usize, waits: Duration, computes: Duration| {
            let executor = target.executor::<HttpRequestSpec>();
            thread::spawn_event_loop(
                format!("worker {core_id}"),
                Runtime::new,
                move || async move {
                    netanvil_clock::sleep(waits).await;
                    blocking::sleep(computes);
                    let context = context(core_id as u64, core_id);
                    let result = executor
                        .execute(&HttpRequestSpec::default(), &context)
                        .await;
                    result.timing.total
                },
                move |ended| assert!(ended.unwrap().unwrap() >= ms(20)),
            )
            .unwrap()
        };
        let busy = worker(0, ms(0), ms(10));
        let other = worker(1, ms(5), ms(0));
        busy.join().unwrap();
        other.join().unwrap();

        let log = target.log();
        assert_eq!(
            log[0],
            Arrival {
                core_id: 1,
                ..served(1, [5, 5, 25])
            }
        );
        assert_eq!(log[1], served(0, [10, 25, 45]));
        assert_eq!(sim.elapsed(), ms(45));
    }

    /// On a real clock there are no exact times, only this order.
    #[compio::test]
    async fn the_model_also_answers_by_the_real_clock() {
        let target = Target::new(TargetConfig {
            places: 1,
            service: Service::Fixed(ms(2)),
            ..Default::default()
        });
        let executor = target.executor::<HttpRequestSpec>();
        let context = context(0, 0);
        let result = executor
            .execute(&HttpRequestSpec::default(), &context)
            .await;
        assert_eq!(result.status, Some(200));
        assert!(result.timing.total >= ms(2), "{:?}", result.timing.total);
        let [request] = target.log()[..] else {
            panic!("one request")
        };
        let Fate::Served { started, done } = request.fate else {
            panic!("{request:?}")
        };
        assert_eq!(started, request.arrived);
        assert_eq!(done, started + ms(2));
    }
}
