//! Local ports whose last socket was closed a moment ago.

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::OnceLock;
use std::time::Instant;

/// Until a late reply to a closed socket is unlikely to still arrive.
const QUIET_MS: u32 = 5000;

/// When the last socket on each port was closed, in ms since the first use of
/// this; 0 = never.
///
/// The kernel gives a port to any core, so all have to know. But they only use
/// this when they open or close a socket, which locks tables in the kernel
/// anyway. That is rare unless requests get no reply.
static CLOSED_AT: [AtomicU32; 1 << 16] = [const { AtomicU32::new(0) }; 1 << 16];

pub(crate) fn note_closed(port: u16) {
    CLOSED_AT[usize::from(port)].store(now_ms(), Relaxed);
}

/// Whether a reply to an earlier socket with this port may still arrive.
pub(crate) fn is_recently_closed(port: u16) -> bool {
    is_recent(CLOSED_AT[usize::from(port)].load(Relaxed), now_ms())
}

fn is_recent(closed_at: u32, now: u32) -> bool {
    closed_at != 0 && now.wrapping_sub(closed_at) < QUIET_MS
}

/// Wraps around after 49 days. A port that was closed that long ago is then
/// avoided for no reason, which does no harm.
#[allow(
    clippy::disallowed_methods,
    reason = "the ports are those of the process, and the kernel keeps their state in real time"
)]
fn now_ms() -> u32 {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    (start.elapsed().as_millis() as u32).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_are_avoided_for_a_while() {
        assert!(!is_recent(0, 1));
        assert!(is_recent(1, 1));
        assert!(is_recent(1, QUIET_MS));
        assert!(!is_recent(1, QUIET_MS + 1));
        assert!(is_recent(u32::MAX, 1));
    }
}
