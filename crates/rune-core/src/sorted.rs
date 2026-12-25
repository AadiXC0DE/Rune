//! Maps and sets for a few entries, compiled small.
//!
//! The standard library's tree is written out again for every type it holds,
//! 4 to 10 KB each time. These keep a plain list in the order of its keys and
//! look things up in it by halves, which is as fast for the sizes they are meant
//! for: settings, headers, open calls, the models of a session.
//!
//! An entry put in before others moves those after it. What grows with a
//! repository or a long session and does not arrive in order, such as the files
//! or the calls by their ids, belongs in a `BTreeMap`: 8,000 calls put in one by
//! one moved 380 MB.

use std::borrow::Borrow;
use std::fmt;
use std::marker::PhantomData;

use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde::ser::{Serialize, Serializer};

/// A map in the order of its keys.
#[derive(Clone, PartialEq, Eq)]
pub struct SortedMap<K, V> {
    entries: Vec<(K, V)>,
}

impl<K, V> SortedMap<K, V> {
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn iter(&self) -> Iter<'_, K, V> {
        Iter(self.entries.iter())
    }

    pub fn iter_mut(&mut self) -> impl DoubleEndedIterator<Item = (&K, &mut V)> {
        self.entries.iter_mut().map(|(key, value)| (&*key, value))
    }

    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &K> + ExactSizeIterator + Clone {
        self.entries.iter().map(|(key, _)| key)
    }

    pub fn values(&self) -> impl DoubleEndedIterator<Item = &V> + ExactSizeIterator + Clone {
        self.entries.iter().map(|(_, value)| value)
    }

    pub fn values_mut(&mut self) -> impl DoubleEndedIterator<Item = &mut V> {
        self.entries.iter_mut().map(|(_, value)| value)
    }

    pub fn into_keys(self) -> impl DoubleEndedIterator<Item = K> {
        self.entries.into_iter().map(|(key, _)| key)
    }

    pub fn into_values(self) -> impl DoubleEndedIterator<Item = V> {
        self.entries.into_iter().map(|(_, value)| value)
    }

    pub fn first_key_value(&self) -> Option<(&K, &V)> {
        self.iter().next()
    }

    pub fn last_key_value(&self) -> Option<(&K, &V)> {
        self.iter().next_back()
    }

    pub fn pop_first(&mut self) -> Option<(K, V)> {
        (!self.entries.is_empty()).then(|| self.entries.remove(0))
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&K, &mut V) -> bool) {
        self.entries.retain_mut(|(key, value)| keep(key, value));
    }
}

impl<K: Ord, V> SortedMap<K, V> {
    /// Where a key stands, or where it would go.
    fn position<Q: Ord + ?Sized>(&self, key: &Q) -> Result<usize, usize>
    where
        K: Borrow<Q>,
    {
        self.entries
            .binary_search_by(|(held, _)| held.borrow().cmp(key))
    }

    pub fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let at = self.position(key).ok()?;
        self.entries.get(at).map(|(_, value)| value)
    }

    /// The entry of a key, with the key as it is held.
    pub fn get_key_value<Q: Ord + ?Sized>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: Borrow<Q>,
    {
        let at = self.position(key).ok()?;
        self.entries.get(at).map(|(key, value)| (key, value))
    }

    pub fn get_mut<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        let at = self.position(key).ok()?;
        self.entries.get_mut(at).map(|(_, value)| value)
    }

    pub fn contains_key<Q: Ord + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.position(key).is_ok()
    }

    /// Sorts once, however many entries there are. Of two equal keys the last
    /// one counts.
    fn ordered(mut entries: Vec<(K, V)>) -> Self {
        if !entries.is_sorted_by(|left, right| left.0 < right.0) {
            crate::sort::by(&mut entries, |left, right| left.0.cmp(&right.0));
            entries.dedup_by(|later, kept| {
                let same = later.0 == kept.0;
                if same {
                    std::mem::swap(later, kept);
                }
                same
            });
        }
        Self { entries }
    }

    /// Puts a value in and returns the one it replaces.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        match self.position(&key) {
            Ok(at) => Some(std::mem::replace(&mut self.entries[at].1, value)),
            Err(at) => {
                self.entries.insert(at, (key, value));
                None
            }
        }
    }

    pub fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        let at = self.position(key).ok()?;
        Some(self.entries.remove(at).1)
    }

    /// The place of a key, to look at it and fill it in one step.
    pub fn entry(&mut self, key: K) -> Entry<'_, K, V> {
        Entry {
            at: self.position(&key),
            key,
            map: self,
        }
    }
}

/// The place of one key in a [`SortedMap`], filled or not.
#[derive(Debug)]
pub struct Entry<'a, K, V> {
    map: &'a mut SortedMap<K, V>,
    key: K,
    at: Result<usize, usize>,
}

impl<'a, K, V> Entry<'a, K, V> {
    #[must_use]
    pub fn and_modify(self, change: impl FnOnce(&mut V)) -> Self {
        if let Ok(at) = self.at {
            change(&mut self.map.entries[at].1);
        }
        self
    }

    pub fn or_insert_with(self, value: impl FnOnce() -> V) -> &'a mut V {
        let Self { map, key, at } = self;
        let at = at.unwrap_or_else(|at| {
            map.entries.insert(at, (key, value()));
            at
        });
        &mut map.entries[at].1
    }

    pub fn or_insert(self, value: V) -> &'a mut V {
        self.or_insert_with(|| value)
    }

    pub fn or_default(self) -> &'a mut V
    where
        V: Default,
    {
        self.or_insert_with(V::default)
    }
}

/// The entries of a [`SortedMap`], in order.
#[derive(Debug)]
pub struct Iter<'a, K, V>(std::slice::Iter<'a, (K, V)>);

impl<K, V> Clone for Iter<'_, K, V> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(key, value)| (key, value))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<K, V> DoubleEndedIterator for Iter<'_, K, V> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back().map(|(key, value)| (key, value))
    }
}

impl<K, V> ExactSizeIterator for Iter<'_, K, V> {}

impl<'a, K, V> IntoIterator for &'a SortedMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = Iter<'a, K, V>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<K, V> IntoIterator for SortedMap<K, V> {
    type Item = (K, V);
    type IntoIter = std::vec::IntoIter<(K, V)>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

impl<K: Ord, V> Extend<(K, V)> for SortedMap<K, V> {
    fn extend<I: IntoIterator<Item = (K, V)>>(&mut self, pairs: I) {
        for (key, value) in pairs {
            self.insert(key, value);
        }
    }
}

impl<K: Ord, V> FromIterator<(K, V)> for SortedMap<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(pairs: I) -> Self {
        Self::ordered(pairs.into_iter().collect())
    }
}

impl<K: Ord, V, const N: usize> From<[(K, V); N]> for SortedMap<K, V> {
    fn from(pairs: [(K, V); N]) -> Self {
        pairs.into_iter().collect()
    }
}

impl<K, V> Default for SortedMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for SortedMap<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self).finish()
    }
}

impl<K: Ord + Borrow<Q>, Q: Ord + ?Sized, V> std::ops::Index<&Q> for SortedMap<K, V> {
    type Output = V;

    fn index(&self, key: &Q) -> &V {
        // A key that is missing stops here, as it does in the standard map.
        &self.entries[self.position(key).unwrap_or(usize::MAX)].1
    }
}

impl<K: Serialize, V: Serialize> Serialize for SortedMap<K, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self)
    }
}

impl<'de, K: Deserialize<'de> + Ord, V: Deserialize<'de>> Deserialize<'de> for SortedMap<K, V> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entries<K, V>(PhantomData<(K, V)>);

        impl<'de, K: Deserialize<'de> + Ord, V: Deserialize<'de>> Visitor<'de> for Entries<K, V> {
            type Value = SortedMap<K, V>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(SortedMap::ordered(entries))
            }
        }

        deserializer.deserialize_map(Entries(PhantomData))
    }
}

/// A set in the order of its items.
#[derive(Clone, PartialEq, Eq)]
pub struct SortedSet<T> {
    items: Vec<T>,
}

impl<T> SortedSet<T> {
    pub const fn new() -> Self {
        Self { items: Vec::new() }
    }

    pub const fn len(&self) -> usize {
        self.items.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn iter(&self) -> std::slice::Iter<'_, T> {
        self.items.iter()
    }

    pub fn first(&self) -> Option<&T> {
        self.items.first()
    }

    pub fn last(&self) -> Option<&T> {
        self.items.last()
    }

    pub fn pop_first(&mut self) -> Option<T> {
        (!self.items.is_empty()).then(|| self.items.remove(0))
    }

    pub fn retain(&mut self, keep: impl FnMut(&T) -> bool) {
        self.items.retain(keep);
    }
}

impl<T: Ord> SortedSet<T> {
    fn position<Q: Ord + ?Sized>(&self, item: &Q) -> Result<usize, usize>
    where
        T: Borrow<Q>,
    {
        self.items.binary_search_by(|held| held.borrow().cmp(item))
    }

    pub fn contains<Q: Ord + ?Sized>(&self, item: &Q) -> bool
    where
        T: Borrow<Q>,
    {
        self.position(item).is_ok()
    }

    /// Puts an item in and says whether it is new.
    pub fn insert(&mut self, item: T) -> bool {
        let place = self.position(&item);
        if let Err(at) = place {
            self.items.insert(at, item);
        }
        place.is_err()
    }

    /// Takes an item out and says whether it was there.
    pub fn remove<Q: Ord + ?Sized>(&mut self, item: &Q) -> bool
    where
        T: Borrow<Q>,
    {
        let place = self.position(item);
        if let Ok(at) = place {
            self.items.remove(at);
        }
        place.is_ok()
    }

    fn ordered(mut items: Vec<T>) -> Self {
        if !items.is_sorted_by(|left, right| left < right) {
            crate::sort::by(&mut items, Ord::cmp);
            items.dedup();
        }
        Self { items }
    }
}

impl<T> IntoIterator for SortedSet<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter()
    }
}

impl<'a, T> IntoIterator for &'a SortedSet<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<T: Ord> Extend<T> for SortedSet<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, items: I) {
        for item in items {
            self.insert(item);
        }
    }
}

impl<T: Ord> FromIterator<T> for SortedSet<T> {
    fn from_iter<I: IntoIterator<Item = T>>(items: I) -> Self {
        Self::ordered(items.into_iter().collect())
    }
}

impl<T: Ord, const N: usize> From<[T; N]> for SortedSet<T> {
    fn from(items: [T; N]) -> Self {
        items.into_iter().collect()
    }
}

impl<T> Default for SortedSet<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: fmt::Debug> fmt::Debug for SortedSet<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self).finish()
    }
}

impl<T: Serialize> Serialize for SortedSet<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.items.serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de> + Ord> Deserialize<'de> for SortedSet<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::deserialize(deserializer).map(Self::ordered)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    /// Numbers that look thrown, the same in every run.
    fn thrown() -> impl Iterator<Item = u32> {
        let mut state = 7_u32;
        std::iter::repeat_with(move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state / 65_536
        })
    }

    fn same(sorted: &SortedMap<String, u32>, tree: &BTreeMap<String, u32>) {
        assert!(sorted.iter().eq(tree), "{sorted:?} and {tree:?}");
        assert_eq!(sorted.len(), tree.len());
        assert_eq!(sorted.first_key_value(), tree.first_key_value());
        assert_eq!(sorted.last_key_value(), tree.last_key_value());
        assert_eq!(format!("{sorted:?}"), format!("{tree:?}"));
    }

    #[test]
    fn does_what_the_standard_map_does() {
        let mut sorted = SortedMap::new();
        let mut tree = BTreeMap::new();
        let mut numbers = thrown();
        for step in 0..4_000 {
            let key = format!("key {}", numbers.next().expect("endless") % 60);
            assert_eq!(sorted.get(key.as_str()), tree.get(key.as_str()));
            assert_eq!(sorted.contains_key(&key), tree.contains_key(&key));
            match numbers.next().expect("endless") % 7 {
                0 | 1 => assert_eq!(sorted.insert(key.clone(), step), tree.insert(key, step)),
                2 | 3 => assert_eq!(sorted.remove(&key), tree.remove(&key)),
                4 => {
                    *sorted.entry(key.clone()).or_default() += step;
                    *tree.entry(key).or_default() += step;
                }
                5 => {
                    let grow = |value: &mut u32| *value += 1;
                    sorted.entry(key.clone()).and_modify(grow).or_insert(step);
                    tree.entry(key).and_modify(grow).or_insert(step);
                }
                _ if step % 5 == 0 => assert_eq!(sorted.pop_first(), tree.pop_first()),
                _ => {
                    let keep = |_: &String, value: &mut u32| *value % 11 != step % 11;
                    sorted.retain(keep);
                    tree.retain(keep);
                }
            }
            same(&sorted, &tree);
        }
    }

    #[test]
    fn many_at_once_give_what_the_standard_map_gives() {
        for length in [0, 1, 2, 30, 700] {
            let pairs: Vec<(String, u32)> = thrown()
                .take(length)
                .zip(0..)
                .map(|(key, value)| (format!("{}", key % 90), value))
                .collect();
            let tree: BTreeMap<String, u32> = pairs.iter().cloned().collect();
            let sorted: SortedMap<String, u32> = pairs.iter().cloned().collect();
            same(&sorted, &tree);
            let mut extended = SortedMap::new();
            extended.extend(pairs);
            assert_eq!(extended, sorted);

            // The text is the same, and is read back also when it is out of order.
            let text = serde_json::to_string(&sorted).expect("written");
            assert_eq!(text, serde_json::to_string(&tree).expect("written"));
            assert_eq!(
                serde_json::from_str::<SortedMap<String, u32>>(&text).expect("read"),
                sorted
            );
        }
        let read: SortedMap<String, u32> =
            serde_json::from_str(r#"{"b":1,"a":2,"b":3}"#).expect("read");
        assert_eq!(read, SortedMap::from([("a".into(), 2), ("b".into(), 3)]));
    }

    #[test]
    #[should_panic(expected = "index out of bounds")]
    fn a_missing_key_has_no_value() {
        let _ = SortedMap::from([(1, 'a')])[&0];
    }

    #[test]
    fn does_what_the_standard_set_does() {
        let mut sorted = SortedSet::new();
        let mut tree = BTreeSet::new();
        let mut numbers = thrown();
        for _ in 0..2_000 {
            let item = numbers.next().expect("endless") % 50;
            assert_eq!(sorted.contains(&item), tree.contains(&item));
            match numbers.next().expect("endless") % 5 {
                0..=2 => assert_eq!(sorted.insert(item), tree.insert(item)),
                3 => assert_eq!(sorted.remove(&item), tree.remove(&item)),
                _ => assert_eq!(sorted.pop_first(), tree.pop_first()),
            }
            assert!(sorted.iter().eq(&tree));
            assert_eq!((sorted.first(), sorted.last()), (tree.first(), tree.last()));
            assert_eq!(format!("{sorted:?}"), format!("{tree:?}"));
        }
        let read: SortedSet<u32> = serde_json::from_str("[3,1,3,2]").expect("read");
        assert_eq!(read, SortedSet::from([1, 2, 3]));
        assert_eq!(serde_json::to_string(&read).expect("written"), "[1,2,3]");
    }
}
