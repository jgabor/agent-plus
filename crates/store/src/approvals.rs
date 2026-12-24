//! The grants you approved, each kept with the canonical path of the
//! Agentfile you approved them for, or with the digest of an image that has
//! no local Agentfile, by SPEC.md's Grants section.
//!
//! An approval is a file named after the SHA-256 of that path or digest. Its
//! first line names the path, or the digest as `IMAGE 0b1f63c4…`, and the
//! rest is the grants' text form:
//!
//! ```text
//! AGENTFILE /home/me/notes/Agentfile
//! PATH /home/me/shared
//! NETWORK -
//! POLICY -
//! ```
//!
//! A path starts with `/`, and a digest doesn't, so no approval by one is
//! ever read as the other's.
//!
//! An approval appears complete and synced, or not at all. The last writer
//! wins.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use agentfile::{Grants, print_argument, read_arguments};

use crate::layers::{create_partial, create_private_dir, is_digest, sha256, sync_up_from};

/// What an approval is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Subject {
    /// The Agentfile at this canonical path.
    Agentfile(PathBuf),
    /// The image with this digest, which has no local Agentfile.
    Image(String),
}

impl<P: AsRef<Path> + ?Sized> From<&P> for Subject {
    /// The Agentfile at this canonical path.
    fn from(agentfile: &P) -> Self {
        Subject::Agentfile(agentfile.as_ref().to_owned())
    }
}

impl Subject {
    /// The word that starts an approval's first line, and the text after it,
    /// which keys the approval. A path must be absolute, since only a
    /// canonical one keys an approval.
    fn key(&self) -> io::Result<(&'static str, &str)> {
        let invalid = |message| Err(io::Error::new(io::ErrorKind::InvalidInput, message));
        match self {
            Subject::Agentfile(path) => match path.to_str() {
                Some(text) if path.is_absolute() => Ok(("AGENTFILE", text)),
                _ => invalid(format!(
                    "{} isn't an absolute UTF-8 path, so it can't key an approval",
                    path.display()
                )),
            },
            Subject::Image(digest) if is_digest(digest) => Ok(("IMAGE", digest)),
            Subject::Image(digest) => invalid(format!(
                "{digest:?} isn't an image's digest, so it can't key an approval"
            )),
        }
    }
}

/// The approvals in a store. Creating one touches nothing.
pub struct Approvals {
    dir: PathBuf,
}

impl Approvals {
    /// The approvals under the store root.
    pub fn new(root: impl AsRef<Path>) -> Self {
        Approvals {
            dir: root.as_ref().join("approvals"),
        }
    }

    /// The grants approved for `subject`, if any were.
    pub fn get(&self, subject: impl Into<Subject>) -> io::Result<Option<Grants>> {
        let subject = subject.into();
        let (word, key) = subject.key()?;
        let text = match fs::read_to_string(self.dir.join(sha256(key.as_bytes()))) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let invalid = |message: String| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the approval for {key}: {message}"),
            )
        };
        let (first, rest) = text.split_once('\n').unwrap_or((&text, ""));
        let named = first
            .strip_prefix(word)
            .and_then(|rest| read_arguments(rest.strip_prefix(' ')?).ok());
        if named.is_none_or(|named| named != [key]) {
            return Err(invalid(format!("line 1 isn't its `{word}` line")));
        }
        rest.parse()
            .map(Some)
            .map_err(|errors: Vec<agentfile::Error>| {
                let lines: Vec<String> = errors
                    .iter()
                    .map(|error| format!("line {}: {}", error.line + 1, error.message))
                    .collect();
                invalid(lines.join(", "))
            })
    }

    /// Stores `grants` as approved for `subject`, in place of what was
    /// approved before.
    pub fn put(&self, subject: impl Into<Subject>, grants: &Grants) -> io::Result<()> {
        let subject = subject.into();
        let (word, key) = subject.key()?;
        let text = format!("{word} {}\n{grants}", print_argument(key));
        create_private_dir(&self.dir)?;
        let name = sha256(key.as_bytes());
        let (partial, mut file) = create_partial(&self.dir, &name)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&partial.0, self.dir.join(name))?;
        sync_up_from(&self.dir)
    }
}
