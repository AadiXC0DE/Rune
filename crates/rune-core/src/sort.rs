//! Sorting that is compiled once.
//!
//! The standard library's sort is written out again for every type and every
//! comparison, about 4 KB each time. These sort a list of positions, for which
//! one copy is enough, and then move the items to their places. Use them where a
//! list is of a type of its own; a list of strings or numbers shares a copy of
//! the standard sort already.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

/// Sorts by a comparison, keeping equal items in the order they had.
pub fn by<T>(items: &mut [T], mut compare: impl FnMut(&T, &T) -> Ordering) {
    let mut order: Vec<usize> = (0..items.len()).collect();
    positions(&mut order, &mut |left, right| {
        compare(&items[left], &items[right])
    });
    // `order[at]` is where the item that belongs at `at` stands. Each loop follows
    // one ring of items that take each other's places, so an item moves once.
    for start in 0..order.len() {
        let mut at = start;
        loop {
            let from = std::mem::replace(&mut order[at], at);
            if from == start {
                break;
            }
            items.swap(at, from);
            at = from;
        }
    }
}

/// Sorts by a key, keeping items with equal keys in the order they had.
pub fn by_key<T, K: Ord>(items: &mut [T], key: impl Fn(&T) -> K) {
    by(items, |left, right| key(left).cmp(&key(right)));
}

/// Builds a map by putting in one pair after the other. `collect` sorts the
/// pairs first, which pays off for many thousands of them only.
pub fn map<K: Ord, V>(pairs: impl IntoIterator<Item = (K, V)>) -> BTreeMap<K, V> {
    let mut map = BTreeMap::new();
    map.extend(pairs);
    map
}

/// Builds a set as [`map`] builds a map.
pub fn set<K: Ord>(items: impl IntoIterator<Item = K>) -> BTreeSet<K> {
    let mut set = BTreeSet::new();
    set.extend(items);
    set
}

/// The one copy: neither the items nor the comparison are part of its type.
fn positions(order: &mut [usize], compare: &mut dyn FnMut(usize, usize) -> Ordering) {
    order.sort_by(|left, right| compare(*left, *right));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_as_the_standard_library_does() {
        let mut state = 7_u32;
        for length in [0, 1, 2, 3, 5, 20, 21, 64, 500] {
            for distinct in [1, 3, 1000] {
                let items: Vec<(u32, String)> = (0..length)
                    .map(|at| {
                        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        (state / 65_536 % distinct, format!("item {at}"))
                    })
                    .collect();
                let mut expected = items.clone();
                expected.sort_by_key(|item| item.0);
                let mut sorted = items.clone();
                by_key(&mut sorted, |item| item.0);
                assert_eq!(sorted, expected, "{length} items, {distinct} keys");

                // Equal items keep their order, also when the comparison is turned round.
                let mut expected = items.clone();
                expected.sort_by_key(|item| std::cmp::Reverse(item.0));
                let mut sorted = items;
                by(&mut sorted, |left, right| right.0.cmp(&left.0));
                assert_eq!(sorted, expected, "{length} items, {distinct} keys");
            }
        }
    }

    #[test]
    fn a_map_keeps_the_last_of_two_equal_keys_as_collect_does() {
        let pairs = [(3, 'a'), (1, 'b'), (3, 'c'), (2, 'd')];
        assert_eq!(map(pairs), pairs.into_iter().collect());
        assert_eq!(set([3, 1, 3, 2]), BTreeSet::from([1, 2, 3]));
    }
}
