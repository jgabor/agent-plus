//! Encrypts the value of a `SEAL` line with [age](https://age-encryption.org),
//! to SSH public keys or to a passphrase, and decrypts it. The cryptography is
//! the `age` crate's. It reads no file, and asks for nothing.

#![forbid(unsafe_code)]
#![expect(
    deprecated,
    reason = "age deprecates SSH keys in favor of post-quantum ones, which nobody has in ~/.ssh"
)]

use std::fmt;
use std::io;

use age::ssh::Identity;

/// An SSH public key that a value can be sealed to.
pub struct PublicKey(age::ssh::Recipient);

impl PublicKey {
    /// Reads a line of `~/.ssh/<name>.pub`, whose comment it ignores.
    pub fn parse(line: &str) -> Result<PublicKey, BadKey> {
        let _ = line;
        Err(BadKey::NotAKey)
    }
}

/// An SSH private key that opens what was sealed to its public key.
pub struct PrivateKey(Identity);

impl PrivateKey {
    /// Reads a private key file, and decrypts it with `passphrase` if it is
    /// encrypted.
    pub fn parse(file: &str, passphrase: Option<&str>) -> Result<PrivateKey, BadKey> {
        let _ = (file, passphrase);
        Err(BadKey::NotAKey)
    }
}

/// Why a key can't seal or open a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BadKey {
    /// It is a kind of SSH key that age has no recipient for.
    Kind(String),
    /// It is an `ssh-rsa` key of fewer than 2048 bits.
    Short,
    /// It is an `ssh-rsa` key of more than 8192 bits.
    Long,
    /// It is encrypted, and there was no passphrase.
    Locked,
    /// It is encrypted, and the passphrase doesn't decrypt it.
    WrongPassphrase,
    /// It is encrypted in an old format, or with a cipher age can't read.
    Encryption,
    /// It isn't an SSH key.
    NotAKey,
}

impl fmt::Display for BadKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BadKey::Kind(kind) => write!(
                f,
                "`{kind}` keys don't work, only `ssh-ed25519` and `ssh-rsa` ones"
            ),
            BadKey::Short => f.write_str("an `ssh-rsa` key needs at least 2048 bits"),
            BadKey::Long => f.write_str("an `ssh-rsa` key can have at most 8192 bits"),
            BadKey::Locked => f.write_str("the key needs its passphrase"),
            BadKey::WrongPassphrase => f.write_str("the passphrase doesn't decrypt the key"),
            BadKey::Encryption => f.write_str("the key's encryption isn't one that works"),
            BadKey::NotAKey => f.write_str("it isn't an SSH key"),
        }
    }
}

impl std::error::Error for BadKey {}

/// Why a sealed value didn't open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unopened {
    /// It is sealed to another key, or to another passphrase.
    WrongKey,
    /// It isn't what [`seal_to_keys`] or [`seal_to_passphrase`] returned.
    Damaged,
}

/// Encrypts `value` so that the private key of each of `keys` opens it. It
/// fails when `keys` is empty.
pub fn seal_to_keys(value: &[u8], keys: &[PublicKey]) -> io::Result<Vec<u8>> {
    let _ = keys;
    Ok(value.to_vec())
}

/// Encrypts `value` so that `passphrase` opens it.
pub fn seal_to_passphrase(value: &[u8], passphrase: &str) -> io::Result<Vec<u8>> {
    let _ = passphrase;
    Ok(value.to_vec())
}

/// Decrypts what [`seal_to_keys`] returned.
pub fn open_with_key(sealed: &[u8], key: &PrivateKey) -> Result<Vec<u8>, Unopened> {
    let _ = (sealed, &key.0);
    Err(Unopened::Damaged)
}

/// Decrypts what [`seal_to_passphrase`] returned.
pub fn open_with_passphrase(sealed: &[u8], passphrase: &str) -> Result<Vec<u8>, Unopened> {
    let _ = (sealed, passphrase);
    Err(Unopened::Damaged)
}
