//! Limits for clients that have not proven yet who they are.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

/// Counts the open connections.
#[derive(Clone, Default)]
pub(crate) struct Connections(Arc<Mutex<HashMap<IpAddr, usize>>>);

impl Connections {
    /// `None` if there are too many already.
    pub fn admit(&self, ip: IpAddr, limits: &Limits) -> Option<Slot> {
        let client = client(ip);
        let mut open = self.0.lock().unwrap();
        let total: usize = open.values().sum();
        let own = open.get(&client).copied().unwrap_or(0);
        let too_many = own >= limits.connections_per_client && !is_loopback(client);
        if total >= limits.connections || too_many {
            return None;
        }
        open.insert(client, own + 1);
        Some(Slot {
            connections: self.clone(),
            client,
        })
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
    client: IpAddr,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self.connections.0.lock().unwrap();
        if let Some(count) = open.get_mut(&self.client) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.client);
            }
        }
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
        let admit = |ip: &str| connections.admit(ip.parse().unwrap(), &limits);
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
        assert_eq!(connections.0.lock().unwrap().len(), 3);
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
        assert!(connections.admit(local, &limits).is_none());
    }
}
