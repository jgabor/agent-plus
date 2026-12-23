//! Which layer each repository from `REPO` in an agent's persisted home was
//! last shown from, so that the next run can tell when a rebuild moved one,
//! and no layer that one still depends on is freed.
//!
//! It is a file beside the home, in the Agentfile's line syntax:
//!
//! ```text
//! LAYER /home/agent/git/tools 0b1f63c4…
//! FREE 9829b1f2…
//! ```
//!
//! Each `LAYER` holds a repository's guest path and the digest of its layer,
//! shortened here. Each `FREE` holds the digest of a layer that none of them
//! depends on any more, and that isn't freed yet. The file appears under its
//! name complete and synced, or not at all.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use agentfile::{print_argument, read_arguments};

use crate::layers::{create_partial, is_digest, sync_up_from};

const FILE: &str = "repositories";

/// Where the store at `root` keeps the persisted state of the image that
/// `name` names, as [`names_image`](crate::names_image) says, which the
/// caller has checked.
pub fn state(root: impl AsRef<Path>, name: &str) -> PathBuf {
    root.as_ref().join("state").join(name)
}

/// The repositories in one agent's persisted home.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Repositories {
    /// The digest of each repository's layer, by its guest path.
    pub shown: BTreeMap<String, String>,
    /// The digests of the layers to free.
    pub left: BTreeSet<String>,
}

impl Repositories {
    /// Reads them from an agent's `state`, which has none if there is no
    /// file.
    pub fn read(state: &Path) -> io::Result<Repositories> {
        let path = state.join(FILE);
        let text = match fs::read_to_string(&path) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                String::new()
            }
            text => text?,
        };
        let mut read = Repositories::default();
        for line in text.lines() {
            read.read_line(line).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} has a bad line {line:?}", path.display()),
                )
            })?;
        }
        Ok(read)
    }

    fn read_line(&mut self, line: &str) -> Option<()> {
        let (word, rest) = line.split_once(' ')?;
        let mut arguments = read_arguments(rest).ok()?;
        let digest = arguments.pop().filter(|digest| is_digest(digest))?;
        match (word, &mut arguments[..]) {
            ("LAYER", [path]) => drop(self.shown.insert(std::mem::take(path), digest)),
            ("FREE", []) => drop(self.left.insert(digest)),
            _ => return None,
        }
        Some(())
    }

    /// Writes them to an agent's `state`, which is there.
    pub fn write(&self, state: &Path) -> io::Result<()> {
        let mut text = String::new();
        for (path, digest) in &self.shown {
            text.push_str(&format!("LAYER {} {digest}\n", print_argument(path)));
        }
        for digest in &self.left {
            text.push_str(&format!("FREE {digest}\n"));
        }
        let (partial, mut file) = create_partial(state, FILE)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&partial.0, state.join(FILE))?;
        sync_up_from(state)
    }
}
