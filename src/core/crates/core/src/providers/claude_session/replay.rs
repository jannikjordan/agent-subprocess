use std::collections::{HashSet, VecDeque};
use std::hash::Hash;

/// Retain exact replay evidence independently of active requests.
pub(super) struct ReplayWindow<T, const LIMIT: usize> {
    ids: HashSet<T>,
    order: VecDeque<T>,
}

impl<T, const LIMIT: usize> Default for ReplayWindow<T, LIMIT> {
    fn default() -> Self {
        Self {
            ids: HashSet::new(),
            order: VecDeque::new(),
        }
    }
}

impl<T: Clone + Eq + Hash, const LIMIT: usize> ReplayWindow<T, LIMIT> {
    pub(super) fn clear(&mut self) {
        self.ids.clear();
        self.order.clear();
    }

    pub(super) fn contains<Q: Eq + Hash + ?Sized>(&self, id: &Q) -> bool
    where
        T: std::borrow::Borrow<Q>,
    {
        self.ids.contains(id)
    }

    pub(super) fn insert(&mut self, id: T) -> bool {
        if !self.ids.insert(id.clone()) {
            return false;
        }
        if self.order.len() == LIMIT {
            self.ids
                .remove(&self.order.pop_front().expect("full replay window"));
        }
        self.order.push_back(id);
        true
    }
}
