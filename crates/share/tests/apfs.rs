//! Names that APFS opens as one file fold alike under [`share::fold_dir`],
//! including each letter with case, and names with U+0345 (combining
//! ypogegrammeni) and another mark.

#![cfg(target_os = "macos")]

use share::fold_dir;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::canonical_combining_class;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("share-apfs-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        assert_case_insensitive_apfs(&path);
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_case_insensitive_apfs(dir: &Path) {
    let path = CString::new(dir.as_os_str().as_bytes()).unwrap();
    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `stat` is valid for `statfs` to fill.
    let rc = unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) };
    assert_eq!(rc, 0, "statfs failed: {}", std::io::Error::last_os_error());
    // SAFETY: `statfs` succeeded and NUL-terminates `f_fstypename`.
    let fs_type = unsafe { CStr::from_ptr(stat.assume_init_ref().f_fstypename.as_ptr()) };
    assert_eq!(
        fs_type,
        c"apfs",
        "expected an APFS volume at {}",
        dir.display()
    );

    let file = File::open(dir).unwrap();
    // SAFETY: `file` is an open directory descriptor.
    let case_sensitive = unsafe { libc::fpathconf(file.as_raw_fd(), libc::_PC_CASE_SENSITIVE) };
    assert_eq!(
        case_sensitive,
        0,
        "expected a case-insensitive APFS volume at {}",
        dir.display()
    );
}

fn inodes_and_check(dir: &Path, names: &[&str]) -> Option<Vec<u64>> {
    let mut seen: HashMap<u64, (&str, Vec<u8>)> = HashMap::new();
    let mut inos = Vec::with_capacity(names.len());
    for &name in names {
        let file = match File::create(dir.join(name)) {
            Ok(file) => file,
            Err(error) if error.raw_os_error() == Some(libc::EILSEQ) => return None,
            Err(error) => panic!("creating {name:?} failed: {error}"),
        };
        let ino = file.metadata().unwrap().ino();
        let folded = fold_dir(name.as_bytes());
        if let Some((first, first_fold)) = seen.get(&ino) {
            assert_eq!(
                *first_fold, folded,
                "APFS opened {first:?} and {name:?} as inode {ino}, but fold_dir differed"
            );
        } else {
            seen.insert(ino, (name, folded));
        }
        inos.push(ino);
    }
    Some(inos)
}

#[test]
fn names_with_ypogegrammeni_and_another_mark_fold_alike_on_apfs() {
    let temp = TempDir::new("pairs");

    // Each group lists names that APFS opens as one file, followed by an
    // optional name that APFS opens as a distinct file (such as Linux's
    // post-fold order with U+03B9 before the mark).
    let groups: &[(&[&str], Option<&str>)] = &[
        (
            &[
                "\u{03b1}\u{0345}\u{0301}",
                "\u{03b1}\u{0301}\u{0345}",
                "\u{03b1}\u{0301}\u{03b9}",
                "\u{1fb4}",
                "\u{1fb3}\u{0301}",
                "\u{1fbc}\u{0301}",
            ],
            Some("\u{03b1}\u{03b9}\u{0301}"),
        ),
        (
            &[
                "a\u{0345}\u{0301}",
                "a\u{0301}\u{0345}",
                "a\u{0301}\u{03b9}",
            ],
            Some("a\u{03b9}\u{0301}"),
        ),
        // Combining marks across combining classes (1, 202, 220, 232, 233, 234).
        (
            &[
                "a\u{0345}\u{0334}",
                "a\u{0334}\u{0345}",
                "a\u{0334}\u{03b9}",
            ],
            Some("a\u{03b9}\u{0334}"),
        ),
        (
            &[
                "a\u{0345}\u{0327}",
                "a\u{0327}\u{0345}",
                "a\u{0327}\u{03b9}",
            ],
            Some("a\u{03b9}\u{0327}"),
        ),
        (
            &[
                "\u{03b1}\u{0345}\u{0323}",
                "\u{03b1}\u{0323}\u{0345}",
                "\u{03b1}\u{0323}\u{03b9}",
            ],
            Some("\u{03b1}\u{03b9}\u{0323}"),
        ),
        (
            &[
                "a\u{0345}\u{0315}",
                "a\u{0315}\u{0345}",
                "a\u{0315}\u{03b9}",
            ],
            Some("a\u{03b9}\u{0315}"),
        ),
        (
            &[
                "a\u{0345}\u{035c}",
                "a\u{035c}\u{0345}",
                "a\u{035c}\u{03b9}",
            ],
            Some("a\u{03b9}\u{035c}"),
        ),
        (
            &[
                "a\u{0345}\u{0360}",
                "a\u{0360}\u{0345}",
                "a\u{0360}\u{03b9}",
            ],
            Some("a\u{03b9}\u{0360}"),
        ),
        // Multiple marks and repeated U+0345.
        (
            &[
                "\u{03b1}\u{0345}\u{0301}\u{0323}",
                "\u{03b1}\u{0323}\u{0301}\u{0345}",
                "\u{03b1}\u{0323}\u{0301}\u{03b9}",
            ],
            Some("\u{03b1}\u{03b9}\u{0323}\u{0301}"),
        ),
        (
            &[
                "\u{03b1}\u{0345}\u{0301}\u{0345}",
                "\u{03b1}\u{0301}\u{0345}\u{0345}",
                "\u{03b1}\u{0301}\u{03b9}\u{03b9}",
            ],
            Some("\u{03b1}\u{03b9}\u{0301}\u{03b9}"),
        ),
        // Precomposed Greek letters with ypogegrammeni / prosgegrammeni.
        (
            &[
                "\u{1f84}",
                "\u{1f8c}",
                "\u{03b1}\u{0345}\u{0313}\u{0301}",
                "\u{03b1}\u{0313}\u{0301}\u{03b9}",
            ],
            None,
        ),
        (
            &[
                "\u{1fb7}\u{0323}",
                "\u{03b1}\u{0323}\u{0342}\u{0345}",
                "\u{03b1}\u{0323}\u{0342}\u{03b9}",
            ],
            Some("\u{03b1}\u{0342}\u{03b9}\u{0323}"),
        ),
        (
            &[
                "\u{1f80}\u{0323}",
                "\u{1f88}\u{0323}",
                "\u{03b1}\u{0323}\u{0313}\u{0345}",
                "\u{03b1}\u{0323}\u{0313}\u{03b9}",
            ],
            Some("\u{03b1}\u{0313}\u{03b9}\u{0323}"),
        ),
        // Precomposed letter that decomposes to a mark, combined with U+0345.
        (
            &[
                "\u{0130}\u{0345}",
                "i\u{0345}\u{0307}",
                "i\u{0307}\u{0345}",
                "i\u{0307}\u{03b9}",
            ],
            Some("i\u{03b9}\u{0307}"),
        ),
        (
            &[
                "\u{0130}\u{0345}\u{0323}",
                "i\u{0323}\u{0307}\u{0345}",
                "i\u{0323}\u{0307}\u{03b9}",
            ],
            Some("i\u{0307}\u{03b9}\u{0323}"),
        ),
        // Leading U+0345 with another mark.
        (
            &["\u{0345}\u{0301}", "\u{0301}\u{0345}", "\u{0301}\u{03b9}"],
            Some("\u{03b9}\u{0301}"),
        ),
        // APFS keeps default-ignorable code points as non-combining
        // boundaries, so U+0345 before one folds in place to U+03B9 rather
        // than moving past the following mark.
        (
            &[
                "\u{03b1}\u{0345}\u{034f}\u{0301}",
                "\u{03b1}\u{03b9}\u{034f}\u{0301}",
            ],
            Some("\u{03b1}\u{0301}\u{034f}\u{0345}"),
        ),
        (
            &[
                "\u{03b1}\u{0345}\u{200d}\u{0301}",
                "\u{03b1}\u{03b9}\u{200d}\u{0301}",
            ],
            Some("\u{03b1}\u{0301}\u{200d}\u{0345}"),
        ),
        (
            &[
                "\u{03b1}\u{0345}\u{00ad}\u{0301}",
                "\u{03b1}\u{03b9}\u{00ad}\u{0301}",
            ],
            Some("\u{03b1}\u{0301}\u{00ad}\u{0345}"),
        ),
        (
            &[
                "\u{03b1}\u{0345}\u{fe0f}\u{0301}",
                "\u{03b1}\u{03b9}\u{fe0f}\u{0301}",
            ],
            Some("\u{03b1}\u{0301}\u{fe0f}\u{0345}"),
        ),
        // NFC/NFD and full case folding on APFS.
        (&["caf\u{00e9}", "cafe\u{0301}", "CAF\u{00c9}"], None),
        (&["a\u{0323}\u{0307}", "a\u{0307}\u{0323}"], None),
        (&["\u{d55c}", "\u{1112}\u{1161}\u{11ab}"], None),
        (&["\u{00b5}s", "\u{03bc}s"], None),
        (&["\u{0149}", "\u{02bc}N"], None),
        (&["\u{00df}", "\u{1e9e}", "ss"], None),
        (&["agent\u{fb01}le", "Agentfile"], None),
    ];

    for (index, (same, distinct)) in groups.iter().enumerate() {
        let dir = temp.0.join(format!("g{index}"));
        fs::create_dir(&dir).unwrap();
        let inos = inodes_and_check(&dir, same).expect("APFS rejected a known test name");
        for (&name, &ino) in same.iter().zip(&inos) {
            assert_eq!(
                ino, inos[0],
                "expected APFS to open {:?} and {name:?} as one file",
                same[0]
            );
        }
        if let Some(other) = distinct {
            let file = File::create(dir.join(other)).unwrap();
            let other_ino = file.metadata().unwrap().ino();
            assert_ne!(
                other_ino, inos[0],
                "expected APFS to tell {:?} and {other:?} apart",
                same[0]
            );
            assert_ne!(
                fold_dir(same[0].as_bytes()),
                fold_dir(other.as_bytes()),
                "expected fold_dir to tell {:?} and {other:?} apart",
                same[0]
            );
        }
    }
}

#[test]
fn every_combining_mark_paired_with_ypogegrammeni_folds_alike_on_apfs() {
    let temp = TempDir::new("marks");
    let mut matched = 0usize;

    for (index, mark) in (1..=u32::from(char::MAX))
        .filter_map(char::from_u32)
        .filter(|&c| canonical_combining_class(c) > 0 && c != '\u{0345}')
        .enumerate()
    {
        let before = format!("m{index}_a\u{0345}{mark}");
        let after = format!("m{index}_a{mark}\u{0345}");
        let iota_after = format!("m{index}_a{mark}\u{03b9}");
        let iota_before = format!("m{index}_a\u{03b9}{mark}");
        let Some(inos) = inodes_and_check(&temp.0, &[&before, &after, &iota_after, &iota_before])
        else {
            continue;
        };
        if inos[0] == inos[1] {
            matched += 1;
        }
    }
    assert!(
        matched > 900,
        "too few pairs with U+0345 opened as one file: {matched}"
    );

    // Precomposed characters whose canonical decomposition holds U+0345,
    // followed by another combining mark.
    let mut precomposed_matched = 0usize;
    for c in (1..=u32::from(char::MAX))
        .filter_map(char::from_u32)
        .filter(|&c| c != '\u{0345}' && c.nfd().any(|d| d == '\u{0345}'))
    {
        let cp = u32::from(c);
        for (mi, mark) in ['\u{0301}', '\u{0323}'].into_iter().enumerate() {
            let composed = format!("p{cp:x}_{mi}_{c}{mark}");
            let decomposed: String = format!("{c}{mark}").nfd().collect();
            let reordered = format!("p{cp:x}_{mi}_{decomposed}");
            let inos = inodes_and_check(&temp.0, &[&composed, &reordered])
                .expect("APFS rejected a Greek precomposed name");
            assert_eq!(
                inos[0], inos[1],
                "expected APFS to open {composed:?} and {reordered:?} as one file"
            );
            precomposed_matched += 1;
        }
    }
    assert!(
        precomposed_matched > 0,
        "no precomposed character decomposed to U+0345"
    );
}

#[test]
fn every_letter_with_case_folds_as_apfs_folds_it() {
    let temp = TempDir::new("case");
    let mut matched = 0usize;
    for c in (1..=u32::from(char::MAX)).filter_map(char::from_u32) {
        let names = [
            format!("x{c}"),
            format!("x{}", c.to_lowercase()),
            format!("x{}", c.to_uppercase()),
        ];
        if names[0] == names[1] && names[0] == names[2] {
            continue;
        }
        // An older macOS rejects a letter that a later Unicode added.
        if let Some(inos) = inodes_and_check(&temp.0, &names.each_ref().map(String::as_str)) {
            matched += usize::from(inos.iter().all(|&ino| ino == inos[0]));
        }
    }
    assert!(
        matched > 2000,
        "too few letters opened as one file in both cases: {matched}"
    );
}
