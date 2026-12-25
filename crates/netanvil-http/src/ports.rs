//! PROTOTYPE: the worker picks the local port of a new connection itself, the one
//! that has rested longest. The kernel tries all odd or all even ones first, so as
//! soon as half of them are in use, it searches for about 1 ms, and blocks the
//! worker meanwhile.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

/// Not in `libc` yet. From Linux 6.3.
const IP_LOCAL_PORT_RANGE: libc::c_int = 51;
/// How long the kernel keeps a port after the connection was closed, and a bit.
const REST: Duration = Duration::from_millis(60_500);
/// If the tool binds to the port, the kernel lets it have one that rests, provided
/// that the server uses TCP timestamps. As with `tcp_tw_reuse`, not at once.
const REST_IF_BOUND: Duration = Duration::from_millis(1_500);

struct Ring {
    /// OWN_PORTS=bind instead of IP_LOCAL_PORT_RANGE.
    binds: bool,
    shortest_rest: Duration,
    ports: VecDeque<(u16, Option<Instant>)>,
    taken: u64,
    held: u64,
    none: u64,
}

impl Drop for Ring {
    fn drop(&mut self) {
        let Self { taken, held, none, shortest_rest, .. } = self;
        eprintln!("ports: {taken} taken, {held} held by others, {none} times none was free; shortest rest {shortest_rest:.1?}");
    }
}

thread_local! {
    static RING: RefCell<Option<Ring>> = RefCell::new(std::env::var_os("OWN_PORTS").map(|way| {
        let range = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range").unwrap();
        let mut ends = range.split_whitespace().map(|n| n.parse::<u16>().unwrap());
        let (first, last) = (ends.next().unwrap(), ends.next().unwrap());
        Ring { binds: way == "bind", shortest_rest: Duration::MAX, ports: (first..=last).map(|p| (p, None)).collect(), taken: 0, held: 0, none: 0 }
    }));
}

pub(crate) fn are_chosen() -> bool {
    RING.with_borrow(Option::is_some)
}

/// The port that has rested longest, if its time is over.
pub(crate) fn take() -> Option<u16> {
    RING.with_borrow_mut(|ring| {
        let ring = ring.as_mut()?;
        let rest = if ring.binds { REST_IF_BOUND } else { REST };
        match ring.ports.front() {
            Some((_, since)) if since.is_none_or(|t| t.elapsed() >= rest) => {
                if let Some(since) = since {
                    ring.shortest_rest = ring.shortest_rest.min(since.elapsed());
                }
                ring.taken += 1;
                ring.ports.pop_front().map(|(port, _)| port)
            }
            _ => {
                ring.none += 1;
                None
            }
        }
    })
}

/// The connection was closed, or never opened.
pub(crate) fn give_back(port: u16, is_held: bool) {
    let _ = RING.try_with(|ring| {
        if let Some(ring) = ring.borrow_mut().as_mut() {
            ring.held += u64::from(is_held);
            ring.ports.push_back((port, Some(Instant::now())));
        }
    });
}

pub(crate) fn set(socket: &impl AsRawFd, port: u16) -> std::io::Result<()> {
    if RING.with_borrow(|ring| ring.as_ref().is_some_and(|r| r.binds)) {
        // SAFETY: the descriptor is open as long as `socket`, which outlives this.
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(socket.as_raw_fd()) };
        let socket = socket2::SockRef::from(&fd);
        socket.set_reuse_address(true)?;
        let any = std::net::SocketAddr::from(([0, 0, 0, 0], port));
        // In use by another program: the caller takes the next one.
        return socket
            .bind(&any.into())
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EADDRNOTAVAIL));
    }
    let range = u32::from(port) | u32::from(port) << 16;
    // SAFETY: the kernel reads four bytes from there.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            IP_LOCAL_PORT_RANGE,
            (&raw const range).cast(),
            4,
        )
    };
    match result {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}
