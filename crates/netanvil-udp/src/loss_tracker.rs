//! Accounting of datagrams that expect a reply.
//!
//! Every datagram gets a sequence number when it is about to be sent and is
//! resolved exactly once: answered, lost, given up early, or never sent. A
//! datagram counts as lost when its request ends without a reply, which happens
//! at the request timeout or when the socket reports the target unreachable, so
//! loss does not depend on later datagrams being answered. Whatever is still
//! unresolved at the end of a test is settled by [`LossTracker::flush`].

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Once;

use netanvil_types::{PacketCounterDeltas, PacketCounterSource};

/// Datagrams without a reply expectation to remember, so that an echo can
/// still be recognised and counted. Those with one are always remembered.
const OPTIONAL_WINDOW: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Has a sequence number, but was not handed to the network yet.
    Unsent,
    /// Waiting for its reply.
    Waiting,
    /// Sent without expecting a reply.
    Optional,
    /// Answered, lost, given up early, or never sent.
    Resolved,
}

/// What a received sequence number refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Receipt {
    /// The first reply to a datagram that was still open.
    Accepted,
    /// A duplicate, or a reply to a datagram already declared lost.
    Stale,
    /// No datagram with this number was ever sent.
    Unknown,
}

/// Per-core UDP loss tracker.
///
/// Sequence numbers are consecutive, so open datagrams live in a queue indexed
/// by sequence number. All operations are O(1) amortised.
#[derive(Debug, Default)]
pub struct LossTracker {
    /// Sequence number of the front of `window`.
    base: u64,
    window: VecDeque<State>,
    /// Counters since the last `take_deltas`.
    deltas: PacketCounterDeltas,
}

impl LossTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserve the sequence number for the next datagram.
    pub fn reserve(&mut self) -> u64 {
        self.window.push_back(State::Unsent);
        self.base + self.window.len() as u64 - 1
    }

    /// The datagram was sent.
    pub fn on_sent(&mut self, seq: u64, expects_reply: bool) {
        self.deltas.sent += 1;
        // The reply may have been processed before the completed send was.
        if let Some(state @ State::Unsent) = self.state(seq) {
            *state = if expects_reply {
                State::Waiting
            } else {
                State::Optional
            };
            self.trim();
        }
    }

    /// A reply carrying `seq` arrived.
    pub fn on_receive(&mut self, seq: u64) -> Receipt {
        if seq >= self.base + self.window.len() as u64 {
            return Receipt::Unknown;
        }
        match self.state(seq) {
            Some(state) if *state != State::Resolved => {
                *state = State::Resolved;
                self.deltas.received += 1;
                self.trim();
                Receipt::Accepted
            }
            _ => Receipt::Stale,
        }
    }

    /// Stop waiting for a reply. The datagram is lost if it was sent and not
    /// answered; otherwise this has no effect on the counters.
    pub fn give_up(&mut self, seq: u64) {
        if let Some(state) = self.state(seq) {
            if *state == State::Waiting {
                self.deltas.lost += 1;
            }
            if let Some(state) = self.state(seq) {
                *state = State::Resolved;
            }
            self.trim();
        }
    }

    /// Stop waiting for a reply before it can be said to be lost.
    pub fn give_up_early(&mut self, seq: u64) {
        if let Some(state) = self.state(seq) {
            if std::mem::replace(state, State::Resolved) == State::Waiting {
                self.deltas.given_up += 1;
            }
            self.trim();
        }
    }

    /// Declare every datagram still waiting for a reply lost.
    pub fn flush(&mut self) {
        for state in &mut self.window {
            if *state == State::Waiting {
                *state = State::Resolved;
                self.deltas.lost += 1;
            }
        }
        self.trim();
    }

    /// Ignore what becomes of the datagrams sent so far.
    pub fn forget(&mut self) {
        for state in &mut self.window {
            if matches!(state, State::Waiting | State::Optional) {
                *state = State::Resolved;
            }
        }
        self.trim();
    }

    /// Counters since the last call.
    pub fn take_deltas(&mut self) -> PacketCounterDeltas {
        std::mem::take(&mut self.deltas)
    }

    fn state(&mut self, seq: u64) -> Option<&mut State> {
        let index = usize::try_from(seq.checked_sub(self.base)?).ok()?;
        self.window.get_mut(index)
    }

    /// Forget the oldest datagrams that need no further attention.
    fn trim(&mut self) {
        while match self.window.front() {
            Some(State::Resolved) => true,
            Some(State::Optional) => self.window.len() > OPTIONAL_WINDOW,
            Some(State::Unsent | State::Waiting) | None => false,
        } {
            self.window.pop_front();
            self.base += 1;
        }
    }
}

/// Packet counter source backed by the loss tracker.
///
/// Shared between the executor (which reports sends and replies) and the
/// metrics collector (which reads the counters at each snapshot).
#[derive(Default)]
pub struct UdpPacketSource {
    pub(crate) tracker: Rc<RefCell<LossTracker>>,
    /// Counts the replies that belong to no request.
    pub(crate) surplus_replies: Rc<Cell<u64>>,
}

fn warn_surplus() {
    static WARNED: Once = Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            "got more UDP replies than there were requests; duplicates can be mistaken for the \
             reply to another request and hide packet loss. --udp-matching sequenced tells them \
             apart, if the server returns what it was sent"
        );
    });
}

impl PacketCounterSource for UdpPacketSource {
    fn take_packet_deltas(&self) -> PacketCounterDeltas {
        let surplus = self.surplus_replies.take();
        if surplus > 0 {
            warn_surplus();
        }
        PacketCounterDeltas {
            surplus,
            ..self.tracker.borrow_mut().take_deltas()
        }
    }

    fn flush_outstanding(&self) {
        self.tracker.borrow_mut().flush();
    }

    fn forget_outstanding(&self) {
        self.tracker.borrow_mut().forget();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(t: &mut LossTracker) -> u64 {
        let seq = t.reserve();
        t.on_sent(seq, true);
        seq
    }

    /// `(sent, received, lost)` since the last call.
    fn counts(t: &mut LossTracker) -> (u64, u64, u64) {
        let d = t.take_deltas();
        (d.sent, d.received, d.lost)
    }

    #[test]
    fn no_loss_sequential() {
        let mut t = LossTracker::new();
        for _ in 0..100 {
            let seq = send(&mut t);
            assert_eq!(t.on_receive(seq), Receipt::Accepted);
        }
        assert_eq!(counts(&mut t), (100, 100, 0));
        assert!(t.window.is_empty());
    }

    #[test]
    fn total_loss_is_reported_without_any_reply() {
        let mut t = LossTracker::new();
        for _ in 0..10_000 {
            send(&mut t);
        }
        for seq in 0..6_000 {
            t.give_up(seq);
        }
        assert_eq!(counts(&mut t), (10_000, 0, 6_000));
        t.flush();
        assert_eq!(counts(&mut t), (0, 0, 4_000));
        t.flush();
        assert_eq!(counts(&mut t), (0, 0, 0));
    }

    #[test]
    fn forgotten_datagrams_do_not_count_whatever_becomes_of_them() {
        let mut t = LossTracker::new();
        for _ in 0..3 {
            send(&mut t);
        }
        let optional = t.reserve();
        t.on_sent(optional, false);
        let unsent = t.reserve();
        t.take_deltas();

        t.forget();
        t.give_up(0);
        assert_eq!(t.on_receive(1), Receipt::Stale);
        assert_eq!(t.on_receive(optional), Receipt::Stale);
        t.flush();
        assert_eq!(counts(&mut t), (0, 0, 0));

        t.on_sent(unsent, true);
        t.flush();
        assert_eq!(counts(&mut t), (1, 0, 1));
    }

    #[test]
    fn unknown_sequence_numbers_change_nothing() {
        let mut t = LossTracker::new();
        assert_eq!(t.on_receive(0), Receipt::Unknown);
        send(&mut t);
        assert_eq!(t.on_receive(1), Receipt::Unknown);
        assert_eq!(t.on_receive(1 << 40), Receipt::Unknown);
        assert_eq!(t.on_receive(u64::MAX), Receipt::Unknown);
        t.on_receive(0);
        for _ in 0..100 {
            let seq = send(&mut t);
            t.on_receive(seq);
        }
        assert_eq!(counts(&mut t), (101, 101, 0));
    }

    #[test]
    fn duplicate_response_not_double_counted() {
        let mut t = LossTracker::new();
        send(&mut t); // keeps the window open
        let seq = send(&mut t);
        t.on_receive(seq);
        assert_eq!(t.on_receive(seq), Receipt::Stale);
        t.on_receive(0);
        assert_eq!(t.on_receive(seq), Receipt::Stale); // behind the window
        assert_eq!(counts(&mut t), (2, 2, 0));
    }

    #[test]
    fn late_reply_does_not_undo_loss() {
        let mut t = LossTracker::new();
        let seq = send(&mut t);
        t.give_up(seq);
        assert_eq!(t.on_receive(seq), Receipt::Stale);
        assert_eq!(counts(&mut t), (1, 0, 1));
    }

    #[test]
    fn giving_up_on_an_answered_datagram_is_not_loss() {
        let mut t = LossTracker::new();
        let seq = send(&mut t);
        t.on_receive(seq);
        t.give_up(seq);
        assert_eq!(counts(&mut t), (1, 1, 0));
    }

    #[test]
    fn datagram_given_up_early_is_neither_answered_nor_lost() {
        let mut t = LossTracker::new();
        let seq = send(&mut t);
        t.give_up_early(seq);
        t.give_up(seq);
        assert_eq!(t.on_receive(seq), Receipt::Stale);
        t.flush();
        assert_eq!(t.deltas.given_up, 1);
        assert_eq!(counts(&mut t), (1, 0, 0));
        assert!(t.window.is_empty());
    }

    #[test]
    fn datagram_that_was_never_sent_is_not_lost() {
        let mut t = LossTracker::new();
        let seq = t.reserve();
        t.give_up(seq);
        t.flush();
        assert_eq!(counts(&mut t), (0, 0, 0));
    }

    #[test]
    fn reply_may_overtake_the_send_completion() {
        let mut t = LossTracker::new();
        let seq = t.reserve();
        assert_eq!(t.on_receive(seq), Receipt::Accepted);
        t.on_sent(seq, true);
        t.flush();
        assert_eq!(counts(&mut t), (1, 1, 0));
    }

    #[test]
    fn datagrams_without_expectation_are_never_lost() {
        let mut t = LossTracker::new();
        for _ in 0..OPTIONAL_WINDOW * 3 {
            let seq = t.reserve();
            t.on_sent(seq, false);
        }
        assert_eq!(t.window.len(), OPTIONAL_WINDOW);
        let recent = t.base + 1;
        assert_eq!(t.on_receive(recent), Receipt::Accepted);
        t.flush();
        assert_eq!(counts(&mut t), (OPTIONAL_WINDOW as u64 * 3, 1, 0));
    }

    #[test]
    fn reordered_replies() {
        let mut t = LossTracker::new();
        for _ in 0..10 {
            send(&mut t);
        }
        for seq in (0..10).rev() {
            assert_eq!(t.on_receive(seq), Receipt::Accepted);
        }
        assert_eq!(counts(&mut t), (10, 10, 0));
    }

    #[test]
    fn deltas_are_incremental() {
        let mut t = LossTracker::new();
        for n in [50, 30] {
            for _ in 0..n {
                let seq = send(&mut t);
                t.on_receive(seq);
            }
            assert_eq!(counts(&mut t), (n, n, 0));
        }
    }

    #[test]
    fn loss_rate_under_sustained_load() {
        let mut t = LossTracker::new();
        // 1% loss, detected 1000 datagrams later.
        let total = 10_000;
        for i in 0..total {
            let seq = send(&mut t);
            if i % 100 != 50 {
                t.on_receive(seq);
            }
            if i >= 1000 {
                t.give_up(i - 1000);
            }
        }
        t.flush();
        assert_eq!(counts(&mut t), (total, total - 100, 100));
        assert!(t.window.is_empty());
    }
}
