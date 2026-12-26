//! Limits for connections, in particular of clients that have not proven yet who
//! they are.

use std::collections::HashMap;
use std::future::{poll_fn, Future};
use std::hash::{BuildHasher, RandomState};
use std::net::IpAddr;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use tokio::sync::Notify;

use crate::{is_loopback, Service};

/// The usual ones are at [`Service`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub connections: usize,
    pub connections_per_client: usize,
    pub kept_per_holder: usize,
    pub unproven_connections: usize,
    pub unproven: Duration,
    /// For those who log in on their connection, instead of the one above.
    pub login: Duration,
    pub body: Duration,
    pub large_bodies: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: Service::MAX_CONNECTIONS,
            connections_per_client: Service::MAX_CONNECTIONS_PER_CLIENT,
            kept_per_holder: Service::KEPT_CONNECTIONS_PER_CERTIFICATE,
            unproven_connections: unproven_connections(descriptor_limit()),
            unproven: Service::PROOF_TIMEOUT,
            login: Service::LOGIN_TIMEOUT,
            body: Service::BODY_TIMEOUT,
            large_bodies: Service::LARGE_BODIES,
        }
    }
}

impl Limits {
    /// One address other than loopback cannot take the places of all others.
    fn unproven_per_client(&self) -> usize {
        (self.unproven_connections / 4).max(1)
    }
}

/// The more there are, the longer each one lasts while somebody opens new ones.
/// But the descriptors are also needed for the connections to the target.
fn unproven_connections(descriptors: u64) -> usize {
    (descriptors / 4).clamp(1, Service::MAX_UNPROVEN_CONNECTIONS as u64) as usize
}

fn descriptor_limit() -> u64 {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointer is to a valid, writable struct.
    match unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } {
        0 => limit.rlim_cur,
        _ => 1024,
    }
}

#[derive(Clone, Default)]
pub(crate) struct Connections(Arc<Mutex<Places>>);

#[derive(Default)]
struct Places {
    unproven: Vec<Open>,
    proven: Vec<Proven>,
    /// No number is used twice.
    next: u64,
    random: RandomState,
    turn: Turn,
}

struct Open {
    number: u64,
    client: IpAddr,
    close: Arc<Notify>,
    turn: Turn,
}

/// Whoever has locked it can go on. The next one is always who has waited longest.
type Turn = Arc<tokio::sync::Mutex<()>>;

/// An open connection of somebody who has proven who that is.
struct Proven {
    open: Open,
    holder: Holder,
}

/// Whose connection that is.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Holder {
    /// Of the user who has logged in, or the number of the certificate.
    pub id: String,
    /// Whether others have to make room for it.
    pub comes_first: bool,
}

impl Connections {
    /// If there are too many unproven connections already, a random one of them
    /// has to make room.
    ///
    /// Nobody can keep others out with connections that stay open, or by
    /// opening new ones slowly. But a client that needs the time `t` to prove
    /// who it is loses its place with a probability of `1 - exp(-r * t / n)` if
    /// others open `r` connections per second and there are `n` places. Whoever
    /// can open many thousands per second can still keep most clients out,
    /// until they stop. It is not the oldest connection that has to go, because
    /// then every client would be out after `n` new connections.
    pub fn admit(&self, ip: IpAddr, limits: &Limits) -> Slot {
        let client = network(ip);
        let mut places = self.0.lock().unwrap();
        let number = places.next;
        places.next += 1;
        let limit = limits.unproven_per_client();
        let Places {
            unproven,
            random,
            turn: turn_of_all,
            ..
        } = &mut *places;
        let own = unproven.iter().find(|open| open.client == client);
        let turn = own.map(|open| open.turn.clone()).unwrap_or_default();
        let has_too_many = !is_loopback(client) && count(unproven.iter(), client) >= limit;
        if has_too_many || unproven.len() >= limits.unproven_connections {
            // Whoever has too many only takes from its own.
            let may_go = |i: &usize| !has_too_many || unproven[*i].client == client;
            let may_go = (0..unproven.len()).filter(may_go).collect();
            if let Some(i) = one_of(may_go, random.hash_one(number)) {
                unproven.swap_remove(i).close.notify_one();
            }
        }
        let close = Arc::<Notify>::default();
        let turns = [turn.clone(), turn_of_all.clone()];
        unproven.push(Open {
            number,
            client,
            close: close.clone(),
            turn,
        });
        let connections = self.clone();
        Slot {
            place: Place {
                connections,
                number,
            },
            close,
            turns,
        }
    }
}

fn count<'a>(open: impl Iterator<Item = &'a Open>, client: IpAddr) -> usize {
    open.filter(|o| o.client == client).count()
}

fn one_of<T>(mut all: Vec<T>, random: u64) -> Option<T> {
    let number = all.len() as u64;
    (number > 0).then(|| all.swap_remove((random % number) as usize))
}

/// Which of these connections, given with their place in a list, could make room for one
/// of the `new` holder.
///
/// However many connections somebody opens with one certificate, whoever has another one
/// finds a place: nobody keeps more than `kept` of them against that. Up to as many,
/// somebody who comes first takes from those who do not.
fn who_makes_room(open: &[(usize, &Holder)], new: &Holder, kept: usize) -> Vec<usize> {
    let mut held = HashMap::new();
    for (_, holder) in open {
        *held.entry(*holder).or_insert(0) += 1;
    }
    let own = held.get(new).copied().unwrap_or(0);
    // The highest one counts, and among equals the holder with the most.
    let reason = |holder: &Holder| {
        let held = held[holder];
        let has_more = held > own + 1;
        let reason = match (new.comes_first, holder.comes_first) {
            _ if has_more && held > kept => 3,
            (true, false) if own < kept => 2,
            (new, other) if new == other && has_more => 1,
            _ => return None,
        };
        Some((reason, held))
    };
    let best = open.iter().filter_map(|(_, holder)| reason(holder)).max();
    let may_go = open
        .iter()
        .filter(|(_, holder)| best.is_some() && reason(holder) == best);
    may_go.map(|(i, _)| *i).collect()
}

/// Which of the connections of the same holder, given with their place in a list and their
/// client, could make room for a new one from this `client` if nobody else does: those
/// where it has the most of them, if that is at least two more than where the new one is,
/// so that no place goes back and forth. Then a copy of a certificate cannot keep its owner
/// out from elsewhere, and nobody takes places from itself where it is.
fn where_it_has_more(open: &[(usize, IpAddr)], client: IpAddr) -> Vec<usize> {
    let mut held = HashMap::new();
    for (_, at) in open {
        *held.entry(*at).or_insert(0) += 1;
    }
    let here = held.get(&client).copied().unwrap_or(0);
    let most = held.values().copied().max().unwrap_or(0);
    if most <= here + 1 {
        return Vec::new();
    }
    let may_go = open.iter().filter(|(_, at)| held[at] == most);
    may_go.map(|(i, _)| *i).collect()
}

/// Whoever has one IPv6 address usually has all in the same /64.
pub fn network(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(ip) if !ip.is_loopback() => {
            let network = u128::from(ip) & !u128::from(u64::MAX);
            IpAddr::V6(network.into())
        }
        ip => ip,
    }
}

/// Stands for an open connection.
#[derive(Clone)]
pub(crate) struct Place {
    connections: Connections,
    number: u64,
}

impl Place {
    /// The client has proven who it is, and that is somebody. Returns `false` if
    /// there is no place for it.
    pub fn prove(&self, holder: Holder, limits: &Limits) -> bool {
        let mut places = self.connections.0.lock().unwrap();
        let Places {
            unproven,
            proven,
            random,
            ..
        } = &mut *places;
        if proven.iter().any(|p| p.open.number == self.number) {
            return true;
        }
        let Some(i) = unproven.iter().position(|o| o.number == self.number) else {
            // It has just been closed.
            return false;
        };
        let client = unproven[i].client;
        let limit = limits.connections_per_client;
        let of_this_client = count(proven.iter().map(|p| &p.open), client);
        let has_too_many = !is_loopback(client) && of_this_client >= limit;
        if has_too_many || proven.len() >= limits.connections {
            // Others are not to blame for the limit of an address.
            let is_in_the_way = |p: &Proven| !has_too_many || p.open.client == client;
            let open = proven.iter().enumerate();
            let open: Vec<_> = open.filter(|(_, p)| is_in_the_way(p)).collect();
            let holders: Vec<_> = open.iter().map(|(i, p)| (*i, &p.holder)).collect();
            let mut may_go = who_makes_room(&holders, &holder, limits.kept_per_holder);
            if may_go.is_empty() {
                let own = open.iter().filter(|(_, p)| p.holder == holder);
                let own: Vec<_> = own.map(|(i, p)| (*i, p.open.client)).collect();
                may_go = where_it_has_more(&own, client);
            }
            let Some(i) = one_of(may_go, random.hash_one(self.number)) else {
                return false;
            };
            proven.swap_remove(i).open.close.notify_one();
        }
        let open = unproven.swap_remove(i);
        proven.push(Proven { open, holder });
        true
    }

    pub fn is_proven(&self) -> bool {
        let places = self.connections.0.lock().unwrap();
        places.proven.iter().any(|p| p.open.number == self.number)
    }
}

/// An open connection, until it is dropped.
pub(crate) struct Slot {
    pub place: Place,
    close: Arc<Notify>,
    /// First that among the connections of the same client, then that among all.
    turns: [Turn; 2],
}

impl Slot {
    /// Returns when the connection has to make room for another one.
    pub async fn lost(&self) {
        self.close.notified().await;
    }

    /// Do this in turns with all other connections, until the client has proven who it is:
    /// each time as much as can be done without waiting for anything.
    ///
    /// A handshake takes the thread that serves everybody up to a few milliseconds, and
    /// thousands can begin at the same moment. Whoever has proven who that is waits for one
    /// such step at most, and everybody else for one of each other client.
    pub async fn in_turns<F: Future>(&self, work: F) -> F::Output {
        let mut work = pin!(work);
        while !self.place.is_proven() {
            let [own, all] = &self.turns;
            let mut turns = Some((own.lock().await, all.lock().await));
            // The others come first who can go on now.
            tokio::task::yield_now().await;
            let ended = poll_fn(|cx| match turns.take() {
                Some(_turns) => work.as_mut().poll(cx).map(Some),
                // It is what the work waits for.
                None => Poll::Ready(None),
            });
            if let Some(output) = ended.await {
                return output;
            }
        }
        work.await
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut places = self.place.connections.0.lock().unwrap();
        let number = self.place.number;
        places.unproven.retain(|open| open.number != number);
        places.proven.retain(|proven| proven.open.number != number);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Somebody who comes first.
    fn operator(id: &str) -> Holder {
        Holder {
            id: id.into(),
            comes_first: true,
        }
    }

    fn metrics(id: &str) -> Holder {
        Holder {
            comes_first: false,
            ..operator(id)
        }
    }

    fn small() -> Limits {
        Limits {
            connections: 5,
            connections_per_client: 2,
            unproven_connections: 8,
            ..Default::default()
        }
    }

    fn is_open(slot: &Slot) -> bool {
        let places = slot.place.connections.0.lock().unwrap();
        let proven = places.proven.iter().map(|p| &p.open);
        let mut all = places.unproven.iter().chain(proven);
        all.any(|o| o.number == slot.place.number)
    }

    #[test]
    fn proven_connections_are_limited_per_client_and_in_total() {
        let limits = small();
        let connections = Connections::default();
        let admit = |ip: &str| {
            let slot = connections.admit(ip.parse().unwrap(), &limits);
            let accepted = slot.place.prove(operator("o"), &limits);
            accepted.then_some(slot)
        };
        let first = admit("192.0.2.1");
        let _second = admit("::ffff:192.0.2.1");
        assert!(first.is_some() && admit("192.0.2.1").is_none());
        drop(first);
        let _again = admit("192.0.2.1").unwrap();

        let _v6 = [admit("2001:db8::1").unwrap(), admit("2001:db8::2").unwrap()];
        assert!(admit("2001:db8::3").is_none());
        let _last = admit("2001:db8:0:1::1").unwrap();
        assert!(admit("2001:db8:0:1::2").is_none(), "more than five");
        drop(_v6);
        // Loopback is only limited in total.
        let _local: Vec<_> = (0..2).map(|_| admit("127.0.0.1").unwrap()).collect();
        assert!(admit("127.0.0.1").is_none());
        let places = connections.0.lock().unwrap();
        assert_eq!((places.proven.len(), places.unproven.len()), (5, 0));
    }

    #[test]
    fn unproven_connections_only_take_places_from_each_other() {
        let limits = small();
        let connections = Connections::default();
        let admit = |ip: &str| connections.admit(ip.parse().unwrap(), &limits);
        let trusted = admit("192.0.2.1");
        assert!(trusted.place.prove(metrics("m"), &limits));
        let others: Vec<_> = (2..8).map(|i| admit(&format!("192.0.2.{i}"))).collect();
        // One client gets two of the eight places.
        let own: Vec<_> = (0..50).map(|_| admit("192.0.2.9")).collect();
        assert!(others.iter().all(is_open));
        assert_eq!(own.iter().filter(|slot| is_open(slot)).count(), 2);
        assert!(is_open(&own[49]), "the new one is not the one that goes");

        let local: Vec<_> = (0..500).map(|_| admit("127.0.0.1")).collect();
        assert_eq!(local.iter().filter(|slot| is_open(slot)).count(), 8);
        assert!(!others.iter().any(is_open) && is_open(&trusted));
        // Whoever was closed cannot come back.
        assert!(!others[0].place.prove(operator("o"), &limits));
        assert!(local[499].place.prove(operator("o"), &limits));
    }

    /// With the oldest one, nobody would be left who has seen that many others.
    #[test]
    fn a_random_connection_makes_room() {
        let limits = Limits {
            unproven_connections: 100,
            ..Default::default()
        };
        let connections = Connections::default();
        let admit = || connections.admit("127.0.0.1".parse().unwrap(), &limits);
        let rounds = 2000;
        let survived = (0..rounds).filter(|_| {
            let honest = admit();
            let _others: Vec<_> = (0..150).map(|_| admit()).collect();
            is_open(&honest)
        });
        // Each round begins with no connection, so 51 have to make room: 60%.
        let survived = survived.count() as f64 / rounds as f64;
        assert!((0.53..0.67).contains(&survived), "{survived}");
    }

    #[test]
    fn others_make_room_for_whoever_comes_first() {
        let limits = small();
        let connections = Connections::default();
        let admit = |holder| {
            let slot = connections.admit("127.0.0.1".parse().unwrap(), &limits);
            let accepted = slot.place.prove(holder, &limits);
            (slot, accepted)
        };
        // Each has its own certificate.
        let each = |who: fn(&str) -> Holder| {
            let all = (0..5).map(|i| admit(who(&i.to_string())));
            all.collect::<Vec<_>>()
        };
        let look = each(metrics);
        assert!(!admit(metrics("another")).1);
        let control = each(operator);
        assert!(control
            .iter()
            .all(|(slot, accepted)| *accepted && is_open(slot)));
        assert!(!look.iter().any(|(slot, _)| is_open(slot)));
        assert!(!admit(operator("another")).1);
    }

    /// Of each case: whose connections there are, whose the new one is, and whose
    /// connections could make room for it.
    #[test]
    fn whoever_has_another_certificate_finds_a_place() {
        const KEPT: usize = 3;
        // Upper case comes first.
        let holder = |id: char| match id.is_uppercase() {
            true => operator(&id.to_string()),
            false => metrics(&id.to_string()),
        };
        for (open, new, expected) in [
            // One has them all, and then another one gets as many.
            ("AAAAA", 'B', "A"),
            ("AAAAA", 'A', ""),
            ("AAAAB", 'A', ""),
            ("AAAAB", 'B', "A"),
            ("AAABB", 'B', ""),
            ("AAABB", 'C', "A"),
            ("AABBC", 'D', "AB"),
            ("ABCDE", 'F', ""),
            // Somebody who does not come first only gets one from whoever has more than
            // it keeps.
            ("AAAAB", 'm', "A"),
            ("AAABB", 'm', ""),
            // Whoever comes first gets as many from those who do not.
            ("Ammno", 'B', "m"),
            ("Ammno", 'A', "m"),
            ("AAmmn", 'A', "m"),
            ("AAAmm", 'A', ""),
            ("AAAAm", 'A', ""),
            // If somebody has more than that, only these count.
            ("AAAAm", 'B', "A"),
            ("Ammmm", 'B', "m"),
            ("Ammmm", 'A', "m"),
            ("mmmmA", 'n', "m"),
            // Among themselves, they are equal.
            ("mmmmm", 'n', "m"),
            ("Ammno", 'p', "m"),
            ("Ammno", 'n', ""),
            ("Ammno", 'm', ""),
        ] {
            let all: Vec<_> = open.chars().map(holder).collect();
            let given: Vec<_> = all.iter().enumerate().collect();
            let chosen = who_makes_room(&given, &holder(new), KEPT);
            let expected = open.char_indices().filter(|(_, id)| expected.contains(*id));
            let expected: Vec<_> = expected.map(|(i, _)| i).collect();
            assert_eq!(chosen, expected, "{new} after {open}");
        }
    }

    /// Somebody with a copy of a certificate cannot keep its owner out, nor get more places
    /// from it than it has.
    #[test]
    fn a_certificate_takes_places_of_its_own_where_it_has_more() {
        let limits = small();
        // Which one goes is random.
        for _ in 0..50 {
            let connections = Connections::default();
            let admit = |ip: &str| {
                let slot = connections.admit(ip.parse().unwrap(), &limits);
                let accepted = slot.place.prove(operator("leader"), &limits);
                (slot, accepted)
            };
            let copies: Vec<_> = (0..5).map(|_| admit("127.0.0.1")).collect();
            assert!(copies.iter().all(|(_, accepted)| *accepted));
            let (leader, accepted) = admit("192.0.2.1");
            assert!(accepted);
            assert_eq!(copies.iter().filter(|(slot, _)| is_open(slot)).count(), 4);
            let (_, accepted) = admit("127.0.0.1");
            assert!(!accepted && is_open(&leader));
            let (second, accepted) = admit("192.0.2.1");
            assert!(accepted && is_open(&leader));
            assert_eq!(copies.iter().filter(|(slot, _)| is_open(slot)).count(), 3);
            // Two against three: nobody gets a place from the other one any more.
            for ip in ["192.0.2.1", "127.0.0.1"] {
                assert!(!admit(ip).1, "{ip}");
            }
            assert!(is_open(&leader) && is_open(&second));
        }
    }

    /// That rule is for the connections of the same certificate only.
    #[test]
    fn no_other_certificate_makes_room_where_it_has_more() {
        let limits = small();
        let connections = Connections::default();
        let admit = |ip: &str, holder| {
            let slot = connections.admit(ip.parse().unwrap(), &limits);
            let accepted = slot.place.prove(holder, &limits);
            (slot, accepted)
        };
        let each: Vec<_> = (0..5)
            .map(|i| admit("127.0.0.1", operator(&i.to_string())))
            .collect();
        assert!(each.iter().all(|(_, accepted)| *accepted));
        assert!(!admit("192.0.2.1", operator("another")).1);
        assert!(each.iter().all(|(slot, _)| is_open(slot)));
    }

    /// Others are not to blame for its limit.
    #[test]
    fn an_address_with_too_many_only_makes_room_for_itself() {
        let limits = small();
        // Which one goes is random.
        for _ in 0..50 {
            let connections = Connections::default();
            let admit = |ip: &str, holder| {
                let slot = connections.admit(ip.parse().unwrap(), &limits);
                assert!(slot.place.prove(holder, &limits), "{ip}");
                slot
            };
            let own = [(); 2].map(|()| admit("192.0.2.1", metrics("m")));
            let other = admit("192.0.2.2", metrics("m"));
            let operator = admit("192.0.2.1", operator("o"));
            assert!(is_open(&operator) && is_open(&other));
            assert_eq!(own.iter().filter(|slot| is_open(slot)).count(), 1);
        }
    }

    /// Each request asks for the place that the handshake has got already.
    #[test]
    fn a_connection_takes_one_place() {
        let limits = small();
        let connections = Connections::default();
        let admit = || connections.admit("127.0.0.1".parse().unwrap(), &limits);
        let slots: Vec<_> = (0..5).map(|_| admit()).collect();
        let proves = |slot: &Slot| slot.place.prove(operator("o"), &limits);
        for _ in 0..3 {
            assert!(slots.iter().all(proves));
        }
        assert!(!proves(&admit()));
        assert!(slots.iter().all(is_open));
    }

    /// However many connections somebody has, others wait for one step of these at most.
    #[tokio::test]
    async fn whoever_has_not_proven_who_that_is_takes_turns() {
        let limits = Limits::default();
        let connections = Connections::default();
        let steps = Arc::<Mutex<String>>::default();
        let begin = |name: char| {
            let ip = [192, 0, 2, name as u8].into();
            let slot = connections.admit(ip, &limits);
            if name == 'P' {
                assert!(slot.place.prove(operator("o"), &limits));
            }
            let steps = steps.clone();
            tokio::spawn(async move {
                let work = async {
                    for _ in 0..3 {
                        steps.lock().unwrap().push(name);
                        // The next step could be at once.
                        tokio::task::yield_now().await;
                    }
                };
                slot.in_turns(work).await
            })
        };
        // `m` has many connections, and only `P` has proven who that is.
        let others = "abcdefgh";
        let names = "m".repeat(20) + others + "P";
        let all: Vec<_> = names.chars().map(begin).collect();
        for one in all {
            one.await.unwrap();
        }
        let steps = steps.lock().unwrap();
        assert_eq!(steps.len(), 3 * names.len());
        let before_last = |name| steps.rsplit_once(name).unwrap().0;
        assert!(before_last('P').replace('P', "").len() <= 4, "{steps}");
        for other in others.chars() {
            let of_many = before_last(other).matches('m').count();
            assert!(of_many <= 4, "{other}: {steps}");
        }
    }

    #[test]
    fn most_descriptors_are_left_for_the_test() {
        for (descriptors, expected) in [(1024, 256), (1 << 20, 4096), (u64::MAX, 4096), (0, 1)] {
            assert_eq!(unproven_connections(descriptors), expected);
        }
    }
}
