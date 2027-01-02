//! The inode numbers a share shows. The guest sees a share as
//! one device, but a share can hold more than one of the host's
//! filesystems, such as a btrfs subvolume or a mount, and each one numbers
//! its files on its own.
//!
//! A file on the root's filesystem keeps the host's number, unless its
//! upper bits were given to another filesystem first. Every other file's
//! number has its upper bits replaced with ones that no other filesystem's
//! numbers have, in the order the guest reaches them. The lower bits stay,
//! because git compares the lower 32 with the ones in an index, which the
//! host's git and the guest's can share.
//!
//! In a copy-on-write share, the agent's copy of a file takes the file's
//! number, and the file takes the copy's. So the guest sees one number before
//! and after the copy is made, and no two files ever have the same one, even
//! when the file still shows at another name.
//!
//! In a share of kept state, a file that another server renamed takes a number
//! of no file, because the guest sees another file at the new name.
//! So does a directory of yours that the agent removed, because you can still
//! rename it, and a process of the agent's can still be in the one it removed.

use std::collections::{BTreeMap, BTreeSet};

/// How many lower bits of a number stay. Few filesystems use more. One
/// that makes its numbers from a hash does, and takes an upper part for
/// about each file the guest sees. The first 8191 upper parts leave a
/// number that a program which reads it as a double, as Node.js does,
/// still tells apart.
const KEPT: u32 = 40;

/// The filesystem of the numbers that [`Inodes::renew`] gives, which the host
/// has none with.
const RENEWED: u64 = u64::MAX;

/// Which upper parts of a share's inode numbers are whose.
pub struct Inodes {
    /// The root's filesystem.
    root: u64,
    /// The upper parts, but for 0, that the root's filesystem has as the
    /// host does.
    own: BTreeSet<u64>,
    /// The upper part given in place of each other one, by filesystem and
    /// the host's upper part.
    given: BTreeMap<(u64, u64), u64>,
    /// Each upper part below this, but for 0, is in `own` or was given.
    next: u64,
    /// The file whose number each file has in place of its own, each by
    /// filesystem and inode. Each file here has exactly one other's, or one
    /// of [`RENEWED`]'s.
    traded: BTreeMap<(u64, u64), (u64, u64)>,
    /// How many numbers of [`RENEWED`]'s were given.
    renewed: u64,
}

impl Inodes {
    /// The numbers of a share whose root is on the filesystem `root`.
    pub fn new(root: u64) -> Self {
        Self {
            root,
            own: BTreeSet::new(),
            given: BTreeMap::new(),
            next: 1,
            traded: BTreeMap::new(),
            renewed: 0,
        }
    }

    #[cfg_attr(
        all(target_os = "macos", not(test)),
        expect(dead_code, reason = "no share has copies")
    )]
    /// Has the files `one` and `other`, each a filesystem and an inode, trade
    /// numbers.
    pub fn trade(&mut self, one: (u64, u64), other: (u64, u64)) {
        let numbers = [one, other].map(|file| self.numbered_as(file));
        self.traded.insert(one, numbers[1]);
        self.traded.insert(other, numbers[0]);
    }

    #[cfg_attr(
        all(target_os = "macos", not(test)),
        expect(dead_code, reason = "no share has copies")
    )]
    /// Gives `file`, a filesystem and an inode, a number that no file had.
    pub fn renew(&mut self, file: (u64, u64)) {
        self.traded.insert(file, (RENEWED, self.renewed));
        self.renewed += 1;
    }

    /// The file whose number `file` has.
    fn numbered_as(&self, file: (u64, u64)) -> (u64, u64) {
        self.traded.get(&file).copied().unwrap_or(file)
    }

    /// The number the guest sees for the file `inode` on the filesystem
    /// `device`, which is the same each time, unless the file trades it or
    /// gets a new one. It fails with `EOVERFLOW`, as `stat` does for a number
    /// that doesn't fit, once no upper part is left.
    pub fn shown(&mut self, device: u64, inode: u64) -> Result<u64, i32> {
        let (device, inode) = self.numbered_as((device, inode));
        let upper = inode >> KEPT;
        if device == self.root {
            if upper == 0 || self.own.contains(&upper) {
                return Ok(inode);
            }
            if upper >= self.next {
                self.own.insert(upper);
                return Ok(inode);
            }
        }
        let given = match self.given.get(&(device, upper)) {
            Some(&given) => given,
            None => {
                while self.own.contains(&self.next) {
                    self.next += 1;
                }
                let given = self.next;
                if given > u64::MAX >> KEPT {
                    return Err(libc::EOVERFLOW);
                }
                self.next += 1;
                self.given.insert((device, upper), given);
                given
            }
        };
        Ok(given << KEPT | inode & ((1 << KEPT) - 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: u64 = 7;

    #[test]
    fn each_file_keeps_a_number_of_its_own() {
        let mut inodes = Inodes::new(ROOT);
        let high = |upper: u64| upper << KEPT | 256;
        let files = [
            (ROOT, 256),
            // The root's filesystem has the first upper part, so no other
            // one is given it.
            (ROOT, high(1)),
            (8, 256),
            (9, 256),
            (8, high(1)),
            (8, u64::MAX),
            // An upper part that was given is no longer the root's.
            (ROOT, high(2)),
            (ROOT, u64::MAX),
        ];
        let mut show = || files.map(|(device, inode)| inodes.shown(device, inode).unwrap());
        let shown = show();
        assert_eq!(show(), shown);
        assert_eq!(BTreeSet::from(shown).len(), files.len(), "{shown:x?}");
        for ((device, inode), shown) in files.into_iter().zip(shown) {
            assert_eq!(shown as u32, inode as u32, "git compares these bits");
            if device == ROOT && inode != high(2) {
                assert_eq!(shown, inode);
            }
        }
    }

    #[test]
    fn no_number_is_shown_twice_once_no_upper_part_is_left() {
        let mut inodes = Inodes::new(ROOT);
        let last = u64::MAX >> KEPT;
        inodes.next = last;
        assert_eq!(inodes.shown(8, 1), Ok(last << KEPT | 1));
        assert_eq!(inodes.shown(9, 1), Err(libc::EOVERFLOW));
        assert_eq!(inodes.shown(8, 2), Ok(last << KEPT | 2));
        assert_eq!(inodes.shown(ROOT, 1), Ok(1));
    }

    #[test]
    fn a_copy_has_the_number_of_its_file_and_no_other_file_does() {
        let mut inodes = Inodes::new(ROOT);
        let [first, second, copy] = [(ROOT, 1), (ROOT, 2), (8, 3)];
        let mut trade = |file| {
            let before = inodes.shown(ROOT, file).unwrap();
            inodes.trade(copy, (ROOT, file));
            assert_eq!(inodes.shown(copy.0, copy.1), Ok(before));
            let files = [first, second, copy];
            let shown = files.map(|(device, inode)| inodes.shown(device, inode).unwrap());
            assert_eq!(BTreeSet::from(shown).len(), files.len(), "{shown:x?}");
        };
        trade(1);
        // The first copy is gone, and the copy of another file has its inode.
        trade(2);
    }

    #[test]
    fn a_renewed_file_has_a_number_that_no_file_had() {
        let mut inodes = Inodes::new(ROOT);
        let [file, other] = [(ROOT, 0), (8, 0)];
        let mut seen = BTreeSet::new();
        for _ in 0..3 {
            for (device, inode) in [file, other] {
                let shown = inodes.shown(device, inode).unwrap();
                assert!(seen.insert(shown), "{shown:x} of {seen:x?}");
                assert_eq!(inodes.shown(device, inode), Ok(shown));
                inodes.renew((device, inode));
            }
        }
    }
}
