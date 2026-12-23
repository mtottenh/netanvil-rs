//! Reusable I/O buffers.

use std::cell::RefCell;

/// Per-core cache of byte buffers of one capacity.
///
/// compio takes ownership of a buffer for the duration of an operation, so
/// concurrent operations each need their own. The cache keeps them between
/// operations instead of allocating (and zeroing) one per operation. A buffer
/// lost to a cancelled operation is replaced on demand.
pub struct BufferCache {
    free: RefCell<Vec<Vec<u8>>>,
    capacity: usize,
}

/// Buffers kept for reuse. More than this many may be in use at once.
const MAX_CACHED: usize = 256;

impl BufferCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            free: RefCell::new(Vec::new()),
            capacity,
        }
    }

    /// An empty buffer with at least the configured capacity.
    pub fn take(&self) -> Vec<u8> {
        self.free
            .borrow_mut()
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(self.capacity))
    }

    pub fn give(&self, mut buf: Vec<u8>) {
        let mut free = self.free.borrow_mut();
        if free.len() < MAX_CACHED && buf.capacity() >= self.capacity {
            buf.clear();
            free.push(buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_are_reused_and_come_back_empty() {
        let cache = BufferCache::new(1024);
        let mut buf = cache.take();
        assert!(buf.capacity() >= 1024);
        buf.extend_from_slice(b"stale");
        let ptr = buf.as_ptr();
        cache.give(buf);

        let again = cache.take();
        assert_eq!(again.as_ptr(), ptr);
        assert!(again.is_empty());
    }
}
