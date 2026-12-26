//! Tests in an order, each of which is found by its ID without a look at the others. A
//! leader can have tens of thousands, and answers nobody while it searches them.

use std::collections::{BTreeMap, HashMap};

use crate::test_info::TestId;

/// One `T` for each test, in the order of `K`.
pub(crate) struct TestsById<K, T> {
    in_order: BTreeMap<K, T>,
    places: HashMap<TestId, K>,
}

impl<K: Ord + Clone, T> TestsById<K, T> {
    pub fn new() -> Self {
        Self {
            in_order: BTreeMap::new(),
            places: HashMap::new(),
        }
    }

    /// Add a test that is not there yet, at a place that no other one has.
    pub fn insert(&mut self, id: TestId, place: K, test: T) {
        let before = self.places.insert(id, place.clone());
        debug_assert!(before.is_none());
        let before = self.in_order.insert(place, test);
        debug_assert!(before.is_none());
    }

    pub fn get(&self, id: &TestId) -> Option<&T> {
        self.in_order.get(self.places.get(id)?)
    }

    pub fn at(&self, place: &K) -> Option<&T> {
        self.in_order.get(place)
    }

    pub fn get_mut(&mut self, id: &TestId) -> Option<&mut T> {
        self.in_order.get_mut(self.places.get(id)?)
    }

    pub fn remove(&mut self, id: &TestId) -> Option<T> {
        self.in_order.remove(&self.places.remove(id)?)
    }

    pub fn first(&self) -> Option<&T> {
        Some(self.in_order.first_key_value()?.1)
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.in_order.values()
    }
}
