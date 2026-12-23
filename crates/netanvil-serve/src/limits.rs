//! Limits for clients that have not proven yet who they are.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;

use crate::is_loopback;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub connections: usize,
    /// Does not apply to loopback, where a reverse proxy may be.
    pub connections_per_client: usize,
    /// How long a connection lasts without a successful authentication, and how
    /// long the head of a request may take in any case.
    pub unproven: Duration,
    pub body: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 256,
            connections_per_client: 64,
            unproven: Duration::from_secs(30),
            body: Duration::from_secs(60),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Connections(Arc<Mutex<Numbered>>);

#[derive(Default)]
struct Numbered {
    /// The open connections, from the oldest to the latest.
    open: BTreeMap<u64, Open>,
    /// No number is used twice.
    next: u64,
}

struct Open {
    client: IpAddr,
    proven: Arc<AtomicBool>,
    close: Arc<Notify>,
}

impl Connections {
    /// If there are too many already, the oldest one that has not proven who it
    /// is has to make room. So nobody can keep others out by just connecting.
    /// `None` if there is no such connection.
    pub fn admit(&self, ip: IpAddr, limits: &Limits) -> Option<Slot> {
        let client = client(ip);
        let mut connections = self.0.lock().unwrap();
        let Numbered { open, next } = &mut *connections;
        let own = open.values().filter(|o| o.client == client).count();
        let too_many = own >= limits.connections_per_client && !is_loopback(client);
        if too_many || open.len() >= limits.connections {
            // Whoever has too many only takes from its own.
            let (&oldest, _) = open.iter().find(|(_, o)| {
                !o.proven.load(Ordering::Relaxed) && (!too_many || o.client == client)
            })?;
            open.remove(&oldest)?.close.notify_one();
        }
        let new = Open {
            client,
            proven: Arc::default(),
            close: Arc::default(),
        };
        let slot = Slot {
            connections: self.clone(),
            number: *next,
            proven: new.proven.clone(),
            close: new.close.clone(),
        };
        open.insert(*next, new);
        *next += 1;
        Some(slot)
    }
}

/// Whoever has one IPv6 address usually has all in the same /64.
fn client(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(ip) if !ip.is_loopback() => {
            let network = u128::from(ip) & !u128::from(u64::MAX);
            IpAddr::V6(network.into())
        }
        ip => ip,
    }
}

/// An open connection, until it is dropped.
pub(crate) struct Slot {
    connections: Connections,
    number: u64,
    /// Whether the client has proven that it may use the service.
    pub proven: Arc<AtomicBool>,
    close: Arc<Notify>,
}

impl Slot {
    /// Returns when the connection has to make room for another one.
    pub async fn lost(&self) {
        self.close.notified().await;
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut connections = self.connections.0.lock().unwrap();
        connections.open.remove(&self.number);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connections_are_limited_per_client_and_in_total() {
        let limits = Limits {
            connections: 5,
            connections_per_client: 2,
            ..Default::default()
        };
        let connections = Connections::default();
        let admit = |ip: &str| {
            let slot = connections.admit(ip.parse().unwrap(), &limits)?;
            slot.proven.store(true, Ordering::Relaxed);
            Some(slot)
        };
        let first = admit("192.0.2.1");
        let _second = admit("::ffff:192.0.2.1");
        assert!(first.is_some() && admit("192.0.2.1").is_none());
        drop(first);
        let _again = admit("192.0.2.1").unwrap();

        let _v6 = [admit("2001:db8::1").unwrap(), admit("2001:db8::2").unwrap()];
        assert!(admit("2001:db8::3").is_none());
        let _last = admit("2001:db8:0:1::1").unwrap();
        assert!(admit("192.0.2.2").is_none(), "more than five");
        drop(_v6);
        let _local: Vec<_> = (0..2).map(|_| admit("127.0.0.1").unwrap()).collect();
        assert_eq!(connections.0.lock().unwrap().open.len(), 5);
    }

    #[test]
    fn the_oldest_that_has_proven_nothing_makes_room() {
        let limits = Limits {
            connections: 4,
            connections_per_client: 2,
            ..Default::default()
        };
        let connections = Connections::default();
        let admit = |ip: &str| connections.admit(ip.parse().unwrap(), &limits);
        let is_open = |slot: &Slot| {
            let open = &connections.0.lock().unwrap().open;
            open.contains_key(&slot.number)
        };
        let trusted = admit("192.0.2.1").unwrap();
        trusted.proven.store(true, Ordering::Relaxed);
        let [a, b] = [admit("192.0.2.2").unwrap(), admit("192.0.2.3").unwrap()];
        // One client only gets the place of its own connection.
        let c = admit("192.0.2.3").unwrap();
        let d = admit("192.0.2.3").unwrap();
        assert_eq!(
            [&trusted, &a, &b, &c, &d].map(is_open),
            [true, true, false, true, true]
        );
        // The place is not free a second time when the connection is closed.
        drop(b);
        let e = admit("192.0.2.4").unwrap();
        assert_eq!(
            [&trusted, &a, &c, &d, &e].map(is_open),
            [true, false, true, true, true]
        );
        for slot in [&c, &d, &e] {
            slot.proven.store(true, Ordering::Relaxed);
        }
        assert!(admit("192.0.2.5").is_none(), "all have a right to stay");
        drop(trusted);
        assert!(admit("192.0.2.5").is_some());
    }

    #[test]
    fn loopback_is_only_limited_in_total() {
        let connections = Connections::default();
        let limits = Limits::default();
        let local = "127.0.0.1".parse().unwrap();
        let open: Vec<_> = (0..256)
            .map_while(|_| connections.admit(local, &limits))
            .collect();
        assert_eq!(open.len(), 256);
        for slot in &open {
            slot.proven.store(true, Ordering::Relaxed);
        }
        assert!(connections.admit(local, &limits).is_none());
    }
}
