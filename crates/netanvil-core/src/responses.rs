//! Results that wait for the generator's `on_response`.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use netanvil_types::ExecutionResult;

/// Many small results, as they are handled one by one.
const MAX_WAITING: usize = 1024;

/// A queue between the request tasks of a worker and its generator. It is
/// limited in number and in bytes, to bound memory if the generator is slower
/// than the target or many responses arrive at once.
pub(crate) struct Responses {
    waiting: RefCell<VecDeque<ExecutionResult>>,
    /// Bodies and headers of all that wait.
    bytes: Cell<usize>,
    max_bytes: usize,
    /// How many the generator will never see because of each limit.
    over_number: Cell<u64>,
    over_bytes: Cell<u64>,
    core_id: usize,
}

impl Responses {
    pub fn new(max_bytes: usize, core_id: usize) -> Self {
        Self {
            waiting: RefCell::default(),
            bytes: Cell::new(0),
            max_bytes,
            over_number: Cell::new(0),
            over_bytes: Cell::new(0),
            core_id,
        }
    }

    /// Queue a result, or drop it if there is no room. The first always has
    /// some, or one that is larger than the limit would never arrive.
    pub fn push(&self, result: ExecutionResult) {
        let mut waiting = self.waiting.borrow_mut();
        let bytes = self.bytes.get() + size(&result);
        if waiting.is_empty() || (waiting.len() < MAX_WAITING && bytes <= self.max_bytes) {
            self.bytes.set(bytes);
            waiting.push_back(result);
            return;
        }
        // The first of each kind. The total follows at the end.
        let is_first = |dropped: &Cell<u64>| dropped.replace(dropped.get() + 1) == 0;
        if waiting.len() == MAX_WAITING {
            if is_first(&self.over_number) {
                tracing::warn!(
                    core_id = self.core_id,
                    "{MAX_WAITING} responses wait for the plugin, so on_response does not see \
                     all of them"
                );
            }
        } else if is_first(&self.over_bytes) {
            tracing::warn!(
                core_id = self.core_id,
                "responses that wait for the plugin can take at most {} MiB, so on_response does \
                 not see all of them; a larger --plugin-memory makes room for more",
                self.max_bytes >> 20
            );
        }
    }

    pub fn pop(&self) -> Option<ExecutionResult> {
        let result = self.waiting.borrow_mut().pop_front()?;
        self.bytes.set(self.bytes.get() - size(&result));
        Some(result)
    }

    /// How many the generator has not seen. For the end of the test.
    pub fn report_dropped(&self) {
        let over_bytes = self.over_bytes.get();
        let dropped = self.over_number.get() + over_bytes;
        if dropped == 0 {
            return;
        }
        let remedy = match over_bytes {
            0 => String::new(),
            n => format!("; {n} of them would have needed a larger --plugin-memory"),
        };
        tracing::warn!(
            core_id = self.core_id,
            "{dropped} responses did not reach on_response of the plugin, \
             because too many were waiting{remedy}"
        );
    }
}

fn size(result: &ExecutionResult) -> usize {
    let headers = result.response_headers.iter().flatten();
    let headers: usize = headers.map(|(name, value)| name.len() + value.len()).sum();
    headers + result.response_body.as_ref().map_or(0, |body| body.len())
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn result(request_id: u64, body: usize) -> ExecutionResult {
        let now = Instant::now();
        ExecutionResult {
            request_id,
            intended_time: now,
            sent_time: now,
            actual_time: now,
            dispatch_time: now,
            timing: Default::default(),
            status: None,
            bytes_sent: 0,
            bytes_received: 0,
            response_size: 0,
            error: None,
            response_headers: Some(vec![("name".into(), "value".into())]),
            response_body: Some(vec![0; body].into()),
        }
    }

    /// Because of the number, and of the bytes.
    fn dropped(responses: &Responses) -> (u64, u64) {
        (responses.over_number.get(), responses.over_bytes.get())
    }

    fn take(responses: &Responses) -> Vec<u64> {
        std::iter::from_fn(|| responses.pop().map(|r| r.request_id)).collect()
    }

    #[test]
    fn bytes_are_limited() {
        let responses = Responses::new(1000, 0);
        // With 9 bytes of headers each.
        for (id, body) in [(0, 491), (1, 492), (2, 491), (3, 0)] {
            responses.push(result(id, body));
        }
        assert_eq!(take(&responses), [0, 2]);
        assert_eq!(dropped(&responses), (0, 2));

        // What was taken makes room, also for more than the first, which always
        // has some.
        responses.push(result(4, 400));
        responses.push(result(5, 500));
        assert_eq!(take(&responses), [4, 5]);
        assert_eq!(dropped(&responses), (0, 2));
    }

    #[test]
    fn a_single_response_always_fits() {
        let responses = Responses::new(1000, 0);
        for id in 0..2 {
            responses.push(result(id, 5000));
            responses.push(result(9, 0));
            assert_eq!(take(&responses), [id]);
        }
        assert_eq!(dropped(&responses), (0, 2));
    }

    #[test]
    fn the_number_is_limited() {
        let responses = Responses::new(usize::MAX, 0);
        for id in 0..MAX_WAITING as u64 + 5 {
            responses.push(result(id, 1));
        }
        assert_eq!(take(&responses).len(), MAX_WAITING);
        assert_eq!(dropped(&responses), (5, 0));
    }
}
