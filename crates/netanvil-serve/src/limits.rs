//! Limits for connections, in particular of clients that have not proven yet who
//! they are.

use std::array::from_fn;
use std::cmp::Reverse;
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
    pub known_clients: usize,
    pub unproven_connections: usize,
    pub unproven: Duration,
    /// For those who log in on their connection, instead of the one above.
    pub login: Duration,
    pub body: Duration,
    pub large_bodies: usize,
    pub changes: usize,
    pub stuck: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: Service::MAX_CONNECTIONS,
            connections_per_client: Service::MAX_CONNECTIONS_PER_CLIENT,
            kept_per_holder: Service::KEPT_CONNECTIONS_PER_CERTIFICATE,
            known_clients: Service::KNOWN_CLIENTS,
            unproven_connections: unproven_connections(descriptor_limit()),
            unproven: Service::PROOF_TIMEOUT,
            login: Service::LOGIN_TIMEOUT,
            body: Service::BODY_TIMEOUT,
            large_bodies: Service::LARGE_BODIES,
            changes: Service::MAX_CHANGES,
            stuck: Service::STUCK,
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
    /// The last one is at the end.
    known: Vec<Known>,
    /// No number is used twice.
    next: u64,
    random: RandomState,
    /// The unproven connection whose turn it is.
    turn: Option<u64>,
    /// Where in [`Standing::TURNS`] the last turn was.
    last: usize,
    /// How many connections have had their first turn.
    begun: u64,
}

struct Open {
    number: u64,
    client: IpAddr,
    close: Arc<Notify>,
    /// Its turn has come.
    go_on: Arc<Notify>,
    standing: Standing,
}

/// What decides which unproven connection is next.
#[derive(Debug, Clone, Copy)]
struct Standing {
    /// Somebody has proven from the same address who that is.
    is_known: bool,
    stage: Stage,
    /// How many turns the unproven connections of the same client have had.
    turns: u64,
    /// Since when it waits for one, if it does: how many connections had begun before, and
    /// a random number.
    since: Option<(u64, u64)>,
}

/// How far a connection has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The handshake is over, and somebody logs in.
    Login,
    Handshake,
    /// It has had no turn yet.
    New,
}

impl Standing {
    /// Two for each stage.
    const KINDS: usize = 6;
    /// The order of the kinds, see [`whose_turn`]: three times those who have begun, and
    /// then those who have not.
    const TURNS: [usize; 14] = [0, 3, 1, 4, 0, 3, 1, 4, 0, 3, 1, 4, 2, 5];

    fn kind(&self) -> usize {
        3 * usize::from(!self.is_known) + self.stage as usize
    }
}

/// From where somebody has proven who that is.
#[derive(PartialEq)]
struct Known {
    client: IpAddr,
    /// See [`Holder::id`].
    holder: String,
}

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
    /// If there are too many unproven connections already, one of them has to make room, see
    /// [`who_has_to_go`].
    pub fn admit(&self, ip: IpAddr, limits: &Limits) -> Slot {
        let client = network(ip);
        let mut places = self.0.lock().unwrap();
        let number = places.next;
        places.next += 1;
        let limit = limits.unproven_per_client();
        let Places {
            unproven,
            known,
            random,
            ..
        } = &mut *places;
        // The client may have given up on those that have had no turn.
        let mut own = unproven.iter().filter(|open| open.client == client);
        let own = own.find(|open| open.standing.stage != Stage::New);
        let standing = Standing {
            is_known: known.iter().any(|known| known.client == client),
            stage: Stage::New,
            turns: own.map_or(0, |open| open.standing.turns),
            since: None,
        };
        let has_too_many = !is_loopback(client) && count(unproven.iter(), client) >= limit;
        if has_too_many || unproven.len() >= limits.unproven_connections {
            // Whoever has too many only takes from its own.
            let may_go = |open: &Open| !has_too_many || open.client == client;
            let all = unproven.iter().enumerate();
            let all = all.filter(|(_, open)| may_go(open));
            let all = all.map(|(i, open)| (open.standing.kind(), open.number, i));
            let two = [0, 1].map(|n| random.hash_one((number, n)));
            if let Some(i) = who_has_to_go(all, two) {
                unproven.swap_remove(i).close.notify_one();
            }
        }
        let [close, go_on] = [(); 2].map(|()| Arc::<Notify>::default());
        unproven.push(Open {
            number,
            client,
            close: close.clone(),
            go_on: go_on.clone(),
            standing,
        });
        let connections = self.clone();
        Slot {
            place: Place {
                connections,
                number,
            },
            close,
            go_on,
        }
    }
}

impl Places {
    /// Somebody has proven from there who that is. For each holder, the service remembers as
    /// many clients as it may have connections in any case, so nobody can make it forget
    /// all others.
    fn remember(&mut self, client: IpAddr, holder: &str, limits: &Limits) {
        let known = Known {
            client,
            holder: holder.into(),
        };
        self.known.retain(|k| *k != known);
        let is_own = |k: &Known| k.holder == known.holder;
        let own = self.known.iter().filter(|k| is_own(k)).count();
        let has_too_many = own >= limits.kept_per_holder;
        if has_too_many || self.known.len() >= limits.known_clients {
            let mut all = self.known.iter();
            let oldest = all.position(|k| !has_too_many || is_own(k));
            oldest.map(|i| self.known.remove(i));
        }
        self.known.push(known);
        for open in &mut self.unproven {
            open.standing.is_known |= open.client == client;
        }
    }

    /// Now it is the turn of somebody else, if anybody waits for it.
    fn next_turn(&mut self) {
        let all = self.unproven.iter().map(|open| &open.standing);
        let Some((next, at)) = whose_turn(all, self.last) else {
            self.turn = None;
            return;
        };
        let next = &mut self.unproven[next];
        next.go_on.notify_one();
        self.turn = Some(next.number);
        self.last = at;
        if next.standing.stage == Stage::New {
            next.standing.stage = Stage::Handshake;
            self.begun += 1;
        }
        next.standing.since = None;
        let client = next.client;
        for open in &mut self.unproven {
            open.standing.turns += u64::from(open.client == client);
        }
    }
}

/// Which of those who wait is next, and where in [`Standing::TURNS`] this turn is, after the
/// `last` one.
///
/// There are six kinds: whose address is known, because somebody has proven from there who
/// that is, and who comes from another one, and of both those who log in, who are in the
/// middle of a handshake, and who have not begun. They take turns, so none of them has to
/// wait for all of another one. A leader that has lost its connection is back after a few
/// steps like this, however many others there are.
///
/// Whoever has begun has three turns for each one of those who have not. A new client leads
/// to further steps, and be it only that it hangs up. With as many turns for both, these
/// would take all that there are for the second kind, and whoever has fallen behind there
/// would wait until nobody new comes any more. Like this, everybody waits for new clients
/// only once, unless each of them takes more than three further steps.
///
/// Among those of the same kind, the client is next that has had the fewest turns, and then
/// who has come last. When there are more than the service can do anything for, it is in
/// time for some of them like this. In the order in which they have come, all would have
/// given up before it is their turn.
///
/// Time only goes on here when a new connection has its first turn. Of those who wait since
/// the same time, a random one is next. Otherwise the order would count in which the runtime
/// looks at them, and with that when exactly their first messages have come.
fn whose_turn<'a>(all: impl Iterator<Item = &'a Standing>, last: usize) -> Option<(usize, usize)> {
    let after = |turns: usize| (last + 1 + turns) % Standing::TURNS.len();
    let turns_before: [usize; Standing::KINDS] = from_fn(|kind| {
        let mut turns = 0..Standing::TURNS.len();
        let first = turns.find(|turns| Standing::TURNS[after(*turns)] == kind);
        first.unwrap_or(Standing::TURNS.len())
    });
    let waiting = all
        .enumerate()
        .filter_map(|(i, one)| Some((i, one, one.since?)));
    let next = waiting
        .min_by_key(|(_, one, since)| (turns_before[one.kind()], one.turns, Reverse(*since)));
    next.map(|(i, one, _)| (i, after(turns_before[one.kind()])))
}

/// Which of these unproven connections makes room for a new one. They are given with their
/// kind, their number and their place in a list, and the last one is returned.
///
/// It is one of the kind that has the most of them. So whoever is in the middle of a handshake
/// or a login only has to go for others who have got as far, and nobody takes the places of
/// the other kinds with many connections that go no further.
///
/// Of two random ones, the older one has to go. If as many others get as far as would fill all
/// places of this kind `x` times until a client is at the next step, the client loses its own
/// with a probability of `tanh²(x)`: 1% if `x` is a tenth, and 58% if it is one. So nobody can
/// keep others out with connections that stay open, or by opening new ones slowly. Whoever can
/// open many thousands per second can still keep most clients out, until they stop. The oldest
/// one of all does not have to go, because then every client would be out that needs longer
/// than others need to fill all places once.
fn who_has_to_go(
    open: impl Iterator<Item = (usize, u64, usize)>,
    random: [u64; 2],
) -> Option<usize> {
    let mut kinds = [(); Standing::KINDS].map(|()| Vec::new());
    for (kind, number, i) in open {
        kinds[kind].push((number, i));
    }
    let most = kinds.into_iter().max_by_key(Vec::len)?;
    let two = random.into_iter().filter_map(|r| one_of(&most, r));
    two.min().map(|(_, i)| i)
}

fn count<'a>(open: impl Iterator<Item = &'a Open>, client: IpAddr) -> usize {
    open.filter(|o| o.client == client).count()
}

fn one_of<T: Copy>(all: &[T], random: u64) -> Option<T> {
    let i = random.checked_rem(all.len() as u64)?;
    all.get(i as usize).copied()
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
            let Some(i) = one_of(&may_go, random.hash_one(self.number)) else {
                return false;
            };
            proven.swap_remove(i).open.close.notify_one();
        }
        let open = unproven.swap_remove(i);
        places.remember(client, &holder.id, limits);
        places.proven.push(Proven { open, holder });
        true
    }

    /// This user has just logged in on the connection, and will come back with a certificate.
    pub fn remember(&self, user: &str, limits: &Limits) {
        let mut places = self.connections.0.lock().unwrap();
        let own = places.unproven.iter().find(|o| o.number == self.number);
        if let Some(client) = own.map(|own| own.client) {
            places.remember(client, user, limits);
        }
    }

    pub fn is_proven(&self) -> bool {
        let places = self.connections.0.lock().unwrap();
        places.proven.iter().any(|p| p.open.number == self.number)
    }

    /// The client has shown no certificate, because it wants to log in.
    pub fn log_in(&self) {
        let mut places = self.connections.0.lock().unwrap();
        let own = places.unproven.iter_mut().find(|o| o.number == self.number);
        if let Some(own) = own {
            own.standing.stage = Stage::Login;
        }
    }

    pub fn logs_in(&self) -> bool {
        let places = self.connections.0.lock().unwrap();
        let own = places.unproven.iter().find(|o| o.number == self.number);
        own.is_some_and(|own| own.standing.stage == Stage::Login)
    }

    /// Whether somebody has proven from there who that is.
    #[cfg(test)]
    pub fn is_known(&self) -> bool {
        let places = self.connections.0.lock().unwrap();
        let own = places.unproven.iter().find(|o| o.number == self.number);
        own.unwrap().standing.is_known
    }

    fn wait_for_turn(&self) {
        let mut places = self.connections.0.lock().unwrap();
        let now = (places.begun, places.random.hash_one(places.next));
        places.next += 1;
        let own = places.unproven.iter_mut().find(|o| o.number == self.number);
        // It may just have been closed.
        let Some(own) = own else { return };
        own.standing.since = Some(now);
        if places.turn.is_none() {
            places.next_turn();
        }
    }
}

/// It is the turn of this connection, or it waits for that.
struct Turn<'a>(&'a Place);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut places = self.0.connections.0.lock().unwrap();
        let number = self.0.number;
        if places.turn == Some(number) {
            places.next_turn();
        } else if let Some(own) = places.unproven.iter_mut().find(|o| o.number == number) {
            own.standing.since = None;
        }
    }
}

/// An open connection, until it is dropped.
pub(crate) struct Slot {
    pub place: Place,
    close: Arc<Notify>,
    go_on: Arc<Notify>,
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
    /// such step at most. For everybody else, see [`whose_turn`].
    pub async fn in_turns<F: Future>(&self, work: F) -> F::Output {
        let mut work = pin!(work);
        while !self.place.is_proven() {
            let mut turn = Some(self.turn().await);
            // Those come first who need none and can go on now.
            tokio::task::yield_now().await;
            let ended = poll_fn(|cx| match turn.take() {
                Some(_turn) => work.as_mut().poll(cx).map(Some),
                // It is what the work waits for.
                None => Poll::Ready(None),
            });
            if let Some(output) = ended.await {
                return output;
            }
        }
        work.await
    }

    /// Until this is dropped, nobody else has a turn.
    async fn turn(&self) -> Turn<'_> {
        let turn = Turn(&self.place);
        self.place.wait_for_turn();
        self.go_on.notified().await;
        turn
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
    use std::net::Ipv4Addr;

    use tokio::sync::Barrier;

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

    /// With any of all, 26% would be out after 30 others. With the oldest one, nobody would be
    /// left after 200.
    #[test]
    fn the_older_one_of_two_makes_room() {
        let limits = Limits {
            unproven_connections: 100,
            ..Default::default()
        };
        let connections = Connections::default();
        let mut all = Vec::new();
        let mut left = [30, 100, 200].map(|others| (others, 0));
        for n in 0..10_000 {
            all.push(connections.admit("127.0.0.1".parse().unwrap(), &limits));
            // Before, there were enough places for all.
            if n >= 1000 {
                for (others, left) in &mut left {
                    *left += i32::from(is_open(&all[n - *others]));
                }
            }
        }
        let left = left.map(|(_, left)| f64::from(left) / 9000.0);
        let expected = [0.88..0.95, 0.37..0.47, 0.045..0.095];
        let are_expected = left.iter().zip(expected).all(|(left, e)| e.contains(left));
        assert!(are_expected, "{left:?}");
    }

    /// Of each case: the kinds of the connections, from the oldest to the newest as in
    /// [`known_addresses_and_whoever_has_begun_come_first`], and which of them can have to go.
    #[test]
    fn the_kind_with_the_most_connections_makes_room() {
        for (open, expected) in [
            ("", ""),
            ("n", "^"),
            ("nnn", "^^^"),
            ("nnnhhl", "^^^"),
            ("nnhhhl", "  ^^^"),
            ("lnlhl", "^ ^ ^"),
            // Whose address is known is another kind.
            ("nNnN N", " ^ ^ ^"),
            ("LLHHNnn", "     ^^"),
        ] {
            let kind = |(i, letter)| Some(("LHNlhn".find(letter)?, i as u64, i));
            let all: Vec<_> = open.chars().enumerate().filter_map(kind).collect();
            let mut may_go = [false; 7];
            for two in (0..6).flat_map(|a| (0..6).map(move |b| [a, b])) {
                if let Some(i) = who_has_to_go(all.iter().copied(), two) {
                    may_go[i] = true;
                }
            }
            let may_go = may_go.map(|may_go| if may_go { '^' } else { ' ' });
            assert_eq!(String::from_iter(may_go).trim_end(), expected, "{open}");
        }
    }

    /// Somebody who logs in opens several connections until one of them has a turn, and leaves
    /// the others.
    #[test]
    fn nobody_pays_for_the_turns_of_a_connection_that_is_over() {
        let (connections, limits) = (Connections::default(), Limits::default());
        let admit = |client: u8| connections.admit([192, 0, 2, client].into(), &limits);
        let turns = |slot: &Slot| {
            let places = connections.0.lock().unwrap();
            let mut open = places.unproven.iter();
            let own = open.find(|open| open.number == slot.place.number);
            own.unwrap().standing.turns
        };
        let [first, left] = [1, 1].map(admit);
        first.place.wait_for_turn();
        let [second, other] = [1, 2].map(admit);
        assert_eq!([&first, &left, &second, &other].map(turns), [1, 1, 1, 0]);
        drop(first);
        assert_eq!([&left, &admit(1)].map(turns), [1, 0]);
    }

    /// One is in the middle of a handshake, and one has to type a passphrase to log in.
    #[test]
    fn new_connections_do_not_end_what_somebody_has_begun() {
        let limits = small();
        let connections = Connections::default();
        let admit = |client: u8| connections.admit([192, 0, 2, client].into(), &limits);
        let [handshake, login] = [1, 2].map(admit);
        handshake.place.wait_for_turn();
        login.place.log_in();
        // They have the other six places.
        let new: Vec<_> = (3..=200).map(admit).collect();
        assert!(is_open(&handshake) && is_open(&login));
        assert_eq!(new.iter().filter(|slot| is_open(slot)).count(), 6);
        // It has to go for those who get as far as it.
        let logins = (3..=200).map(|client| {
            let slot = admit(client);
            slot.place.log_in();
            slot
        });
        let _logins: Vec<_> = logins.collect();
        assert!(is_open(&handshake) && !is_open(&login));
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

    /// `L3`: somebody logs in whose client has had three turns. `H` is in the middle of a
    /// handshake and `N` is new; with a small letter, nobody has proven from the same address
    /// who that is. `-` does not wait. The later ones are the newer ones.
    fn waiting(all: &str) -> Vec<Standing> {
        let standing = |(i, code): (usize, &str)| {
            let (letter, turns) = code.split_at(1);
            Standing {
                is_known: letter == letter.to_uppercase(),
                stage: match letter.to_lowercase().as_str() {
                    "l" => Stage::Login,
                    "h" => Stage::Handshake,
                    _ => Stage::New,
                },
                turns: turns.parse().unwrap_or(0),
                since: (letter != "-").then_some((i as u64, 0)),
            }
        };
        all.split(' ').enumerate().map(standing).collect()
    }

    /// Of each case: of which kinds somebody waits at any time, and who has a turn.
    #[test]
    fn whoever_has_begun_has_more_turns() {
        for (kinds, expected) in [
            ("n1 h1 l1 N1 H1 L1", "LlHhLlHhLlHhNnLlHhLlHhLlHhNn"),
            ("n1 N1", "NnNnNnNnNnNnNnNnNnNnNnNnNnNn"),
            ("n1 h1", "hhhnhhhnhhhnhhhnhhhnhhhnhhhn"),
            ("N1 L1", "LLLNLLLNLLLNLLLNLLLNLLLNLLLN"),
            ("n1 l1 H1", "lHlHlHnlHlHlHnlHlHlHnlHlHlHn"),
            ("h1 H1", "HhHhHhHhHhHhHhHhHhHhHhHhHhHh"),
            ("n1", "nnnnnnnnnnnnnnnnnnnnnnnnnnnn"),
        ] {
            let all = waiting(kinds);
            let mut last = Standing::TURNS.len() - 1;
            let turns = expected.chars().map(|_| {
                let next;
                (next, last) = whose_turn(all.iter(), last).unwrap();
                kinds.split(' ').nth(next).unwrap().chars().next().unwrap()
            });
            assert_eq!(turns.collect::<String>(), expected, "{kinds}");
        }
    }

    /// Of each case: who waits, and who of them is next.
    #[test]
    fn the_newest_of_those_with_the_fewest_turns_is_next() {
        for (all, expected) in [
            ("n3 n1 n2", Some(1)),
            ("n1 n0 n0 n1", Some(2)),
            ("N7 N8 N7", Some(2)),
            // Not everybody waits.
            ("n1 - -", Some(0)),
            ("- -", None),
        ] {
            let next = whose_turn(waiting(all).iter(), 0);
            assert_eq!(next.map(|(i, _)| i), expected, "{all}");
        }
    }

    /// Each has its own connection and wants to do two steps, as in a handshake, of which the
    /// next one could always be at once. Returns all of them in their order. The same name is
    /// the same client, and `S` shares the address of `K`. With a capital letter, somebody has
    /// been there before with a certificate, `K` with one of its own. `P` has proven who that
    /// is, and `L` logs in, for which it does four more steps. Those after `/` come when one of
    /// the others has begun.
    async fn steps(names: &str) -> String {
        let limits = Limits::default();
        let connections = Connections::default();
        let admit = |name: char| {
            let address = if name == 'S' { 'K' } else { name };
            let client = Ipv4Addr::from_bits(10 << 24 | u32::from(address));
            connections.admit(client.into(), &limits)
        };
        let prove = |slot: &Slot| assert!(slot.place.prove(operator("o"), &limits));
        prove(&admit('K'));
        for name in names
            .chars()
            .filter(|one| one.is_uppercase() && !"KSPL".contains(*one))
        {
            assert!(admit(name).place.prove(operator("another"), &limits));
        }
        let steps = Arc::<Mutex<String>>::default();
        let begin = |name| {
            let slot = admit(name);
            if name == 'P' {
                prove(&slot);
            }
            let steps = steps.clone();
            tokio::spawn(async move {
                let step = || {
                    steps.lock().unwrap().push(name);
                    tokio::task::yield_now()
                };
                let work = async {
                    step().await;
                    if name != 'L' {
                        return step().await;
                    }
                    // This is a part of the second one.
                    slot.place.log_in();
                    for _ in 0..5 {
                        step().await;
                    }
                    assert!(slot.place.logs_in(), "that does not change any more");
                };
                slot.in_turns(work).await
            })
        };
        let mut all = Vec::new();
        for (i, group) in names.split('/').enumerate() {
            let has_begun = |n| connections.0.lock().unwrap().begun >= n;
            while !has_begun(2 * i as u64) {
                tokio::task::yield_now().await;
            }
            all.extend(group.chars().map(&begin));
        }
        for one in all {
            one.await.unwrap();
        }
        let steps = steps.lock().unwrap().clone();
        let of_one = |name| if name == 'L' { 6 } else { 2 };
        let expected: usize = names.replace('/', "").chars().map(of_one).sum();
        assert_eq!(steps.chars().count(), expected);
        steps
    }

    /// `x` is the first, so all others wait while it does its first step.
    #[tokio::test]
    async fn nobody_waits_for_all_others() {
        // Whose steps came before the last one of this name. `P` needs no turn.
        let waits_for = |steps: &str, name: char| -> Vec<char> {
            let (before, _) = steps.rsplit_once(name).unwrap();
            let others = before.chars().filter(|one| ![name, 'P'].contains(one));
            others.collect()
        };
        // `m` has many connections, and all the others have one.
        let [others, more]: [String; 2] =
            ['\u{4e00}', '\u{5e00}'].map(|c| (c..).take(250).collect());
        let all = steps(&format!("xK{others}{}{more}/LP", "m".repeat(20))).await;
        assert!(waits_for(&all, 'P').len() <= 3, "{all}");
        assert!(waits_for(&all, 'K').len() <= 6, "{all}");
        assert!(waits_for(&all, 'L').len() <= 15, "{all}");
        for other in (others + &more).chars() {
            // Once it has begun, it goes on.
            let (_, since) = all.split_once(other).unwrap();
            assert!(waits_for(since, other).len() <= 8, "{other}: {all}");
            let of_many = waits_for(&all, other);
            let of_many = of_many.iter().filter(|one| **one == 'm').count();
            assert!(of_many <= 3, "{other}: {all}");
        }

        let all = steps(&("xn".to_owned() + &"K".repeat(20))).await;
        assert!(waits_for(&all, 'n').len() <= 9, "{all}");

        // Somebody with a certificate of their own can make 32 addresses known. However many
        // connections come from them, each of them goes first with one of these at most.
        let [of_another, more]: [String; 2] =
            ['\u{10400}', '\u{10410}'].map(|c| (c..).take(16).collect::<String>().repeat(10));
        let all = steps(&format!("x{of_another}K{more}")).await;
        assert!(waits_for(&all, 'K').len() <= 2 * 32 + 2, "{all}");

        // Whoever comes from the same address cannot be told apart, so the newest are next.
        let [others, more] = [300, 10].map(|n| "K".repeat(n));
        let all = steps(&format!("x{others}/{more}S")).await;
        assert!(waits_for(&all, 'S').len() <= 2 * 10 + 8, "{all}");
    }

    /// All of them are in the middle of a handshake or a login when their next messages arrive.
    #[tokio::test]
    async fn whoever_has_begun_takes_turns_too() {
        let limits = Limits::default();
        let connections = Connections::default();
        let arrived = Arc::new(Barrier::new(101));
        let steps = Arc::<Mutex<String>>::default();
        let mut all = tokio::task::JoinSet::new();
        for client in 0..=100 {
            let slot = connections.admit([192, 0, 2, client].into(), &limits);
            let is_proven = client == 50;
            if is_proven {
                assert!(slot.place.prove(operator("o"), &limits));
            }
            let (name, steps_of_it) = if is_proven { ('P', 3) } else { ('u', 1) };
            let (arrived, steps) = (arrived.clone(), steps.clone());
            all.spawn(async move {
                let work = async {
                    if client % 2 == 1 {
                        slot.place.log_in();
                    }
                    arrived.wait().await;
                    for _ in 0..steps_of_it {
                        steps.lock().unwrap().push(name);
                        tokio::task::yield_now().await;
                    }
                };
                slot.in_turns(work).await
            });
        }
        while let Some(ended) = all.join_next().await {
            ended.unwrap();
        }
        let steps = steps.lock().unwrap();
        assert_eq!(steps.len(), 103);
        let (before_the_last, _) = steps.rsplit_once('P').unwrap();
        assert!(before_the_last.matches('u').count() <= 4, "{steps}");
    }

    #[test]
    fn a_service_remembers_who_has_been_there() {
        let limits = Limits {
            known_clients: 5,
            kept_per_holder: 3,
            ..Default::default()
        };
        let connections = Connections::default();
        let admit = |client: u8| connections.admit([192, 0, 2, client].into(), &limits);
        let is_known = |client: &u8| admit(*client).place.is_known();
        let known = || -> Vec<_> { (1..20).filter(is_known).collect() };
        let prove = |client, holder| {
            assert!(admit(client).place.prove(operator(holder), &limits));
        };

        let other = admit(1);
        assert!(known().is_empty());
        prove(1, "a");
        assert!(other.place.is_known(), "it waits already");
        prove(2, "a");
        prove(3, "a");
        prove(3, "a");
        assert_eq!(known(), [1, 2, 3]);
        // Now that was the last one.
        prove(1, "a");
        prove(4, "a");
        assert_eq!(known(), [1, 3, 4]);
        prove(5, "b");
        prove(6, "c");
        assert_eq!(known(), [1, 3, 4, 5, 6]);
        prove(7, "d");
        assert_eq!(known(), [1, 4, 5, 6, 7]);
        // Two of them come from there.
        prove(7, "a");
        assert_eq!(known(), [4, 5, 6, 7]);
        for client in 8..12 {
            prove(client, "a");
        }
        assert_eq!(known(), [6, 7, 9, 10, 11]);
        // Whoever logs in shares the limit with the certificates that he gets.
        for client in 12..15 {
            let slot = admit(client);
            slot.place.remember("a", &limits);
            assert!(slot.place.is_known() && !slot.place.is_proven());
        }
        assert_eq!(known(), [6, 7, 12, 13, 14]);
        // If the connection has had to make room for another one, nobody comes back from there.
        let closed = admit(15);
        let few = Limits {
            unproven_connections: 1,
            ..limits
        };
        let _newer = connections.admit([192, 0, 2, 16].into(), &few);
        assert!(!is_open(&closed));
        closed.place.remember("e", &limits);
        assert_eq!(known(), [6, 7, 12, 13, 14]);
    }

    /// Otherwise it would be of use to open one after the other.
    #[test]
    fn a_new_connection_does_not_begin_before_its_client() {
        let limits = Limits::default();
        let connections = Connections::default();
        let turns = |client: u8| {
            let slot = connections.admit([192, 0, 2, client].into(), &limits);
            slot.place.wait_for_turn();
            let places = connections.0.lock().unwrap();
            let standing = &places.unproven.last().unwrap().standing;
            (slot, standing.turns)
        };
        // It is its turn at once.
        let (first, had) = turns(1);
        assert_eq!((had, turns(1).1, turns(2).1), (1, 1, 0));
        drop(first);
        assert_eq!(turns(1).1, 0, "nothing is left of it");
    }

    /// In which order they come does not count then, nor who else has a turn in the meantime.
    #[test]
    fn everybody_has_the_same_chance_until_somebody_new_begins() {
        let limits = Limits::default();
        let mut chosen = [0; 4];
        for _ in 0..200 {
            let connections = Connections::default();
            let wait = |client: u8| {
                let slot = connections.admit([192, 0, 2, client].into(), &limits);
                slot.place.wait_for_turn();
                slot
            };
            let next_turn = || {
                let mut places = connections.0.lock().unwrap();
                places.next_turn();
                places.turn
            };
            let begun = [8, 9].map(wait);
            assert_eq!(next_turn(), Some(begun[1].place.number));
            begun[0].place.wait_for_turn();
            let [a, b] = [0, 1].map(wait);
            assert_eq!(next_turn(), Some(begun[0].place.number));
            let [c, d] = [2, 3].map(wait);
            let next = next_turn();
            let numbers = [&a, &b, &c, &d].map(|slot| Some(slot.place.number));
            chosen[numbers.iter().position(|n| *n == next).unwrap()] += 1;
            let later = wait(4);
            assert_eq!(next_turn(), Some(later.place.number));
        }
        assert!(chosen.iter().all(|times| *times > 10), "{chosen:?}");
    }

    /// The connection can go on without the work.
    #[tokio::test(start_paused = true)]
    async fn whoever_does_not_wait_any_more_has_no_turn() {
        let limits = Limits::default();
        let connections = Connections::default();
        let admit = |client: u8| connections.admit([192, 0, 2, client].into(), &limits);
        let slots = [1, 1, 2].map(admit);
        let [first, second, third] = &slots;
        let turn = first.turn().await;
        let mut waiting = pin!(second.turn());
        let is_ready = poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx).is_ready()));
        assert!(!is_ready.await);
        // It would be the next, because its client has had no turn.
        let second = Duration::from_secs(1);
        let gives_up = tokio::time::timeout(second, third.turn()).await;
        assert!(gives_up.is_err(), "it is the turn of somebody else");
        drop(turn);
        let turn = tokio::time::timeout(second, waiting).await;
        turn.expect("somebody has kept the turn");
        assert!(slots.iter().all(is_open));
    }

    /// Clients leave while they wait, when it is their turn and in the middle of their work,
    /// which can also end by an error in the program.
    #[tokio::test(start_paused = true)]
    async fn the_turn_of_whoever_leaves_goes_to_the_next_one() {
        let limits = Limits {
            unproven_connections: 40,
            ..Default::default()
        };
        let connections = Connections::default();
        let mut number = 1_u64;
        let mut random = |below: u64| {
            number ^= number << 13;
            number ^= number >> 7;
            number ^= number << 17;
            number % below
        };
        let mut all = tokio::task::JoinSet::new();
        for _ in 0..3000 {
            let slot = connections.admit([192, 0, 2, random(9) as u8].into(), &limits);
            let (ends_with, steps) = (random(5), random(4));
            let one = all.spawn(async move {
                let work = async {
                    for _ in 0..steps {
                        tokio::task::yield_now().await;
                    }
                    match ends_with {
                        0 => std::future::pending().await,
                        1 => std::panic::resume_unwind(Box::new("an error")),
                        2 => drop(slot.place.prove(operator("o"), &limits)),
                        _ => {}
                    }
                    tokio::task::yield_now().await;
                };
                tokio::select! {
                    _ = slot.in_turns(work) => (),
                    _ = slot.lost() => (),
                }
            });
            match random(4) {
                0 => one.abort(),
                1 => tokio::task::yield_now().await,
                _ => {}
            }
        }
        // The clock only goes on when nobody has anything to do.
        let last = connections.admit([192, 0, 2, 100].into(), &limits);
        let work = last.in_turns(tokio::task::yield_now());
        let finished = tokio::time::timeout(Duration::from_secs(1), work).await;
        finished.expect("somebody has kept the turn");
        drop(last);
        all.shutdown().await;
        let places = connections.0.lock().unwrap();
        assert!(places.unproven.is_empty() && places.proven.is_empty());
        assert_eq!(places.turn, None);
    }

    #[test]
    fn most_descriptors_are_left_for_the_test() {
        for (descriptors, expected) in [(1024, 256), (1 << 20, 4096), (u64::MAX, 4096), (0, 1)] {
            assert_eq!(unproven_connections(descriptors), expected);
        }
    }
}
