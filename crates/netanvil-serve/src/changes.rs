//! How many changes one person can make.
//!
//! Each of them has a line in the [audit log](crate::Audit), whatever else it costs. Without
//! a limit, a mistake in a program could fill the disk with these.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

use crate::access::Person;
use crate::Service;

#[derive(Default)]
pub(crate) struct Changes(Mutex<HashMap<Maker, Made>>);

/// Whose changes are counted together. Those that end something, a test or the hold of its
/// rate, are counted for themselves, as they go on when the others are refused.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Maker {
    pub person: Person,
    pub ends: bool,
}

#[derive(Default)]
struct Made {
    /// Within the last [`Service::CHANGES_PERIOD`], oldest first.
    times: VecDeque<Instant>,
    /// When the log has said that there are too many.
    told: Option<Instant>,
}

/// There have been too many.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TooMany {
    /// When there is room again.
    pub wait: Duration,
    /// The log has not said so for a while.
    pub is_news: bool,
}

impl Changes {
    /// Somebody wants to change something, after `most` changes at most.
    pub fn begin(&self, maker: &Maker, most: usize, now: Instant) -> Result<(), TooMany> {
        let mut all = self.0.lock().unwrap();
        let is_recent = |time: &Instant| now.duration_since(*time) < Service::CHANGES_PERIOD;
        // Nobody is remembered for good.
        all.retain(|_, made| made.times.back().is_some_and(is_recent));
        let made = all.entry(maker.clone()).or_default();
        let old = made.times.partition_point(|time| !is_recent(time));
        made.times.drain(..old);
        if made.times.len() < most {
            made.times.push_back(now);
            return Ok(());
        }
        let is_news = !made.told.as_ref().is_some_and(is_recent);
        if is_news {
            made.told = Some(now);
        }
        let first = made.times.front();
        let since = first.map_or(Duration::ZERO, |first| now.duration_since(*first));
        let wait = Service::CHANGES_PERIOD - since;
        Err(TooMany { wait, is_news })
    }

    /// What has [begun](Self::begin) then has changed nothing.
    pub fn undo(&self, maker: &Maker, began: Instant) {
        let mut all = self.0.lock().unwrap();
        let Some(made) = all.get_mut(maker) else {
            return;
        };
        if let Some(at) = made.times.iter().rposition(|time| *time == began) {
            made.times.remove(at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn maker(name: &str) -> Maker {
        Maker {
            person: Person::Named(name.parse().unwrap()),
            ends: false,
        }
    }

    #[test]
    fn a_person_has_a_number_of_changes_in_any_minute() {
        let (changes, ann) = (Changes::default(), maker("ann"));
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        assert_eq!(changes.begin(&ann, 2, at(0)), Ok(()));
        assert_eq!(changes.begin(&ann, 2, at(20)), Ok(()));
        let too_many = |wait, is_news| {
            Err(TooMany {
                wait: Duration::from_secs(wait),
                is_news,
            })
        };
        assert_eq!(changes.begin(&ann, 2, at(50)), too_many(10, true));
        assert_eq!(changes.begin(&ann, 2, at(59)), too_many(1, false));
        // Each one makes room when it is a minute old.
        assert_eq!(changes.begin(&ann, 2, at(60)), Ok(()));
        assert_eq!(changes.begin(&ann, 2, at(79)), too_many(1, false));
        assert_eq!(changes.begin(&ann, 2, at(80)), Ok(()));
        assert_eq!(changes.begin(&ann, 2, at(115)), too_many(5, true));

        // Others have their own.
        assert_eq!(changes.begin(&maker("bob"), 2, at(115)), Ok(()));
        let ends = Maker {
            ends: true,
            ..ann.clone()
        };
        assert_eq!(changes.begin(&ends, 2, at(115)), Ok(()));
        // And are forgotten.
        assert_eq!(changes.begin(&ann, 2, at(300)), Ok(()));
        assert_eq!(changes.0.lock().unwrap().len(), 1);
    }

    #[test]
    fn what_has_changed_nothing_does_not_count() {
        let (changes, ann) = (Changes::default(), maker("ann"));
        let start = Instant::now();
        for i in 0..100 {
            let now = start + Duration::from_millis(i);
            assert_eq!(changes.begin(&ann, 1, now), Ok(()));
            changes.undo(&ann, now);
        }
        assert_eq!(changes.begin(&ann, 1, start), Ok(()));
        // Somebody else, or one that is not known.
        changes.undo(&maker("bob"), start);
        changes.undo(&ann, start + Duration::from_secs(1));
        assert!(changes.begin(&ann, 1, start).is_err());
    }
}
