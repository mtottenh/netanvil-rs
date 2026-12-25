//! Which local ports the kernel may choose from for a connection.
//!
//! On its own, it tries every second port of the range before the others. Ports
//! rest for a minute after a connection, so with many new connections to one
//! target, that first half can all be in use. From then on, the kernel searches
//! for up to a millisecond for each connection, and the worker does nothing else
//! meanwhile. So it is told to look at a few ports that are likely to be free.
//!
//! Binding sockets to these ports would take them away from other programs.

use std::hash::{BuildHasher, RandomState};
use std::io;
use std::net::SocketAddr;
use std::ops::RangeInclusive;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::LazyLock;

pub(crate) type Ports = RangeInclusive<u16>;

/// Since Linux 6.3, for IPv4 and IPv6. Not in `libc` yet.
const IP_LOCAL_PORT_RANGE: libc::c_int = 51;

/// From one pair of ports to the next. This is a prime above the number of
/// pairs, so each has its turn once in a round. With the default range and the one
/// that netanvil-cli(1) recommends, it also spreads the ports in use. So there are
/// free ones everywhere until nearly all are in use, also right after a test that
/// has used many. With others, such as 20000 to 65335, pairs side by side can follow
/// each other. After such a test, the kernel may then have to choose from all ports,
/// as it would on its own.
const STEP: u64 = 45_337;

/// How many connections were opened to each target, as each has all ports to
/// itself. Some targets may share a counter. Each then skips the turns of the
/// others, so with two of them in turns, each gets only half of the pairs. It needs
/// second ports sooner then, but does not run out of ports.
///
/// The cores share the ports, so they share this as well. They only use it to
/// open a connection, which locks tables in the kernel anyway.
static OPENED: [AtomicU64; 1024] = [const { AtomicU64::new(0) }; 1024];

thread_local! {
    /// Read by each worker, as that lives for one test only. So the next test
    /// learns of a change.
    static SYSTEM_RANGE: Option<Ports> = system_range();
}

/// The ports to try for a connection to `target`, in this order, before all
/// others. `None` if the kernel cannot be told, or if somebody else has told it
/// already.
pub(crate) fn choices(socket: &impl AsRawFd, target: SocketAddr) -> Option<[Ports; 4]> {
    let range = SYSTEM_RANGE.with(Clone::clone)?;
    matches!(allowed(socket), Ok(None)).then(|| choices_of(count(target), &range))
}

/// Number of the next connection to `target`.
fn count(target: SocketAddr) -> u64 {
    static KEYS: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    let hash = KEYS.hash_one(target);
    // Not from 0, as the ports that the last process used may still rest.
    OPENED[hash as usize % OPENED.len()].fetch_add(1, Relaxed) + (hash >> 32)
}

/// The ports to try for the `n`th connection to a target.
///
/// The second port of a pair is only for when the first one is taken. Programs
/// that bind a socket to any free port need one that is not in use for any
/// target. The kernel looks for it among the second ones, which it avoids for
/// connections itself. If both are taken, there are more ports to choose from
/// where the next two connections have their turn.
fn choices_of(n: u64, range: &Ports) -> [Ports; 4] {
    let (&first, &last) = (range.start(), range.end());
    let pairs = range.len() as u64 / 2;
    let ports = |ahead: u64, count: u16| {
        let pair = (n + ahead) * STEP % pairs;
        let start = first + 2 * pair as u16;
        start..=last.min(start.saturating_add(count - 1))
    };
    [ports(0, 1), ports(0, 2), ports(1, 64), ports(2, 64)]
}

fn system_range() -> Option<Ports> {
    parse_range(&std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range").ok()?)
}

fn parse_range(range: &str) -> Option<Ports> {
    let mut ends = range.split_whitespace().map(|port| port.parse().ok());
    let (first, last) = (ends.next()??, ends.next()??);
    // With a single port, there is nothing to choose from.
    (first < last).then_some(first..=last)
}

/// Let the kernel choose from these ports, or from all it has. This does nothing
/// for a socket that is bound, as it has its port already.
pub(crate) fn allow(socket: &impl AsRawFd, ports: Option<Ports>) -> io::Result<()> {
    let range = ports.map_or(0, |ports| {
        u32::from(*ports.end()) << 16 | u32::from(*ports.start())
    });
    // SAFETY: the pointer is to an integer of the given size.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            IP_LOCAL_PORT_RANGE,
            (&raw const range).cast(),
            size_of_val(&range) as libc::socklen_t,
        )
    };
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// What was set with [`allow`]. Fails if the kernel does not know this.
pub(crate) fn allowed(socket: &impl AsRawFd) -> io::Result<Option<Ports>> {
    let mut range = 0u32;
    let mut size = size_of_val(&range) as libc::socklen_t;
    // SAFETY: the pointers are to an integer and its size.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            IP_LOCAL_PORT_RANGE,
            (&raw mut range).cast(),
            &mut size,
        )
    };
    match result {
        0 => Ok((range != 0).then_some(range as u16..=(range >> 16) as u16)),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::os::unix::net::UnixStream;

    use netanvil_test_servers::network;
    use socket2::{Domain, Socket, Type};

    use super::*;

    /// The default, the one that netanvil-cli(1) recommends, and unusual ones.
    const RANGES: [Ports; 6] = [
        32768..=60999,
        1024..=65535,
        1..=65535,
        32768..=61000,
        40000..=40015,
        5000..=5001,
    ];

    /// No socket knows the option before Linux 6.3, and a Unix socket never does.
    #[test]
    fn nothing_changes_if_the_kernel_cannot_be_told() {
        let (socket, _other) = UnixStream::pair().unwrap();
        assert_eq!(choices(&socket, "127.0.0.1:9".parse().unwrap()), None);
    }

    #[test]
    fn a_single_port_is_left_to_the_kernel() {
        assert_eq!(parse_range("32768\t60999\n"), Some(32768..=60999));
        assert_eq!(parse_range("5000\t5001\n"), Some(5000..=5001));
        for range in ["5000\t5000\n", "5000\n", "a\tb\n", ""] {
            assert_eq!(parse_range(range), None, "{range:?}");
        }
    }

    /// An agent can run several tests, and the range be changed between them.
    #[test]
    fn each_worker_reads_the_range_itself() {
        for range in ["20000\t20999", "30000\t30999"] {
            network::private(&[("ip_local_port_range", range)], || {
                let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
                if let Err(e) = allowed(&socket) {
                    eprintln!("needs Linux 6.3: {e}");
                    return;
                }
                let range = parse_range(range).unwrap();
                for ports in choices(&socket, "127.0.0.1:9".parse().unwrap()).unwrap() {
                    assert!(range.contains(ports.start()), "{ports:?} of {range:?}");
                }
            });
        }
    }

    #[test]
    fn every_second_port_has_its_turn_before_one_is_used_again() {
        for range in RANGES {
            let pairs = range.len() / 2;
            let start = 1 << 31;
            let mut turns = Vec::new();
            for n in start..start + pairs as u64 {
                let [first, pair, others @ ..] = choices_of(n, &range);
                assert_eq!(first.len(), 1);
                assert_eq!(pair, *first.start()..=*first.start() + 1);
                for ports in others {
                    assert!(ports.len() <= 64, "{ports:?}");
                    assert!(range.contains(ports.start()) && range.contains(ports.end()));
                }
                turns.extend(first);
            }
            turns.sort();
            assert!(range.clone().step_by(2).take(pairs).eq(turns), "{range:?}");
        }
    }

    #[test]
    fn every_connection_has_a_turn_of_its_own() {
        let target = "127.0.0.1:9".parse().unwrap();
        let turn = count(target);
        assert!(count(target) > turn);
    }

    /// So many that chance plays no role.
    fn many_targets() -> impl Iterator<Item = SocketAddr> {
        (1..=1000).map(|port| SocketAddr::from(([192, 0, 2, 1], port)))
    }

    #[test]
    fn targets_do_not_use_up_the_turns_of_others() {
        let turns: Vec<_> = many_targets().map(count).collect();
        for (target, turn) in many_targets().zip(turns) {
            // Some may share a counter, but not hundreds.
            let used = count(target) - turn;
            assert!(used < 100, "{used} turns for a connection to {target}");
        }
    }

    #[test]
    fn targets_start_at_different_ports() {
        let first = |target| choices_of(count(target), &RANGES[0])[0].clone();
        let ports: HashSet<_> = many_targets().map(first).collect();
        assert!(ports.len() > 900, "{} for 1000 targets", ports.len());
    }

    /// With few ports, it does not matter if the kernel searches them all.
    #[test]
    fn one_of_these_ports_is_free_until_nearly_all_are_in_use() {
        for range in RANGES.into_iter().filter(|range| range.len() > 1000) {
            let (pairs, start) = (range.len() as u64 / 2, 1 << 31);
            let mut is_free = vec![true; 1 << 16];
            for n in start..start + pairs * 9 / 10 {
                let [_, pair, ..] = choices_of(n, &range);
                pair.for_each(|port| is_free[usize::from(port)] = false);
            }
            for n in start..start + pairs {
                let mut ports = choices_of(n, &range).into_iter().flatten();
                assert!(
                    ports.any(|port| is_free[usize::from(port)]),
                    "{range:?} {n}"
                );
            }
        }
    }
}
