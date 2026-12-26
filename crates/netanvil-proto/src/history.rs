//! A whole test in bounded memory.

use std::collections::VecDeque;
use std::ops::Deref;

/// Moments of a test, oldest first. When there are too many, a quarter of them stays
/// as it is, and from those before, one is kept for each stretch of the same length.
/// So the beginning of a long test is still there, but not in every detail.
#[derive(Debug, Clone)]
pub struct History<T> {
    moments: VecDeque<T>,
    /// How many were added before each of them.
    positions: VecDeque<u64>,
    added: u64,
    most: usize,
}

impl<T> History<T> {
    pub fn new(most: usize) -> Self {
        Self {
            moments: VecDeque::new(),
            positions: VecDeque::new(),
            added: 0,
            most: most.max(8),
        }
    }

    /// Add the latest one. If only one of several can be kept, it is that with the
    /// highest `weight`, and of equals the first.
    pub fn push<W: Ord>(&mut self, moment: T, weight: impl Fn(&T) -> W) {
        self.moments.push_back(moment);
        self.positions.push_back(self.added);
        self.added += 1;
        if self.moments.len() > self.most {
            self.thin_out(weight);
        }
    }

    fn thin_out<W: Ord>(&mut self, weight: impl Fn(&T) -> W) {
        let recent = self.most / 4;
        let begin_of_recent = self.added - recent as u64;
        // The lengths are powers of two, so that later stretches consist of whole
        // earlier ones.
        let mut length = 1;
        while begin_of_recent.div_ceil(length) > self.most as u64 / 2 {
            length *= 2;
        }
        let mut moments: VecDeque<T> = VecDeque::with_capacity(self.most + 1);
        let mut positions = VecDeque::with_capacity(self.most + 1);
        let all = self.moments.drain(..).zip(self.positions.drain(..));
        for (moment, position) in all {
            let is_old = position < begin_of_recent;
            let same_stretch = |last: &u64| last / length == position / length;
            if is_old && positions.back().is_some_and(same_stretch) {
                let last = moments.back_mut().expect("as many as positions");
                if weight(&moment) > weight(last) {
                    *last = moment;
                }
            } else {
                moments.push_back(moment);
                positions.push_back(position);
            }
        }
        (self.moments, self.positions) = (moments, positions);
    }

    /// Take back the latest one.
    pub fn pop(&mut self) -> Option<T> {
        self.positions.pop_back()?;
        self.added -= 1;
        self.moments.pop_back()
    }

    pub fn iter_mut(&mut self) -> impl DoubleEndedIterator<Item = &mut T> {
        self.moments.iter_mut()
    }
}

impl<T> Deref for History<T> {
    type Target = VecDeque<T>;

    fn deref(&self) -> &VecDeque<T> {
        &self.moments
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_test_is_kept_from_its_beginning_to_its_end() {
        let mut history = History::new(1_000);
        let mut longest = 0;
        for second in 0..100_000_u32 {
            // Something that must not be forgotten.
            let is_odd = second == 1_234;
            history.push((second, is_odd), |moment| moment.1);
            longest = longest.max(history.len());
        }
        assert_eq!(longest, 1_000);
        assert!(history.len() >= 500, "{}", history.len());
        let seconds: Vec<_> = history.iter().map(|m| m.0).collect();
        assert_eq!((seconds[0], *seconds.last().unwrap()), (0, 99_999));
        assert!(history.contains(&(1_234, true)));
        // The latest are complete, and nowhere is a large gap.
        assert!(seconds
            .iter()
            .rev()
            .take(250)
            .copied()
            .eq((99_750..100_000).rev()));
        let gaps = seconds.windows(2).map(|w| w[1] - w[0]);
        assert!(gaps.max().unwrap() <= 2 * 100_000 / 250, "{seconds:?}");
    }

    #[test]
    fn a_short_test_is_kept_as_it_is() {
        let mut history = History::new(1_000);
        (0..1_000).for_each(|n| history.push(n, |_| 0));
        assert!(history.iter().copied().eq(0..1_000));
    }

    #[test]
    fn what_is_taken_back_leaves_no_gap() {
        let (mut history, mut other) = (History::new(100), History::new(100));
        for n in 0..1_000 {
            other.push(n, |_| 0);
            history.push(-1, |_| 0);
            assert_eq!(history.pop(), Some(-1));
            history.push(n, |_| 0);
        }
        assert_eq!(*history, *other);
        assert_eq!(History::<u8>::new(8).pop(), None);
    }
}
