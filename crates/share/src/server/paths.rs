//! What a share has at each of many paths beneath its root.
//!
//! The guest can nest directories without end, so a map with a whole path for
//! each key takes memory that grows with the square of their depth. This is a
//! tree of places, one for each name on the way to a value, and each holds its
//! own name alone. A place has a number, which stays the same while it is there,
//! so a node can hold that in place of its path.

use std::collections::{BTreeMap, btree_map};
use std::rc::Rc;

/// The number of the place that has the path `""`.
pub(super) const TOP: u64 = 0;

/// A value for each of some paths. Each path is names joined by `/`.
pub(super) struct Paths<T> {
    /// Each place, by its number. A place other than `top` has a value, or
    /// others beneath it.
    places: BTreeMap<u64, Place<T>>,
    /// The place that each path here starts from, which has no name.
    top: u64,
    next: u64,
}

struct Place<T> {
    /// The place that this is beneath.
    above: u64,
    name: Rc<[u8]>,
    beneath: BTreeMap<Rc<[u8]>, u64>,
    value: Option<T>,
}

impl<T> Place<T> {
    fn new(above: u64, name: Rc<[u8]>) -> Self {
        Self {
            above,
            name,
            beneath: BTreeMap::new(),
            value: None,
        }
    }
}

impl<T> Default for Paths<T> {
    fn default() -> Self {
        Self {
            places: BTreeMap::from([(TOP, Place::new(TOP, Rc::default()))]),
            top: TOP,
            next: TOP + 1,
        }
    }
}

/// Each name in `path`, from the root down. The root's path has none.
pub(super) fn names(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.split(|&byte| byte == b'/')
        .filter(|_| !path.is_empty())
}

/// Counts a place that a walk of all beneath one visits, for a test.
fn visit() {
    #[cfg(test)]
    super::tests::COMPARED.set(super::tests::COMPARED.get() + 1);
}

impl<T> Paths<T> {
    /// The place `id`, which must be here.
    fn place(&mut self, id: u64) -> &mut Place<T> {
        (self.places.entry(id)).or_insert_with(|| Place::new(TOP, Rc::default()))
    }

    fn find(&self, path: &[u8]) -> Option<u64> {
        names(path).try_fold(self.top, |id, name| {
            self.places[&id].beneath.get(name).copied()
        })
    }

    /// The place beneath `above` with `name`, made if there is none.
    fn step(&mut self, above: u64, name: &Rc<[u8]>) -> u64 {
        let next = self.next;
        let id = *(self.place(above).beneath)
            .entry(name.clone())
            .or_insert(next);
        if id == next {
            self.next += 1;
            self.places.insert(id, Place::new(above, name.clone()));
        }
        id
    }

    pub(super) fn is_empty(&self) -> bool {
        let top = &self.places[&self.top];
        top.value.is_none() && top.beneath.is_empty()
    }

    pub(super) fn get(&self, path: &[u8]) -> Option<&T> {
        self.places[&self.find(path)?].value.as_ref()
    }

    pub(super) fn get_mut(&mut self, path: &[u8]) -> Option<&mut T> {
        let id = self.find(path)?;
        self.place(id).value.as_mut()
    }

    pub(super) fn contains(&self, path: &[u8]) -> bool {
        self.get(path).is_some()
    }

    /// The number of the place at `path`, and what it has. The caller must
    /// leave a value there.
    pub(super) fn entry(&mut self, path: &[u8]) -> (u64, &mut Option<T>) {
        let id = names(path).fold(self.top, |above, name| {
            match self.places[&above].beneath.get(name) {
                Some(&id) => id,
                None => self.step(above, &name.into()),
            }
        });
        (id, &mut self.place(id).value)
    }

    /// Puts `value` at `path`, and returns what was there.
    pub(super) fn insert(&mut self, path: &[u8], value: T) -> Option<T> {
        self.entry(path).1.replace(value)
    }

    pub(super) fn remove(&mut self, path: &[u8]) -> Option<T> {
        self.remove_at(self.find(path)?)
    }

    /// Removes what the place `id` has.
    pub(super) fn remove_at(&mut self, id: u64) -> Option<T> {
        let value = self.place(id).value.take();
        self.drop_empty(id);
        value
    }

    /// Removes the place `id`, and each above it, while it has nothing.
    fn drop_empty(&mut self, mut id: u64) {
        while id != self.top {
            let place = self.place(id);
            if place.value.is_some() || !place.beneath.is_empty() {
                break;
            }
            let (above, name) = (place.above, place.name.clone());
            self.places.remove(&id);
            self.place(above).beneath.remove(&name);
            id = above;
        }
    }

    pub(super) fn at_mut(&mut self, id: u64) -> Option<&mut T> {
        self.places.get_mut(&id)?.value.as_mut()
    }

    /// The path of the place `id`, which must be here.
    pub(super) fn path(&self, mut id: u64) -> Vec<u8> {
        let mut names = Vec::new();
        while id != self.top {
            let place = &self.places[&id];
            names.push(&place.name[..]);
            id = place.above;
        }
        names.reverse();
        names.join(&b'/')
    }

    /// What each directory above `path` has, from the root down.
    pub(super) fn above(&self, path: &[u8]) -> impl Iterator<Item = &T> {
        let mut at = Some(self.top);
        names(path).filter_map(move |name| {
            let place = &self.places[&at?];
            at = place.beneath.get(name).copied();
            place.value.as_ref()
        })
    }

    /// What is at `path`, then beneath it, each with its path, and a
    /// directory before what is in it.
    pub(super) fn tree(&self, path: &[u8]) -> impl Iterator<Item = (Vec<u8>, &T)> {
        let mut path = path.to_vec();
        let mut found = self.find(&path);
        // How long the path of each directory on the way is, and what is left
        // to visit in it. The guest decides how many there are, so this calls
        // nothing for each.
        let mut left: Vec<(usize, btree_map::Iter<Rc<[u8]>, u64>)> = Vec::new();
        std::iter::from_fn(move || {
            loop {
                let id = match (found.take(), left.last_mut()) {
                    (Some(id), _) => id,
                    (None, None) => return None,
                    (None, Some((len, beneath))) => {
                        let Some((name, &id)) = beneath.next() else {
                            left.pop();
                            continue;
                        };
                        path.truncate(*len);
                        if !path.is_empty() {
                            path.push(b'/');
                        }
                        path.extend_from_slice(name);
                        id
                    }
                };
                visit();
                let place = &self.places[&id];
                left.push((path.len(), place.beneath.iter()));
                if let Some(value) = &place.value {
                    return Some((path.clone(), value));
                }
            }
        })
    }

    /// What is beneath `path`, as [`Paths::tree`] gives it.
    pub(super) fn beneath(&self, path: &[u8]) -> impl Iterator<Item = (Vec<u8>, &T)> {
        let len = path.len();
        self.tree(path).filter(move |(found, _)| found.len() > len)
    }

    /// Takes what is at `path` and beneath it, each now at its path from
    /// there.
    pub(super) fn take(&mut self, path: &[u8]) -> Self {
        let Some(top) = self.find(path) else {
            return Self::default();
        };
        if top == self.top {
            return std::mem::take(self);
        }
        let mut places = BTreeMap::new();
        let mut left = vec![top];
        while let Some(id) = left.pop() {
            visit();
            if let Some(place) = self.places.remove(&id) {
                left.extend(place.beneath.values());
                places.insert(id, place);
            }
        }
        if let Some(place) = places.get(&top) {
            let above = place.above;
            self.place(above).beneath.remove(&place.name);
            self.drop_empty(above);
        }
        Self {
            places,
            top,
            next: self.next,
        }
    }

    /// Puts each value that `taken` has at its path from `path`. `merge` says
    /// what the place there has then, if anything, from its number, what it
    /// had, and the value.
    pub(super) fn put(
        &mut self,
        path: &[u8],
        mut taken: Self,
        mut merge: impl FnMut(u64, Option<T>, T) -> Option<T>,
    ) {
        if taken.is_empty() {
            return;
        }
        let top = self.entry(path).0;
        let mut left = vec![(taken.top, top)];
        let mut empty = Vec::new();
        while let Some((from, to)) = left.pop() {
            visit();
            let Some(place) = taken.places.remove(&from) else {
                continue;
            };
            if let Some(value) = place.value {
                let there = self.place(to).value.take();
                self.place(to).value = merge(to, there, value);
            }
            if self.place(to).value.is_none() {
                empty.push(to);
            }
            for (name, from) in place.beneath {
                left.push((from, self.step(to, &name)));
            }
        }
        // Those beneath a place come after it.
        for id in empty.into_iter().rev() {
            if self.places.contains_key(&id) {
                self.drop_empty(id);
            }
        }
    }

    /// Each value, in no order.
    pub(super) fn into_values(self) -> impl Iterator<Item = T> {
        self.places.into_values().filter_map(|place| place.value)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{beneath, join};
    use super::*;

    /// Paths that sort beside each other in more than one way.
    const PATHS: [&[u8]; 14] = [
        b"", b"a", b"a!", b"a-b", b"a.b", b"a/b", b"a/b-c", b"a/b/c", b"a/b0", b"a0", b"a0/b",
        b"ab", b"ab/c", b"a\xff",
    ];

    fn all(paths: &Paths<usize>) -> BTreeMap<Vec<u8>, usize> {
        let all = paths.tree(b"").map(|(path, value)| (path, *value));
        all.collect()
    }

    /// Checks that each place has something, and that its number and its name
    /// lead to it.
    fn check(paths: &Paths<usize>) {
        for (&id, place) in &paths.places {
            if id != paths.top {
                assert!(place.value.is_some() || !place.beneath.is_empty());
                assert_eq!(paths.find(&paths.path(id)), Some(id));
            }
        }
    }

    #[test]
    fn the_paths_under_one_are_those_beneath_it() {
        let mut paths = Paths::default();
        for (value, path) in PATHS.into_iter().enumerate() {
            assert_eq!(paths.insert(path, value), None);
        }
        for path in PATHS.into_iter().chain([&b"b"[..], b"a/"]) {
            let mut found: Vec<_> = paths.beneath(path).map(|(key, _)| key).collect();
            for (at, key) in found.iter().enumerate() {
                let later = &found[at..];
                assert!(!later.iter().any(|later| beneath(key, later)), "{key:?}");
            }
            found.sort();
            let all = PATHS.into_iter().filter(|key| beneath(key, path));
            assert_eq!(found, all.collect::<Vec<_>>(), "beneath {path:?}");
        }
    }

    /// Compares with a map that has whole paths, which says what each change
    /// leaves.
    #[test]
    fn each_change_leaves_what_it_leaves_in_a_map_of_whole_paths() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below as u64) as usize
        };
        let (mut paths, mut map) = (Paths::default(), BTreeMap::<Vec<u8>, usize>::new());
        let covers = |dir: &[u8], path: &[u8]| path == dir || beneath(path, dir);
        for value in 0..20_000 {
            // A move can put a tree deeper, so many of them never end.
            if value % 100 == 0 {
                (paths, map) = Default::default();
            }
            let [path, other] = [(); 2].map(|()| {
                let names = (0..next(5)).map(|_| [&b"a"[..], b"b", b"a-"][next(3)]);
                names.collect::<Vec<_>>().join(&b'/')
            });
            match next(6) {
                0..3 => assert_eq!(paths.insert(&path, value), map.insert(path, value)),
                3 => assert_eq!(paths.remove(&path), map.remove(&path)),
                // A move, which leaves out the values that 3 divides.
                4 => {
                    let taken = paths.take(&path);
                    let mut moved = map.clone();
                    moved.retain(|key, _| covers(&path, key));
                    map.retain(|key, _| !covers(&path, key));
                    assert_eq!(all(&paths), map);
                    let mut numbers = Vec::new();
                    paths.put(&other, taken, |id, there, value| {
                        numbers.push((id, value));
                        match value % 3 {
                            0 => there,
                            _ => Some(value),
                        }
                    });
                    moved.retain(|_, value| *value % 3 != 0);
                    for (key, value) in &moved {
                        let rest = &key[path.len()..];
                        let rest = rest.strip_prefix(b"/").unwrap_or(rest);
                        map.insert(join(&other, rest), *value);
                    }
                    for (id, value) in numbers.into_iter().filter(|(_, value)| value % 3 != 0) {
                        assert_eq!(map.get(&paths.path(id)), Some(&value));
                    }
                }
                _ => {
                    let above: Vec<_> = paths.above(&path).copied().collect();
                    let expected = map.iter().filter(|(key, _)| beneath(&path, key));
                    assert_eq!(above, expected.map(|(_, at)| *at).collect::<Vec<_>>());
                    assert_eq!(paths.get(&path), map.get(&path));
                }
            }
            assert_eq!(all(&paths), map);
            assert_eq!(paths.is_empty(), map.is_empty());
            check(&paths);
        }
    }
}
