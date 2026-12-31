//! What a share has at each of many paths beneath its root.
//!
//! The guest can nest directories without end, so a map with a whole path for
//! each key takes memory that grows with the square of their depth. This has a
//! map for each directory instead, by the names in it. A directory has a
//! number, which stays the same while anything is in it, so a node can hold
//! that and its own name in place of its path.

use std::collections::{BTreeMap, btree_map};
use std::rc::Rc;

/// The number of the directory that has only the root, as the name `""`.
const OUTSIDE: u64 = 0;

/// The number that a name has when nothing is beneath it.
const NONE: u64 = u64::MAX;

/// Where a path is. This leads there while there is a value at the path or
/// beneath it.
#[derive(Clone)]
pub(super) struct Place {
    /// The number of the directory that has the name.
    dir: u64,
    name: Rc<[u8]>,
}

impl Place {
    /// The place of the path `""`.
    pub(super) fn root() -> Self {
        Self {
            dir: OUTSIDE,
            name: Rc::default(),
        }
    }
}

/// A value for each of some paths. Each path is names joined by `/`.
pub(super) struct Paths<T> {
    /// Each directory, by its number. Only `OUTSIDE` can be empty.
    dirs: BTreeMap<u64, Dir<T>>,
    next: u64,
}

struct Dir<T> {
    at: Place,
    names: BTreeMap<Rc<[u8]>, Named<T>>,
}

impl<T> Dir<T> {
    fn new(at: Place) -> Self {
        Self {
            at,
            names: BTreeMap::new(),
        }
    }
}

/// What is left to visit in a directory.
type Names<'a, T> = btree_map::Iter<'a, Rc<[u8]>, Named<T>>;

/// What a name has: a value, something beneath it, or both.
struct Named<T> {
    /// The number of the directory that it is, or `NONE`.
    dir: u64,
    value: Option<T>,
}

impl<T> Default for Named<T> {
    fn default() -> Self {
        Self {
            dir: NONE,
            value: None,
        }
    }
}

impl<T> Default for Paths<T> {
    fn default() -> Self {
        Self {
            dirs: BTreeMap::from([(OUTSIDE, Dir::new(Place::root()))]),
            next: OUTSIDE + 1,
        }
    }
}

/// Each name in `path`, from the root down. The root's path has none.
pub(super) fn names(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.split(|&byte| byte == b'/')
        .filter(|_| !path.is_empty())
}

/// Counts a name that a walk of all beneath one visits, for a test.
fn visit() {
    #[cfg(test)]
    super::tests::COMPARED.set(super::tests::COMPARED.get() + 1);
}

impl<T> Paths<T> {
    /// What `name` has in the directory `dir`, if both are here.
    fn named(&self, dir: u64, name: &[u8]) -> Option<&Named<T>> {
        self.dirs.get(&dir)?.names.get(name)
    }

    /// The number of the directory that has the last name of `path`, and that
    /// name, unless something above it is missing.
    fn last<'a>(&self, path: &'a [u8]) -> Option<(u64, &'a [u8])> {
        let root = (OUTSIDE, &b""[..]);
        names(path).try_fold(root, |(dir, above), name| {
            Some((self.named(dir, above)?.dir, name))
        })
    }

    fn find(&self, path: &[u8]) -> Option<&Named<T>> {
        let (dir, name) = self.last(path)?;
        self.named(dir, name)
    }

    /// The place of `path`, if anything is there or beneath it.
    fn place(&self, path: &[u8]) -> Option<Place> {
        let (dir, name) = self.last(path)?;
        let (name, _) = self.dirs.get(&dir)?.names.get_key_value(name)?;
        let name = name.clone();
        Some(Place { dir, name })
    }

    /// What is at the place `at`, whose directory must be here.
    fn at(&mut self, at: &Place) -> &mut Named<T> {
        let dir = (self.dirs.entry(at.dir)).or_insert_with(|| Dir::new(Place::root()));
        dir.names.entry(at.name.clone()).or_default()
    }

    /// The place of `name` in what is at `above`, made if there is none.
    fn step(&mut self, above: &Place, name: &[u8]) -> Place {
        let next = self.next;
        let at = self.at(above);
        let dir = match at.dir {
            NONE => {
                at.dir = next;
                self.next += 1;
                self.dirs.insert(next, Dir::new(above.clone()));
                next
            }
            dir => dir,
        };
        let known = (self.dirs.get(&dir)).and_then(|dir| dir.names.get_key_value(name));
        let name = known.map_or_else(|| name.into(), |(name, _)| name.clone());
        let place = Place { dir, name };
        self.at(&place);
        place
    }

    pub(super) fn is_empty(&self) -> bool {
        self.dirs[&OUTSIDE].names.is_empty()
    }

    pub(super) fn get(&self, path: &[u8]) -> Option<&T> {
        self.find(path)?.value.as_ref()
    }

    pub(super) fn get_mut(&mut self, path: &[u8]) -> Option<&mut T> {
        self.at_mut(&self.place(path)?)
    }

    pub(super) fn contains(&self, path: &[u8]) -> bool {
        self.get(path).is_some()
    }

    /// The place of `path`, and what it has. The caller must leave a value
    /// there.
    pub(super) fn entry(&mut self, path: &[u8]) -> (Place, &mut Option<T>) {
        let place = names(path).fold(Place::root(), |above, name| self.step(&above, name));
        let value = &mut self.at(&place).value;
        (place, value)
    }

    /// Puts `value` at `path`, and returns what was there.
    pub(super) fn insert(&mut self, path: &[u8], value: T) -> Option<T> {
        self.entry(path).1.replace(value)
    }

    pub(super) fn remove(&mut self, path: &[u8]) -> Option<T> {
        self.remove_at(&self.place(path)?)
    }

    /// Removes the value at the place `at`.
    pub(super) fn remove_at(&mut self, at: &Place) -> Option<T> {
        let named = self.dirs.get_mut(&at.dir)?.names.get_mut(&at.name)?;
        let value = named.value.take();
        self.tidy(at.clone());
        value
    }

    /// Removes the name at the place `at`, and each directory above it, while
    /// it has nothing.
    fn tidy(&mut self, mut at: Place) {
        while let Some(dir) = self.dirs.get_mut(&at.dir) {
            let named = dir.names.get(&at.name);
            if named.is_some_and(|named| named.value.is_some() || named.dir != NONE) {
                break;
            }
            dir.names.remove(&at.name);
            if at.dir == OUTSIDE || !dir.names.is_empty() {
                break;
            }
            let above = dir.at.clone();
            self.dirs.remove(&at.dir);
            self.at(&above).dir = NONE;
            at = above;
        }
    }

    pub(super) fn at_mut(&mut self, at: &Place) -> Option<&mut T> {
        let named = self.dirs.get_mut(&at.dir)?.names.get_mut(&at.name)?;
        named.value.as_mut()
    }

    /// The path of the place `at`, whose directory must be here.
    pub(super) fn path(&self, at: &Place) -> Vec<u8> {
        let mut at = at;
        let mut names = Vec::new();
        while at.dir != OUTSIDE {
            names.push(&at.name[..]);
            at = &self.dirs[&at.dir].at;
        }
        names.reverse();
        names.join(&b'/')
    }

    /// What each directory above `path` has, from the root down.
    pub(super) fn above(&self, path: &[u8]) -> impl Iterator<Item = &T> {
        let mut at = self.named(OUTSIDE, b"");
        names(path).filter_map(move |name| {
            let above = at?;
            at = self.named(above.dir, name);
            above.value.as_ref()
        })
    }

    /// What is at `path`, then beneath it, each with its path, and a
    /// directory before what is in it.
    pub(super) fn tree(&self, path: &[u8]) -> impl Iterator<Item = (Vec<u8>, &T)> + Clone {
        let mut path = path.to_vec();
        let mut found = self.find(&path);
        // How long the path of each directory on the way is, and what is left
        // to visit in it. The guest decides how many there are, so this calls
        // nothing for each.
        let mut left: Vec<(usize, Names<T>)> = Vec::new();
        std::iter::from_fn(move || {
            loop {
                let named = match (found.take(), left.last_mut()) {
                    (Some(named), _) => named,
                    (None, None) => return None,
                    (None, Some((len, beneath))) => {
                        let Some((name, named)) = beneath.next() else {
                            left.pop();
                            continue;
                        };
                        path.truncate(*len);
                        if !path.is_empty() {
                            path.push(b'/');
                        }
                        path.extend_from_slice(name);
                        named
                    }
                };
                visit();
                if let Some(dir) = self.dirs.get(&named.dir) {
                    left.push((path.len(), dir.names.iter()));
                }
                if let Some(value) = &named.value {
                    return Some((path.clone(), value));
                }
            }
        })
    }

    /// What is beneath `path`, as [`Paths::tree`] gives it.
    pub(super) fn beneath(&self, path: &[u8]) -> impl Iterator<Item = (Vec<u8>, &T)> + Clone {
        let len = path.len();
        self.tree(path).filter(move |(found, _)| found.len() > len)
    }

    /// What each name in the directory `path` has, by the name.
    pub(super) fn within(&self, path: &[u8]) -> impl Iterator<Item = (&[u8], &T)> {
        let dir = (self.find(path)).and_then(|named| self.dirs.get(&named.dir));
        let names = dir.into_iter().flat_map(|dir| &dir.names);
        names.filter_map(|(name, named)| Some((&name[..], named.value.as_ref()?)))
    }

    /// Takes what is at `path` and beneath it, each now at its path from
    /// there.
    pub(super) fn take(&mut self, path: &[u8]) -> Self {
        let mut taken = Self::default();
        let Some(at) = self.place(path) else {
            return taken;
        };
        let top = std::mem::take(self.at(&at));
        self.tidy(at);
        visit();
        let mut left = vec![top.dir];
        while let Some(id) = left.pop() {
            if let Some(dir) = self.dirs.remove(&id) {
                let beneath = dir.names.values().inspect(|_| visit());
                left.extend(beneath.map(|named| named.dir));
                taken.dirs.insert(id, dir);
            }
        }
        if let Some(dir) = taken.dirs.get_mut(&top.dir) {
            dir.at = Place::root();
        }
        *taken.at(&Place::root()) = top;
        taken.next = self.next;
        taken
    }

    /// Puts each value that `taken` has at its path from `path`. `merge` says
    /// what the place there has then, if anything, from the place, what it
    /// had, and the value.
    pub(super) fn put(
        &mut self,
        path: &[u8],
        mut taken: Self,
        mut merge: impl FnMut(&Place, Option<T>, T) -> Option<T>,
    ) {
        if taken.is_empty() {
            return;
        }
        let top = std::mem::take(taken.at(&Place::root()));
        let mut left = vec![(top, self.entry(path).0)];
        let mut empty = Vec::new();
        while let Some((named, to)) = left.pop() {
            visit();
            if let Some(value) = named.value {
                let there = self.at(&to).value.take();
                self.at(&to).value = merge(&to, there, value);
            }
            if let Some(dir) = taken.dirs.remove(&named.dir) {
                for (name, named) in dir.names {
                    left.push((named, self.step(&to, &name)));
                }
            }
            if self.at(&to).value.is_none() {
                empty.push(to);
            }
        }
        // Those beneath a place come after it.
        for at in empty.into_iter().rev() {
            self.tidy(at);
        }
    }

    /// Each value, in no order.
    pub(super) fn into_values(self) -> impl Iterator<Item = T> {
        let names = self.dirs.into_values().flat_map(|dir| dir.names);
        names.filter_map(|(_, named)| named.value)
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

    /// Checks that each name and each directory has something, and that the
    /// place of each leads to it.
    fn check(paths: &Paths<usize>) {
        for (&dir, held) in &paths.dirs {
            assert!(dir == OUTSIDE || !held.names.is_empty());
            assert!(dir == OUTSIDE || paths.named(held.at.dir, &held.at.name).unwrap().dir == dir);
            for (name, named) in &held.names {
                assert!(named.value.is_some() || paths.dirs.contains_key(&named.dir));
                let name = name.clone();
                let path = paths.path(&Place { dir, name });
                assert!(std::ptr::eq(paths.find(&path).unwrap(), named));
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
                    let mut places = Vec::new();
                    paths.put(&other, taken, |at, there, value| {
                        places.push((at.clone(), value));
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
                    for (at, value) in places.into_iter().filter(|(_, value)| value % 3 != 0) {
                        assert_eq!(map.get(&paths.path(&at)), Some(&value));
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
