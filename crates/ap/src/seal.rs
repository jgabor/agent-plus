//! Seals the values of an agent's `SEAL` lines, from SPEC.md's SEAL section:
//! who can open them, when a rebuild keeps the ciphertext it has, and the key
//! of the hash that tells. The `seal` crate encrypts them.
//!
//! The recipients are the SSH public keys in `~/.config/ap/recipients`, or a
//! passphrase when there is no such file. The store keeps each ciphertext with
//! a hash of what it was sealed from, which its `seal-key` keys. Without that
//! key, the hash doesn't help anyone who guesses at a value, and no image
//! holds either.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use ::seal::{PublicKey, seal_to_keys, seal_to_passphrase};
use graviola::hashing::{Sha256, hmac::Hmac};

/// How many bytes the key of the hash has, as many as its output.
const KEY_BYTES: usize = 32;

/// Who can open what a build seals.
pub enum Recipients {
    /// Whoever has the private key of one of these. Each name is the key
    /// without its comment, in order, and once.
    Keys {
        names: Vec<String>,
        keys: Vec<PublicKey>,
    },
    /// Whoever knows a passphrase that you are asked for.
    Passphrase,
}

impl Recipients {
    /// Reads the file of SSH public keys at `path`, one on each line. Without
    /// that file, it is a passphrase.
    pub fn read(path: &Path) -> Result<Recipients, String> {
        let shown = path.display();
        let text = match fs::read(path) {
            // A comment can be in any encoding, and a key is ASCII.
            Ok(text) => String::from_utf8_lossy(&text).into_owned(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Recipients::Passphrase);
            }
            Err(error) => return Err(format!("can't read {shown}: {error}")),
        };
        let mut found = BTreeMap::new();
        for (number, line) in (1..).zip(text.lines()) {
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let key = PublicKey::parse(line).map_err(|bad| format!("{shown}:{number}: {bad}"))?;
            let name: Vec<&str> = line.split_whitespace().take(2).collect();
            found.insert(name.join(" "), key);
        }
        if found.is_empty() {
            return Err(format!(
                "{shown} has no key. Add an SSH public key, or remove the file to seal with a passphrase"
            ));
        }
        let (names, keys) = found.into_iter().unzip();
        Ok(Recipients::Keys { names, keys })
    }
}

/// A sealed value.
pub struct Sealed {
    /// What [`seal`] looks the ciphertext up by when it has the same value and
    /// recipients again.
    pub hash: String,
    pub ciphertext: Vec<u8>,
}

/// Seals each of `values`, which has its name and its bytes, to `recipients`.
/// It keeps the ciphertext that `kept` finds by its hash, and seals the rest.
/// One passphrase opens all of them, so if it has to `ask` for one, it seals
/// each value again. The store is at `root`.
pub fn seal(
    root: &Path,
    recipients: &Recipients,
    values: &[(&str, Vec<u8>)],
    kept: impl Fn(&str) -> Option<Vec<u8>>,
    ask: impl FnOnce() -> Result<String, String>,
) -> Result<Vec<Sealed>, String> {
    let key = hash_key(root)
        .map_err(|error| format!("ap: can't keep a key in {}: {error}", root.display()))?;
    let hashes: Vec<String> = (values.iter())
        .map(|(name, value)| hash(&key, name, value, recipients))
        .collect();
    let found = hashes.iter().map(|hash| kept(hash));
    let ciphertexts: io::Result<Vec<Vec<u8>>> = match recipients {
        Recipients::Keys { keys, .. } => (found.zip(values))
            .map(|(found, (_, value))| found.map_or_else(|| seal_to_keys(value, keys), Ok))
            .collect(),
        Recipients::Passphrase => match found.collect::<Option<Vec<_>>>() {
            Some(all) => Ok(all),
            None => {
                let passphrase = ask()?;
                (values.iter())
                    .map(|(_, value)| seal_to_passphrase(value, &passphrase))
                    .collect()
            }
        },
    };
    let ciphertexts = ciphertexts.map_err(|error| format!("ap: can't seal a value: {error}"))?;
    Ok((hashes.into_iter().zip(ciphertexts))
        .map(|(hash, ciphertext)| Sealed { hash, ciphertext })
        .collect())
}

/// The hash of a value and of who can open it. It covers the value's name, so
/// that two secrets with one value keep a ciphertext each.
fn hash(key: &[u8], name: &str, value: &[u8], recipients: &Recipients) -> String {
    let mut hash = Hmac::<Sha256>::new(key);
    let mut field = |bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    };
    field(name.as_bytes());
    field(value);
    if let Recipients::Keys { names, .. } = recipients {
        for name in names {
            field(name.as_bytes());
        }
    }
    let hash = hash.finish();
    hash.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The key of the store's hashes, which only you can read: random bytes that
/// the first build to need them makes. Builds take turns, so that they all get
/// the same ones. A file that a killed build left short is made again.
fn hash_key(root: &Path) -> io::Result<[u8; KEY_BYTES]> {
    ::store::create_private_dir(root)?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(root.join("seal-key"))?;
    file.lock()?;
    let mut found = Vec::new();
    file.read_to_end(&mut found)?;
    if let Ok(key) = found.try_into() {
        return Ok(key);
    }
    let mut key = [0; KEY_BYTES];
    graviola::random::fill(&mut key).map_err(io::Error::other)?;
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(&key)?;
    file.sync_all()?;
    Ok(key)
}
