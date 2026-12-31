//! The symlinks in an agent's persisted state, as a run starts, which its
//! `PERMISSIONS` rules follow, from SPEC.md's `PERMISSIONS` section. The way
//! to the working directory of the session that `--resume` looks for follows
//! them too, and those in the image, from SPEC.md's `PERSIST across harnesses`.
//!
//! Only the records of a share of kept state say that a path is a symlink,
//! because its tree holds a file there. A home from `PERSIST home` is an
//! overlay's upper layer, so it shows a symlink of the image's too, where
//! nothing that the agent wrote hides it.

use std::ffi::OsString;
use std::io::{Read, Seek};
use std::os::unix::ffi::OsStringExt;

use guest::share::UPPER;

use super::branch::below;
use super::kept::{drop_lost, read_upper};
use super::*;

/// The target of each symlink in a directory of persisted state, by its path
/// beneath that directory.
#[derive(Debug, Default)]
pub struct Symlinks(BTreeMap<Vec<u8>, PathBuf>);

impl Symlinks {
    /// Those that the share of kept state in the directory `state` shows the
    /// next run.
    pub fn kept(state: &Path) -> io::Result<Symlinks> {
        Symlinks::default().under(state, "")
    }

    /// Those that the next run sees in the home that the directory `state`
    /// keeps, over what `layers`, an image's from the bottom up, hold at the
    /// guest path `home`.
    pub fn home<R: Read + Seek>(
        state: &Path,
        layers: impl IntoIterator<Item = io::Result<R>>,
        home: &str,
    ) -> io::Result<Symlinks> {
        let mut lower = Symlinks::default();
        for layer in layers {
            erofs::walk(&mut layer?, home.as_bytes(), &mut |path, entry| {
                // It takes the place of what a layer below has here, and
                // only a directory shows what one has beneath.
                lower.0.remove(path);
                if !matches!(entry, erofs::Entry::Dir { .. }) {
                    let hidden: Vec<_> = (lower.0.range(below(path)))
                        .map(|(path, _)| path.clone())
                        .collect();
                    for path in hidden {
                        lower.0.remove(&path);
                    }
                }
                if let erofs::Entry::Symlink { target } = entry {
                    lower.0.insert(path.to_vec(), target_path(target));
                }
                Ok(true)
            })?;
        }
        lower.under(state, UPPER)
    }

    /// These, where the agent's entries beneath `root` in the share of kept
    /// state in the directory `state` leave them, and the agent's own.
    fn under(mut self, state: &Path, root: &str) -> io::Result<Symlinks> {
        let all = read_upper(&records::read(state)?).map_err(io::Error::other)?;
        let beneath_root = |path: &[u8]| {
            let mut at = root.as_bytes().to_vec();
            join(&mut at, path);
            at
        };
        // Only the records at and above a symlink say whether it shows. The
        // tree can hold far more files, and looking each one up is slow.
        let links = (all.entries.iter())
            .filter(|(_, entry)| matches!(entry, Entry::Symlink { .. }))
            .map(|(at, _)| at.clone())
            .chain(self.0.keys().map(|path| beneath_root(path)));
        let mut records = Records::default();
        for link in links {
            for at in parents(&link).chain([&link[..]]) {
                if let Some(entry) = all.entries.get(at) {
                    records.entries.insert(at.to_vec(), entry.clone());
                }
            }
        }
        drop_lost(&mut records, state)?;
        self.0
            .retain(|path, _| matches!(records.view(&beneath_root(path)), View::Yours));
        for (at, entry) in &records.entries {
            let path = match root {
                "" => Some(&at[..]),
                root => at
                    .strip_prefix(root.as_bytes())
                    .and_then(|path| path.strip_prefix(b"/")),
            };
            if let (Some(path), Entry::Symlink { target }) = (path, entry)
                && matches!(records.view(at), View::Agent(_))
            {
                self.0.insert(path.to_vec(), target_path(target.clone()));
            }
        }
        Ok(self)
    }

    /// The target of the symlink at `path`, if one is there.
    pub fn at(&self, path: &Path) -> Option<PathBuf> {
        self.0.get(path.as_os_str().as_bytes()).cloned()
    }

    /// Each symlink beneath `path`, which is empty for the directory itself.
    /// It asks `looks_at` about each one, and with `true`, about each
    /// directory on the way to it, and leaves out what that refuses, as
    /// [`crate::paths::symlinks_beneath`] does.
    pub fn beneath(&self, path: &Path, looks_at: impl Fn(&Path, bool) -> bool) -> Vec<PathBuf> {
        let path = path.as_os_str().as_bytes();
        (self.0.range(below(path)))
            .map(|(link, _)| link)
            .filter(|link| {
                (parents(link).filter(|dir| dir.len() > path.len()))
                    .all(|dir| looks_at(bytes_path(dir), true))
                    && looks_at(bytes_path(link), false)
            })
            .map(|link| bytes_path(link).to_owned())
            .collect()
    }
}

/// The target of the symlink that `layers`, an image's from the bottom up,
/// show at the guest path `path`, if one is there. It reads only the
/// directories on the way, and no layer below the one that decides.
pub fn image_symlink<R: Read + Seek>(
    layers: impl DoubleEndedIterator<Item = io::Result<R>>,
    path: &Path,
) -> io::Result<Option<PathBuf>> {
    for layer in layers.rev() {
        let mut layer = layer?;
        // The nearest entry to `path` that this layer has, at it or above.
        for at in path.ancestors() {
            let (mut directory, mut link) = (false, None);
            let there = erofs::walk(&mut layer, at.as_os_str().as_bytes(), &mut |_, entry| {
                match entry {
                    erofs::Entry::Dir { .. } => directory = true,
                    erofs::Entry::Symlink { target } => link = Some(target_path(target)),
                    erofs::Entry::File { .. } => {}
                }
                Ok(false)
            })?;
            if !there {
                continue;
            }
            if at == path {
                return Ok(link);
            }
            if !directory {
                // It hides what a layer below has beneath it.
                return Ok(None);
            }
            break;
        }
    }
    Ok(None)
}

fn target_path(target: Vec<u8>) -> PathBuf {
    PathBuf::from(OsString::from_vec(target))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An image that holds each of `entries` beneath `/home/agent`: a
    /// symlink to its target, or a file, with the directories above it.
    fn image(entries: &[(&str, Option<&str>)]) -> io::Result<io::Cursor<Vec<u8>>> {
        let dir = || erofs::Dir {
            mode: 0o755,
            entries: BTreeMap::new(),
        };
        let mut root = dir();
        for (path, target) in entries {
            let path = format!("home/agent/{path}");
            let (above, name) = path.rsplit_once('/').unwrap();
            let mut into = &mut root;
            for name in above.split('/') {
                let next = (into.entries)
                    .entry(name.into())
                    .or_insert_with(|| erofs::Node::Dir(dir()));
                let erofs::Node::Dir(next) = next else {
                    panic!("{path} is beneath a file");
                };
                into = next;
            }
            let node = match target {
                Some(target) => erofs::Node::Symlink(erofs::Symlink {
                    mode: 0o777,
                    target: target.as_bytes().to_vec(),
                }),
                None => erofs::Node::File(erofs::File {
                    mode: 0o644,
                    size: 0,
                    content: Box::new(io::empty()),
                }),
            };
            into.entries.insert(name.into(), node);
        }
        let mut image = Vec::new();
        erofs::write(root, &mut image).unwrap();
        Ok(io::Cursor::new(image))
    }

    /// A directory of persisted state with `records`, whose tree holds each
    /// path that they add.
    fn state(name: &str, records: &str) -> PathBuf {
        let state = std::env::temp_dir().join(format!("ap-links-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        let tree = state.join("tree");
        fs::create_dir_all(&tree).unwrap();
        fs::write(state.join("records"), records).unwrap();
        for line in records.lines() {
            let (word, path) = line.split_once(" \"").unwrap();
            let path = tree.join(path.split('"').next().unwrap());
            match word {
                "DIR" => fs::create_dir(path).unwrap(),
                "FILE" | "SYMLINK" | "CHAR" => fs::write(path, "").unwrap(),
                _ => {}
            }
        }
        state
    }

    fn shown(symlinks: &Symlinks) -> Vec<(&str, &str)> {
        (symlinks.0.iter())
            .map(|(path, target)| (str::from_utf8(path).unwrap(), target.to_str().unwrap()))
            .collect()
    }

    // spec(PERMISSIONS): A `-` rule follows the symlinks in persisted state in the same way, both those that an earlier run left and those that come from the image.
    #[test]
    fn a_home_shows_the_image_s_symlinks_that_nothing_hides() {
        let state = state(
            "home",
            "DIR \"work\" 755\nSYMLINK \"work/x\" \"y\"\nDIR \"upper\" 755\n\
             SYMLINK \"upper/new\" \"made\"\nSYMLINK \"upper/moved\" \"now\"\n\
             CHAR \"upper/deleted\" 0 0 0\nFILE \"upper/written\" 644\n\
             DIR \"upper/merged\" 755\nSYMLINK \"upper/merged/c\" \"home\"\n\
             DIR \"upper/opaque\" 755\nXATTR \"upper/opaque\" \"trusted.overlay.opaque\" \"y\"\n\
             SYMLINK \"upper/opaque/b\" \"home\"\n",
        );
        let below = image(&[
            ("replaced", Some("below")),
            ("filed", Some("below")),
            ("entered", Some("below")),
            ("closed/a", Some("below")),
            ("closed/b/c", Some("below")),
            ("closed.d", Some("below")),
            ("merged/a", Some("below")),
            ("moved", Some("below")),
            ("deleted", Some("below")),
            ("written", Some("below")),
            ("opaque/a", Some("below")),
        ]);
        let above = image(&[
            ("replaced", Some("above")),
            ("filed", None),
            ("entered/file", None),
            ("closed", None),
            ("merged/b", Some("above")),
        ]);
        let home = Symlinks::home(&state, [below, above], "/home/agent").unwrap();
        fs::remove_dir_all(&state).unwrap();
        assert_eq!(
            shown(&home),
            [
                ("closed.d", "below"),
                ("merged/a", "below"),
                ("merged/b", "above"),
                ("merged/c", "home"),
                ("moved", "now"),
                ("new", "made"),
                ("opaque/b", "home"),
                ("replaced", "above"),
            ]
        );
        assert_eq!(home.at(Path::new("moved")), Some("now".into()));
        assert_eq!(home.at(Path::new("deleted")), None);
        assert_eq!(home.at(Path::new("")), None);
    }

    #[test]
    fn an_image_shows_a_symlink_that_no_layer_above_hides() {
        let mut layers = [
            image(&[
                ("kept/a", Some("below")),
                ("replaced", Some("below")),
                ("filed", Some("below")),
                ("entered", Some("below")),
                ("closed/a", Some("below")),
            ]),
            image(&[("closed", None), ("replaced", Some("above"))]),
            image(&[
                ("filed", None),
                ("entered/file", None),
                ("closed/file", None),
                ("kept/file", None),
            ]),
        ]
        .map(Result::unwrap);
        for (path, target) in [
            ("kept/a", Some("below")),
            ("replaced", Some("above")),
            ("filed", None),
            ("entered", None),
            ("closed/a", None),
            ("missing", None),
            ("kept", None),
        ] {
            let path = Path::new("/home/agent").join(path);
            let found = image_symlink(layers.iter_mut().map(Ok), &path).unwrap();
            assert_eq!(found, target.map(PathBuf::from), "{}", path.display());
        }
        let root = image_symlink(layers.iter_mut().map(Ok), Path::new("/")).unwrap();
        assert_eq!(root, None);
    }

    // A power loss can take what the agent wrote from the tree, and leave the
    // records of it. The run then shows what the image has there.
    // spec(PERMISSIONS): A `-` rule follows the symlinks in persisted state in the same way, both those that an earlier run left and those that come from the image.
    #[test]
    fn a_home_shows_the_image_s_symlinks_where_the_tree_lost_what_hid_them() {
        let state = state(
            "lost",
            "DIR \"upper\" 755\nFILE \"upper/filed\" 644\nSYMLINK \"upper/linked\" \"home\"\n\
             SYMLINK \"upper/new\" \"home\"\nSYMLINK \"upper/stays\" \"home\"\n\
             CHAR \"upper/deleted\" 0 0 0\nDIR \"upper/dir\" 755\n\
             XATTR \"upper/dir\" \"trusted.overlay.opaque\" \"y\"\n\
             SYMLINK \"upper/dir/b\" \"home\"\nCHAR \"upper/dir/c\" 0 0 0\n",
        );
        let home = || {
            let image = image(&[
                ("filed", Some("image")),
                ("linked", Some("image")),
                ("stays", Some("image")),
                ("deleted", Some("image")),
                ("dir/a", Some("image")),
                ("dir/c", Some("image")),
            ]);
            Symlinks::home(&state, [image], "/home/agent").unwrap()
        };
        assert_eq!(
            shown(&home()),
            [
                ("dir/b", "home"),
                ("linked", "home"),
                ("new", "home"),
                ("stays", "home"),
            ]
        );
        let upper = state.join("tree/upper");
        // The next server makes the empty file of `deleted` again, because
        // its directory is there.
        for lost in ["filed", "linked", "new", "deleted"] {
            fs::remove_file(upper.join(lost)).unwrap();
        }
        fs::remove_dir_all(upper.join("dir")).unwrap();
        let home = home();
        fs::remove_dir_all(&state).unwrap();
        assert_eq!(
            shown(&home),
            [
                ("dir/a", "image"),
                ("dir/c", "image"),
                ("filed", "image"),
                ("linked", "image"),
                ("stays", "home"),
            ]
        );
    }

    // The guest reaches a path one directory at a time, so the agent can make
    // one that is too long for the host to look up at once.
    #[test]
    fn persisted_state_shows_a_symlink_at_a_path_too_long_to_look_up() {
        let state = state("long", "");
        let tree = state.join("tree");
        let half = |name: &str| vec![name.repeat(100); libc::PATH_MAX as usize / 200 + 1].join("/");
        let (above, beneath) = (half("a"), half("b"));
        let (first, last) = ("b".repeat(100), format!("{above}/{beneath}/x"));
        let mut records = String::new();
        for dir in parents(last.as_bytes()) {
            records += &format!("DIR \"{}\" 755\n", str::from_utf8(dir).unwrap());
        }
        records += &format!("SYMLINK \"{last}\" \"t\"\n");
        fs::write(state.join("records"), records).unwrap();
        fs::create_dir_all(tree.join(&above)).unwrap();
        fs::create_dir_all(tree.join(&beneath)).unwrap();
        let (link, moved) = (
            tree.join(&beneath).join("x"),
            tree.join(&above).join(&first),
        );
        // Each half can be looked up, so the lower one is made, and loses the
        // symlink, before it moves into place.
        let mut kept = Vec::new();
        for lost in [false, true] {
            match lost {
                false => fs::write(&link, "").unwrap(),
                true => fs::remove_file(&link).unwrap(),
            }
            fs::rename(tree.join(&first), &moved).unwrap();
            kept.push(Symlinks::kept(&state).map(|kept| kept.0.into_keys().collect::<Vec<_>>()));
            fs::rename(&moved, tree.join(&first)).unwrap();
        }
        fs::remove_dir_all(&state).unwrap();
        let kept: Vec<_> = kept.into_iter().map(Result::unwrap).collect();
        assert_eq!(kept, [vec![last.into_bytes()], vec![]]);
    }

    #[test]
    fn persisted_state_lists_the_symlinks_beneath_a_directory() {
        let state = state(
            "beneath",
            "DIR \"a\" 755\nSYMLINK \"a/x\" \"t\"\nDIR \"a/b\" 755\nSYMLINK \"a/b/y\" \"t\"\n\
             SYMLINK \"a/b/z\" \"t\"\nSYMLINK \"ab\" \"t\"\nSYMLINK \"gone\" \"t\"\nDELETE \"gone\"\n",
        );
        let kept = Symlinks::kept(&state).unwrap();
        fs::remove_dir_all(&state).unwrap();
        let beneath = |path: &str, refused: Option<(&str, bool)>| {
            let looks_at =
                |at: &Path, directory: bool| Some((at.to_str().unwrap(), directory)) != refused;
            kept.beneath(Path::new(path), looks_at)
        };
        let paths = |paths: &[&str]| paths.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(beneath("", None), paths(&["a/b/y", "a/b/z", "a/x", "ab"]));
        assert_eq!(beneath("a", None), paths(&["a/b/y", "a/b/z", "a/x"]));
        assert_eq!(beneath("a", Some(("a/b", true))), paths(&["a/x"]));
        assert_eq!(
            beneath("a", Some(("a/x", false))),
            paths(&["a/b/y", "a/b/z"])
        );
        // It asks nothing about the directory itself.
        assert_eq!(
            beneath("a/b", Some(("a/b", true))),
            paths(&["a/b/y", "a/b/z"])
        );
        assert!(beneath("a/x", None).is_empty());
    }

    #[test]
    fn state_that_no_run_wrote_shows_no_symlink_and_bad_records_are_an_error() {
        let state = state("none", "BOGUS \"a\"\n");
        assert!(Symlinks::kept(&state).is_err());
        fs::remove_file(state.join("records")).unwrap();
        assert!(shown(&Symlinks::kept(&state).unwrap()).is_empty());
        fs::remove_dir_all(&state).unwrap();
    }
}
