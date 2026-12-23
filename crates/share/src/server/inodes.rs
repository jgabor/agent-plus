//! The inode numbers an `ro` or `rw` share shows. The guest sees a share as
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

use std::collections::{BTreeMap, BTreeSet};

/// How many lower bits of a number stay. Few filesystems use more. One
/// that makes its numbers from a hash does, and takes an upper part for
/// about each file the guest sees. The first 8191 upper parts leave a
/// number that a program which reads it as a double, as Node.js does,
/// still tells apart.
const KEPT: u32 = 40;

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
}

impl Inodes {
    /// The numbers of a share whose root is on the filesystem `root`.
    pub fn new(root: u64) -> Self {
        Self {
            root,
            own: BTreeSet::new(),
            given: BTreeMap::new(),
            next: 1,
        }
    }

    /// The number the guest sees for the file `inode` on the filesystem
    /// `device`, which is the same each time. It fails with `EOVERFLOW`, as
    /// `stat` does for a number that doesn't fit, once no upper part is
    /// left.
    pub fn shown(&mut self, device: u64, inode: u64) -> Result<u64, i32> {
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
}
