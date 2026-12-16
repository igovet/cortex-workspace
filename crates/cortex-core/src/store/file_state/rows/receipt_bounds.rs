//! Bounded conservative indexes used by the direct settlement reader.
use std::{
    collections::BTreeSet,
    hash::{DefaultHasher, Hash, Hasher},
};

const FILTER_WORDS: usize = 1 << 14;
const RETAINED_ROW_IDS: usize = 64;

/// An evicted or deleted value can cause a false positive, which only makes
/// the caller use its exact SQL transaction. Negative results are exact.
#[derive(Default)]
pub(super) struct Seen(Vec<u64>);

impl Seen {
    fn bits(value: &str) -> impl Iterator<Item = (usize, u64)> {
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        let hash = hasher.finish();
        let stride = (hash >> 32) | 1;
        (0..4).map(move |i| {
            let bit = hash.wrapping_add(i * stride) as usize & (FILTER_WORDS * 64 - 1);
            (bit / 64, 1 << (bit % 64))
        })
    }

    pub(super) fn insert(&mut self, value: &str) {
        self.0.resize(FILTER_WORDS, 0);
        for (word, mask) in Self::bits(value) {
            self.0[word] |= mask;
        }
    }

    pub(super) fn might_contain(&self, value: &str) -> bool {
        !self.0.is_empty() && Self::bits(value).all(|(word, mask)| self.0[word] & mask != 0)
    }
}

/// Keep exact largest live rowids when possible. A deletion can uncover a
/// previously omitted row; then surface uncertainty before allocating.
#[derive(Default)]
pub(super) struct HighestKeys {
    live: BTreeSet<i64>,
    omitted: Option<i64>,
}

impl HighestKeys {
    pub(super) fn insert(&mut self, key: i64) {
        self.live.insert(key);
        if self.live.len() > RETAINED_ROW_IDS {
            let key = self.live.pop_first().expect("over capacity");
            self.omitted = Some(self.omitted.map_or(key, |previous| previous.max(key)));
        }
    }

    pub(super) fn remove(&mut self, key: i64) {
        self.live.remove(&key);
    }

    pub(super) fn largest(&self) -> Option<Option<i64>> {
        let largest = self.live.last().copied();
        match self.omitted {
            Some(omitted) if largest.is_none_or(|key| key < omitted) => None,
            _ => Some(largest),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleted_maximum_requires_live_evidence() {
        let mut keys = HighestKeys::default();
        for key in 1..=100 {
            keys.insert(key);
        }
        assert_eq!(keys.largest(), Some(Some(100)));
        for key in 38..=100 {
            keys.remove(key);
        }
        assert_eq!(keys.largest(), Some(Some(37)));
        keys.remove(37);
        assert_eq!(keys.largest(), None);
        keys.insert(101);
        assert_eq!(keys.largest(), Some(Some(101)));
    }
}
