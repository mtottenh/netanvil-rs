//! Counting queries that got no response.

use std::cell::Cell;
use std::rc::Rc;

use netanvil_types::{PacketCounterDeltas, PacketCounterSource};

/// Counts the UDP queries of one core and what became of them.
#[derive(Default)]
pub struct QueryCounter {
    /// Since the last snapshot.
    deltas: Cell<PacketCounterDeltas>,
    /// Queries of the current generation that wait for a response.
    waiting: Cell<u64>,
    /// Queries of earlier generations are settled and do not count any more.
    generation: Cell<u64>,
}

impl QueryCounter {
    /// Count a query that was just sent. It is lost if the returned value is
    /// dropped without a response, which covers timeouts, a server port that
    /// is closed, and cancellation.
    pub fn sent(&self) -> SentQuery<'_> {
        self.count(|d| d.sent += 1);
        self.waiting.set(self.waiting.get() + 1);
        SentQuery {
            counter: self,
            generation: self.generation.get(),
        }
    }

    fn count(&self, change: impl FnOnce(&mut PacketCounterDeltas)) {
        let mut deltas = self.deltas.get();
        change(&mut deltas);
        self.deltas.set(deltas);
    }

    /// Settle all waiting queries. Returns how many there were.
    fn settle(&self) -> u64 {
        self.generation.set(self.generation.get() + 1);
        self.waiting.take()
    }
}

/// A query that waits for its response.
pub struct SentQuery<'a> {
    counter: &'a QueryCounter,
    generation: u64,
}

impl SentQuery<'_> {
    pub fn answered(self) {
        self.end(|d| d.received += 1);
        std::mem::forget(self);
    }

    /// Stop waiting before the response can be said to be lost.
    pub fn given_up(self) {
        self.end(|d| d.given_up += 1);
        std::mem::forget(self);
    }

    fn end(&self, count: impl FnOnce(&mut PacketCounterDeltas)) {
        let counter = self.counter;
        if self.generation == counter.generation.get() {
            counter.waiting.set(counter.waiting.get() - 1);
            counter.count(count);
        }
    }
}

impl Drop for SentQuery<'_> {
    fn drop(&mut self) {
        self.end(|d| d.lost += 1);
    }
}

/// Gives the metrics collector access to the counts of an executor.
#[derive(Default)]
pub struct DnsPacketSource(pub(crate) Rc<QueryCounter>);

impl PacketCounterSource for DnsPacketSource {
    fn take_packet_deltas(&self) -> PacketCounterDeltas {
        self.0.deltas.take()
    }

    fn flush_outstanding(&self) {
        let lost = self.0.settle();
        self.0.count(|d| d.lost += lost);
    }

    fn forget_outstanding(&self) {
        self.0.settle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(sent, received, lost)` since the last call.
    fn counts(source: &DnsPacketSource) -> (u64, u64, u64) {
        let d = source.take_packet_deltas();
        (d.sent, d.received, d.lost)
    }

    #[test]
    fn every_query_counts_once() {
        let source = DnsPacketSource::default();
        source.0.sent().answered();
        drop(source.0.sent());
        let waiting = source.0.sent();
        assert_eq!(counts(&source), (3, 1, 1));
        source.0.sent().given_up();
        assert_eq!(source.0.deltas.get().given_up, 1);
        assert_eq!(counts(&source), (1, 0, 0));

        source.flush_outstanding();
        drop(waiting);
        source.flush_outstanding();
        assert_eq!(counts(&source), (0, 0, 1));
    }

    #[test]
    fn forgotten_queries_do_not_count() {
        let source = DnsPacketSource::default();
        let (early, late) = (source.0.sent(), source.0.sent());
        source.take_packet_deltas();
        source.forget_outstanding();
        early.answered();
        let _new = source.0.sent();
        drop(late);
        source.flush_outstanding();
        assert_eq!(counts(&source), (1, 0, 1));
    }
}
