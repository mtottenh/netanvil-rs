//! Logins that wait for the next message of their clients.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use netanvil_certs::Id;
use tokio::task::AbortHandle;

use crate::Failure;

/// How many logins can wait at the same time.
pub(crate) const MAX: usize = 100;

/// How many of them can come from one address.
pub(crate) const MAX_PER_CLIENT: usize = 4;

/// No connection stays open between the messages of a login, so what has been said so far
/// is kept here, as a `T`. Whoever has begun a login need not come back, so there is an end
/// to their number and to their time.
///
/// A login that is over is dropped when the table is free for others again: this can do
/// anything.
pub(crate) struct Desk<T>(Arc<Mutex<Table<T>>>);

struct Table<T> {
    logins: HashMap<Id, Entry<T>>,
    /// How many there have been.
    count: u64,
    random: RandomState,
}

struct Entry<T> {
    network: IpAddr,
    number: u64,
    /// `None` while somebody deals with its last message.
    login: Option<T>,
    /// Deletes the entry.
    end: AbortHandle,
}

impl<T> Drop for Entry<T> {
    fn drop(&mut self) {
        self.end.abort();
    }
}

/// The place of a login whose next message has come. The login is over when this is
/// dropped, unless it is put back.
pub(crate) struct Taken<T> {
    table: Arc<Mutex<Table<T>>>,
    id: Id,
}

impl<T: Send + 'static> Desk<T> {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Table {
            logins: HashMap::new(),
            count: 0,
            random: RandomState::new(),
        })))
    }

    /// Keep a login for this time. Its client needs the ID to go on with it.
    ///
    /// If there are too many, another one is over: the oldest from the same address, or any
    /// other if there is no place at all. So nobody has to wait for the logins that others
    /// have given up, and nobody can choose whose place he takes.
    pub fn keep(&self, network: IpAddr, login: T, rest: Duration) -> Result<Id, Failure> {
        let id = Id::new().map_err(|e| Failure::Unavailable(e.to_string()))?;
        let mut table = self.0.lock().unwrap();
        let same = table.logins.iter().filter(|(_, e)| e.network == network);
        let (count, oldest) = (same.clone().count(), same.min_by_key(|(_, e)| e.number));
        let too_many = if count >= MAX_PER_CLIENT {
            oldest.map(|(id, _)| *id)
        } else if table.logins.len() >= MAX {
            let chosen = table.random.hash_one(table.count) % table.logins.len() as u64;
            table.logins.keys().nth(chosen as usize).copied()
        } else {
            None
        };
        let over = too_many.and_then(|id| table.logins.remove(&id));
        let here = Arc::downgrade(&self.0);
        // It cannot be faster than this function, which has the lock.
        let end = tokio::spawn(async move {
            tokio::time::sleep(rest).await;
            if let Some(table) = here.upgrade() {
                let over = table.lock().unwrap().logins.remove(&id);
                drop(over);
            }
        });
        table.count += 1;
        let entry = Entry {
            network,
            number: table.count,
            login: Some(login),
            end: end.abort_handle(),
        };
        table.logins.insert(id, entry);
        drop(table);
        drop(over);
        Ok(id)
    }

    /// Go on with a login.
    pub fn take(&self, id: Id) -> Result<(Taken<T>, T), Failure> {
        let mut table = self.0.lock().unwrap();
        let login = table.logins.get_mut(&id).and_then(|e| e.login.take());
        let login = login.ok_or_else(|| {
            let why = "this login is over, because it has taken too long or too many others have \
                       begun. Begin again";
            Failure::Unusable(why.into())
        })?;
        let table = self.0.clone();
        Ok((Taken { table, id }, login))
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.0.lock().unwrap().logins.len()
    }
}

impl<T> Taken<T> {
    /// The login needs one more message. It has the same ID and ends at the same time.
    pub fn put_back(self, login: T) -> Id {
        let mut table = self.table.lock().unwrap();
        let over = match table.logins.get_mut(&self.id) {
            Some(entry) => entry.login.replace(login),
            None => Some(login),
        };
        drop(table);
        drop(over);
        self.id
    }
}

impl<T> Drop for Taken<T> {
    fn drop(&mut self) {
        let mut table = self.table.lock().unwrap();
        let entry = table.logins.get(&self.id);
        if entry.is_some_and(|entry| entry.login.is_none()) {
            table.logins.remove(&self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    const LONG: Duration = Duration::from_secs(900);

    fn network(number: u32) -> IpAddr {
        IpAddr::V4(number.into())
    }

    fn is_there(desk: &Desk<u32>, id: Id) -> bool {
        // It keeps its place.
        let taken = desk.take(id);
        taken.map(|(taken, login)| taken.put_back(login)).is_ok()
    }

    #[tokio::test(start_paused = true)]
    async fn a_login_whose_client_does_not_come_back_is_dropped() {
        let desk = Desk::new();
        let id = desk.keep(network(1), 1, LONG).unwrap();
        tokio::time::sleep(LONG - Duration::from_secs(1)).await;
        let (taken, login) = desk.take(id).unwrap();
        // The next message gives it no more time.
        assert_eq!(taken.put_back(login), id);
        assert_eq!(desk.count(), 1);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(desk.count(), 0);
        assert!(desk.take(id).is_err());
    }

    #[tokio::test]
    async fn a_login_goes_on_once_at_a_time() {
        let desk = Desk::new();
        let id = desk.keep(network(1), 1, LONG).unwrap();
        let (taken, login) = desk.take(id).unwrap();
        assert!(desk.take(id).is_err());
        taken.put_back(login);
        // The message was the last one, or was wrong.
        drop(desk.take(id).unwrap());
        assert_eq!(desk.count(), 0);
        assert!(desk.take(id).is_err());
        assert!(desk.take(Id::new().unwrap()).is_err());
    }

    #[tokio::test]
    async fn one_address_takes_no_places_from_others() {
        let desk = Desk::new();
        let other = desk.keep(network(1), 0, LONG).unwrap();
        let mut own: Vec<_> = (0..20)
            .map(|_| desk.keep(network(2), 0, LONG).unwrap())
            .collect();
        let last = own.split_off(own.len() - MAX_PER_CLIENT);
        assert!(own.iter().all(|id| !is_there(&desk, *id)));
        assert!(last.iter().all(|id| is_there(&desk, *id)));
        assert!(is_there(&desk, other));
    }

    #[tokio::test]
    async fn there_is_always_room_for_one_more() {
        let desk = Desk::new();
        for number in 0..2 * MAX as u32 {
            let id = desk.keep(network(number), number, LONG).unwrap();
            assert!(is_there(&desk, id));
        }
        assert_eq!(desk.count(), MAX);
    }

    /// Whoever begins many logins cannot aim at those who have begun just before.
    #[tokio::test]
    async fn anybody_can_lose_the_place() {
        let mut there = 0;
        for _ in 0..20 {
            let desk = Desk::new();
            let ids: Vec<_> = (0..2 * MAX as u32)
                .map(|number| desk.keep(network(number), number, LONG).unwrap())
                .collect();
            let last = &ids[ids.len() - 50..];
            there += last.iter().filter(|id| is_there(&desk, **id)).count();
        }
        // On the average, it is 39.5 of the last 50 if everybody has the same chance.
        assert!((35 * 20..44 * 20).contains(&there), "{there} of 1000");
    }

    /// Notes when it is dropped whether others can use the desk then.
    struct Login(Arc<Desk<Login>>, Arc<AtomicUsize>);

    impl Drop for Login {
        fn drop(&mut self) {
            let is_free = self.0 .0.try_lock().is_ok();
            self.1.fetch_add(is_free.into(), Ordering::Relaxed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn what_happens_at_the_end_of_a_login_keeps_nobody_waiting() {
        let (desk, dropped) = (Arc::new(Desk::new()), Arc::new(AtomicUsize::new(0)));
        let keep = |from| {
            let login = Login(desk.clone(), dropped.clone());
            desk.keep(network(from), login, LONG).unwrap()
        };
        let (taken, login) = desk.take(keep(0)).unwrap();
        for _ in 0..MAX_PER_CLIENT {
            keep(0);
        }
        // The first one is not at the desk, and has lost its place now.
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        taken.put_back(login);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        // Another one is too many for its address, and these for all.
        keep(0);
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
        (1..=MAX as u32).map(keep).for_each(drop);
        assert_eq!(dropped.load(Ordering::Relaxed), 2 + MAX_PER_CLIENT);
        // The time of all others ends.
        tokio::time::sleep(LONG + Duration::from_secs(1)).await;
        assert_eq!(desk.count(), 0);
        assert_eq!(dropped.load(Ordering::Relaxed), 2 + MAX_PER_CLIENT + MAX);
    }

    #[tokio::test]
    async fn a_login_can_lose_its_place_while_somebody_deals_with_it() {
        let desk = Desk::new();
        let id = desk.keep(network(1), 1, LONG).unwrap();
        let (taken, login) = desk.take(id).unwrap();
        for _ in 0..MAX_PER_CLIENT {
            desk.keep(network(1), 0, LONG).unwrap();
        }
        taken.put_back(login);
        assert!(!is_there(&desk, id));
        assert_eq!(desk.count(), MAX_PER_CLIENT);
    }
}
