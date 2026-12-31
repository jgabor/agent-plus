//! Encrypts the value of a `SEAL` line with [age](https://age-encryption.org),
//! to SSH public keys or to a passphrase, and decrypts it. The cryptography is
//! the `age` crate's. It reads no file, and asks for nothing.

#![forbid(unsafe_code)]
#![expect(
    deprecated,
    reason = "age deprecates SSH keys in favor of post-quantum ones, which nobody has in ~/.ssh"
)]

use std::fmt;
use std::io::{self, Read, Write};
use std::panic::{self, AssertUnwindSafe};

use age::secrecy::SecretString;
use age::ssh::{Identity, ParseRecipientKeyError, Recipient};
use age::{DecryptError, Decryptor, Encryptor, scrypt};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;

/// The scrypt work factor of a value sealed to a passphrase, as a power of
/// two, which is the one the reference `age` tool uses. It doesn't depend on
/// the machine that seals, because another one may open the value.
const WORK: u8 = 18;
/// The most work that opening a value may take. The reference `age` tool has
/// the same limit.
const MOST_WORK: u8 = 22;

/// An SSH public key that a value can be sealed to.
pub struct PublicKey(Recipient);

impl PublicKey {
    /// Reads a line of `~/.ssh/<name>.pub`, whose comment it ignores.
    pub fn parse(line: &str) -> Result<PublicKey, BadKey> {
        if line.strip_prefix("ssh-rsa ").is_some_and(has_zero_bytes) {
            return Err(BadKey::NotAKey);
        }
        Ok(PublicKey(line.parse()?))
    }
}

/// An SSH private key that opens what was sealed to its public key.
pub struct PrivateKey(Identity);

impl PrivateKey {
    /// Reads a private key file, and decrypts it with `passphrase` if it is
    /// encrypted.
    pub fn parse(file: &str, passphrase: Option<&str>) -> Result<PrivateKey, BadKey> {
        if has_zero_bytes(&file.lines().skip(1).collect::<String>()) {
            return Err(BadKey::NotAKey);
        }
        let key = Identity::from_buffer(file.as_bytes(), None).map_err(|_| {
            match file.lines().next() {
                Some("-----BEGIN EC PRIVATE KEY-----") => BadKey::Kind("ecdsa".to_string()),
                Some("-----BEGIN DSA PRIVATE KEY-----") => BadKey::Kind("ssh-dss".to_string()),
                // PKCS#8, which can hold any kind.
                Some("-----BEGIN PRIVATE KEY-----" | "-----BEGIN ENCRYPTED PRIVATE KEY-----") => {
                    BadKey::Format
                }
                _ => BadKey::NotAKey,
            }
        })?;
        // An encrypted key's public half isn't, so this needs no passphrase.
        Recipient::try_from(key.clone())?;
        let Identity::Encrypted(locked) = key else {
            return Ok(PrivateKey(key));
        };
        let passphrase = passphrase.ok_or(BadKey::Locked)?;
        // `has_zero_bytes` can't look inside an encrypted key, and only age
        // decrypts one. Rust still prints the panic's message.
        let passphrase = SecretString::from(passphrase);
        panic::catch_unwind(AssertUnwindSafe(|| locked.decrypt(passphrase)))
            .map_err(|_| BadKey::NotAKey)?
            .map(|key| PrivateKey(key.into()))
            .map_err(|_| BadKey::WrongPassphrase)
    }
}

/// Whether an `ssh-rsa` key in the base64 that `text` starts with has a number
/// of only zero bytes, which age 0.13.0 panics on. SSH writes zero as no bytes
/// at all.
fn has_zero_bytes(text: &str) -> bool {
    let is_base64 = |c: char| c.is_ascii_alphanumeric() || c == '+' || c == '/';
    let end = text.find(|c| !is_base64(c)).unwrap_or(text.len());
    // What doesn't decode here doesn't in age, which says so.
    let Ok(key) = STANDARD_NO_PAD.decode(&text[..end]) else {
        return false;
    };
    // An OpenSSH private key holds the public one too, so the kind twice. age
    // ignores what follows `ssh-rsa` in the kind.
    (0..key.len())
        .filter_map(|at| ssh_string(&key[at..]))
        .filter(|(kind, _)| kind.starts_with(b"ssh-rsa"))
        .any(|(_, mut rest)| {
            let next = || {
                let (number, after) = ssh_string(rest)?;
                rest = after;
                Some(number)
            };
            // The most numbers that follow a kind, which are a private key's.
            std::iter::from_fn(next)
                .take(6)
                .any(|number| !number.is_empty() && number.iter().all(|byte| *byte == 0))
        })
}

/// Splits off the string that `bytes` starts with, whose length SSH writes in
/// front of it.
fn ssh_string(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (length, rest) = bytes.split_first_chunk()?;
    rest.split_at_checked(u32::from_be_bytes(*length) as usize)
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
    /// Its file has a format, or a cipher, that age can't read.
    Format,
    /// It isn't an SSH key, or it is damaged.
    NotAKey,
}

impl From<ParseRecipientKeyError> for BadKey {
    fn from(error: ParseRecipientKeyError) -> BadKey {
        match error {
            // age says this of a damaged key too, whose kind can be one that
            // works, or can run on into the secret key.
            ParseRecipientKeyError::Unsupported(kind)
                if !kind.is_empty()
                    && kind.bytes().all(|byte| byte.is_ascii_graphic())
                    && !["ssh-ed25519", "ssh-rsa"].contains(&&*kind) =>
            {
                BadKey::Kind(kind)
            }
            ParseRecipientKeyError::RsaModulusTooSmall => BadKey::Short,
            ParseRecipientKeyError::RsaModulusTooLarge => BadKey::Long,
            // Only a private key whose encryption age can't read gives this.
            ParseRecipientKeyError::Ignore => BadKey::Format,
            _ => BadKey::NotAKey,
        }
    }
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
            BadKey::Format => f.write_str(
                "the key's file has a format that doesn't work, and `ssh-keygen -p` rewrites it",
            ),
            BadKey::NotAKey => f.write_str("it isn't a valid SSH key"),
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
    seal(value, keys.iter().map(|key| &key.0 as &dyn age::Recipient))
}

/// Encrypts `value` so that `passphrase` opens it.
pub fn seal_to_passphrase(value: &[u8], passphrase: &str) -> io::Result<Vec<u8>> {
    let mut recipient = scrypt::Recipient::new(SecretString::from(passphrase));
    recipient.set_work_factor(WORK);
    seal(value, [&recipient as &dyn age::Recipient].into_iter())
}

fn seal<'a>(value: &[u8], to: impl Iterator<Item = &'a dyn age::Recipient>) -> io::Result<Vec<u8>> {
    // The text of age's own error is only a message ID, because of
    // `stand-ins/`. Its other errors are for recipients that don't mix, which
    // no caller passes.
    let mut writer = Encryptor::with_recipients(to)
        .map_err(|_| io::Error::other("there is no key to seal to"))?
        .wrap_output(Vec::new())?;
    writer.write_all(value)?;
    writer.finish()
}

/// Decrypts what [`seal_to_keys`] returned.
pub fn open_with_key(sealed: &[u8], key: &PrivateKey) -> Result<Vec<u8>, Unopened> {
    open(sealed, &key.0)
}

/// Decrypts what [`seal_to_passphrase`] returned.
pub fn open_with_passphrase(sealed: &[u8], passphrase: &str) -> Result<Vec<u8>, Unopened> {
    let mut identity = scrypt::Identity::new(SecretString::from(passphrase));
    identity.set_max_work_factor(MOST_WORK);
    open(sealed, &identity)
}

fn open(sealed: &[u8], with: &dyn age::Identity) -> Result<Vec<u8>, Unopened> {
    let mut value = Vec::new();
    Decryptor::new_buffered(sealed)
        .and_then(|sealed| sealed.decrypt([with].into_iter()))
        .map_err(|e| match e {
            DecryptError::NoMatchingKeys | DecryptError::DecryptionFailed => Unopened::WrongKey,
            _ => Unopened::Damaged,
        })?
        .read_to_end(&mut value)
        .map_err(|_| Unopened::Damaged)?;
    Ok(value)
}
