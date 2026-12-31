//! What `crates/seal` writes and reads, checked against files that the
//! reference `age` tool, v1.4.0, encrypted, and the age format's published
//! test vectors. Every key is in `keys/`, so no test reads a real `~/.ssh`.
//!
//! Its tests read `crates/seal/tests/`.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use graviola::hashing::{Hash, Sha256};
use seal::{
    BadKey, PrivateKey, PublicKey, Unopened, open_with_key, open_with_passphrase, seal_to_keys,
    seal_to_passphrase,
};

const PASSPHRASE: &str = "correct horse";

fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(name)
}

fn public(name: &str) -> Result<PublicKey, BadKey> {
    PublicKey::parse(&fs::read_to_string(data(&format!("keys/{name}.pub"))).unwrap())
}

fn private(name: &str, passphrase: Option<&str>) -> Result<PrivateKey, BadKey> {
    PrivateKey::parse(
        &fs::read_to_string(data(&format!("keys/{name}"))).unwrap(),
        passphrase,
    )
}

/// The file of a key, with the one `good` in it changed to `bad`.
fn damaged(name: &str, good: &str, bad: &str) -> String {
    let file = fs::read_to_string(data(&format!("keys/{name}"))).unwrap();
    assert_eq!(file.matches(good).count(), 1, "{name}");
    file.replace(good, bad)
}

fn reference(name: &str) -> Vec<u8> {
    fs::read(data(&format!("reference/{name}"))).unwrap()
}

// spec(SEAL): A private key works in OpenSSH's own format, with no encryption or a cipher that age reads, such as `aes256-ctr`, the default of `ssh-keygen`.
// spec(SEAL): An `ssh-rsa` one also works in an unencrypted `PEM` file.
#[test]
fn a_private_key_opens_what_the_reference_tool_sealed_to_it() {
    for (name, passphrase) in [
        ("ed25519", None),
        ("rsa", None),
        ("ed25519_locked", Some(PASSPHRASE)),
        ("rsa_locked", Some(PASSPHRASE)),
        ("rsa_pem", None),
    ] {
        let key = private(name, passphrase).unwrap();
        let sealed = match name {
            "rsa_locked" | "rsa_pem" => reference("rsa.age"),
            _ => reference(&format!("{name}.age")),
        };
        assert_eq!(
            open_with_key(&sealed, &key),
            Ok(reference("value")),
            "{name}"
        );
    }
}

#[test]
fn a_passphrase_opens_what_the_reference_tool_sealed_to_it() {
    let sealed = reference("passphrase.age");
    assert_eq!(
        open_with_passphrase(&sealed, PASSPHRASE),
        Ok(reference("value"))
    );
    assert_eq!(
        open_with_passphrase(&sealed, "wrong"),
        Err(Unopened::WrongKey)
    );
}

#[test]
fn each_key_a_value_is_sealed_to_opens_it_and_no_other_does() {
    let sealed = seal_to_keys(
        b"value",
        &[public("ed25519").unwrap(), public("rsa").unwrap()],
    )
    .unwrap();
    assert!(!sealed.windows(5).any(|bytes| bytes == b"value"));
    for name in ["ed25519", "rsa"] {
        let key = private(name, None).unwrap();
        assert_eq!(
            open_with_key(&sealed, &key),
            Ok(b"value".to_vec()),
            "{name}"
        );
    }
    let other = private("ed25519_locked", Some(PASSPHRASE)).unwrap();
    assert_eq!(open_with_key(&sealed, &other), Err(Unopened::WrongKey));
    assert!(seal_to_keys(b"value", &[]).is_err());
}

#[test]
fn a_passphrase_opens_what_was_sealed_to_it() {
    let sealed = seal_to_passphrase(b"value", PASSPHRASE).unwrap();
    assert_eq!(
        open_with_passphrase(&sealed, PASSPHRASE),
        Ok(b"value".to_vec())
    );
}

#[test]
fn a_value_that_changed_since_it_was_sealed_is_damaged() {
    let key = private("ed25519", None).unwrap();
    let mut sealed = seal_to_keys(b"value", &[public("ed25519").unwrap()]).unwrap();
    *sealed.last_mut().unwrap() ^= 1;
    assert_eq!(open_with_key(&sealed, &key), Err(Unopened::Damaged));
    assert_eq!(open_with_key(b"value", &key), Err(Unopened::Damaged));
}

// spec(SEAL): The SSH keys that work are `ssh-ed25519` ones, and `ssh-rsa` ones of 2048 to 8192 bits.
// spec(SEAL): For another kind of key, the error names it and the kinds that work, and for an `ssh-rsa` key of another size, the size that it needs.
#[test]
fn an_ssh_key_that_does_not_work_is_named_by_its_kind() {
    for (name, kind) in [
        ("ecdsa", "ecdsa-sha2-nistp256"),
        ("ed25519_sk", "sk-ssh-ed25519@openssh.com"),
    ] {
        let error = public(name).err().unwrap();
        assert_eq!(error, BadKey::Kind(kind.to_string()));
        assert_eq!(
            error.to_string(),
            format!("`{kind}` keys don't work, only `ssh-ed25519` and `ssh-rsa` ones")
        );
    }
    // Asking for the passphrase of a key that can't work would be in vain.
    for name in ["ecdsa", "ecdsa_locked"] {
        let kind = "ecdsa-sha2-nistp256".to_string();
        assert_eq!(private(name, None).err(), Some(BadKey::Kind(kind)));
    }
    // Only the first line of a `PEM` file says its kind.
    for (header, kind) in [("EC", "ecdsa"), ("DSA", "ssh-dss")] {
        let file = format!("-----BEGIN {header} PRIVATE KEY-----\n");
        assert_eq!(
            PrivateKey::parse(&file, None).err(),
            Some(BadKey::Kind(kind.to_string()))
        );
    }
    for (name, size) in [
        ("rsa_1024", "an `ssh-rsa` key needs at least 2048 bits"),
        ("rsa_8200", "an `ssh-rsa` key can have at most 8192 bits"),
    ] {
        assert_eq!(public(name).err().unwrap().to_string(), size);
    }
    for name in ["ed25519", "rsa", "rsa_8192"] {
        assert!(public(name).is_ok(), "{name}");
    }
}

/// `age` calls such a line a kind of key that it doesn't support.
#[test]
fn a_damaged_public_key_is_not_called_a_kind_that_does_not_work() {
    let rsa = fs::read_to_string(data("keys/rsa.pub")).unwrap();
    let ed25519 = fs::read_to_string(data("keys/ed25519.pub")).unwrap();
    for line in [&rsa[..100], &rsa[..200], &ed25519[..60]] {
        assert_eq!(PublicKey::parse(line).err(), Some(BadKey::NotAKey));
    }
}

/// Each but the first two differs from a good key in a single bit, which
/// shortens its modulus to the zero byte that starts it. `age` 0.13.0 panics on
/// a number of only zero bytes, and takes the second key's `ssh-rsax` for
/// `ssh-rsa`.
#[test]
fn a_key_with_a_malformed_number_is_not_a_key() {
    for line in [
        "ssh-rsa AAAAB3NzaC1yc2EAAAABAAAAAAEB",
        "ssh-rsa AAAACHNzaC1yc2F4AAAAAQAAAAAA",
        &damaged("rsa.pub", "QABAAABAQD", "QABAAAAAQD"),
    ] {
        assert_eq!(PublicKey::parse(line).err(), Some(BadKey::NotAKey));
    }
    let file = damaged("rsa", "nNhAAABAQD", "nNhAAAAAQD");
    for file in [
        &file,
        &file.replace('\n', "\r\n"),
        // The public half, which isn't encrypted.
        &damaged("rsa_locked", "QABAAABAQD", "QABAAAAAQD"),
    ] {
        let error = PrivateKey::parse(file, None).err();
        assert_eq!(error, Some(BadKey::NotAKey));
    }
}

/// The same damage as in the test above, where only the passphrase shows it.
#[test]
fn an_encrypted_key_with_a_malformed_number_is_not_a_key() {
    let file = damaged("rsa_locked", "3HcnVT6qzx", "3HcnVT+qzx");
    let error = PrivateKey::parse(&file, Some(PASSPHRASE)).err();
    assert_eq!(error, Some(BadKey::NotAKey));
}

/// The length of the kind is wrong in each. When it is too long, `age` calls the
/// kind and what follows it, which is most of the secret key, a kind of key.
// spec(SEAL): No error shows a private key's secret bytes.
#[test]
fn the_error_for_a_damaged_private_key_shows_no_part_of_it() {
    for (name, length, bad) in [
        ("ed25519", "\nKQAAAAtz", "\nKQAAAEtz"),
        ("rsa", "+QAAAAdz", "+QAAAgdz"),
        ("rsa", "+QAAAAdz", "+QAAAABz"),
    ] {
        let error = PrivateKey::parse(&damaged(name, length, bad), None).err();
        assert_eq!(error, Some(BadKey::NotAKey), "{name}");
    }
}

// spec(SEAL): For a PKCS#8 file, an encrypted `ssh-rsa` `PEM` one, or another cipher, the error says instead that `ssh-keygen -p` rewrites the file.
#[test]
fn a_private_key_in_a_format_that_does_not_work_can_be_rewritten() {
    for name in [
        "ed25519_chacha",
        "rsa_pem_locked",
        "rsa_pkcs8",
        "rsa_pkcs8_locked",
    ] {
        let error = private(name, Some(PASSPHRASE)).err().unwrap();
        assert_eq!(
            error.to_string(),
            "the key's file has a format that doesn't work, and `ssh-keygen -p` rewrites it",
            "{name}"
        );
    }
}

#[test]
fn an_encrypted_private_key_needs_its_own_passphrase() {
    assert_eq!(private("ed25519_locked", None).err(), Some(BadKey::Locked));
    assert_eq!(
        private("ed25519_locked", Some("wrong")).err(),
        Some(BadKey::WrongPassphrase)
    );
    assert_eq!(PublicKey::parse("").err(), Some(BadKey::NotAKey));
    assert_eq!(PrivateKey::parse("", None).err(), Some(BadKey::NotAKey));
}

/// `age` is built with the packages in `stand-ins/`, so all it knows of each
/// of its messages is the ID.
#[test]
fn no_error_shows_the_id_of_a_message() {
    assert_eq!(
        age::EncryptError::MissingRecipients.to_string(),
        "err-missing-recipients"
    );
    let no_keys = seal_to_keys(b"value", &[]).unwrap_err();
    assert_eq!(no_keys.to_string(), "there is no key to seal to");
    let kind = "`ecdsa-sha2-nistp256` keys don't work, only `ssh-ed25519` and `ssh-rsa` ones";
    for (error, text) in [
        (private("ecdsa", None).err(), kind),
        (
            private("ed25519_locked", None).err(),
            "the key needs its passphrase",
        ),
        (
            private("ed25519_locked", Some("wrong")).err(),
            "the passphrase doesn't decrypt the key",
        ),
        (
            PrivateKey::parse("", None).err(),
            "it isn't a valid SSH key",
        ),
        (PublicKey::parse("").err(), "it isn't a valid SSH key"),
    ] {
        assert_eq!(error.unwrap().to_string(), text);
    }
}

/// A published test vector: what its header says, and its age file.
struct Vector {
    expect: String,
    payload: Option<String>,
    identities: Vec<String>,
    passphrases: Vec<String>,
    file: Vec<u8>,
}

fn vector(path: &Path) -> Vector {
    let bytes = fs::read(path).unwrap();
    let end = bytes.windows(2).position(|two| two == b"\n\n").unwrap();
    let header = std::str::from_utf8(&bytes[..end]).unwrap();
    let all = |key: &str| -> Vec<String> {
        header
            .lines()
            .filter_map(|line| line.strip_prefix(key)?.strip_prefix(": "))
            .map(str::to_string)
            .collect()
    };
    let mut file = bytes[end + 2..].to_vec();
    if let [compression] = &all("compressed")[..] {
        assert_eq!(compression, "zlib");
        file = miniz_oxide::inflate::decompress_to_vec_zlib(&file).unwrap();
    }
    Vector {
        expect: all("expect").remove(0),
        payload: all("payload").pop(),
        identities: all("identity"),
        passphrases: all("passphrase"),
        file,
    }
}

/// Opens a vector as the `age` crate's own API does, because its identities
/// aren't SSH keys. Returns what the vectors call the outcome, and the payload
/// it read before that.
fn read(vector: &Vector) -> (&'static str, Vec<u8>) {
    let mut identities: Vec<Box<dyn age::Identity>> = Vec::new();
    for identity in &vector.identities {
        identities.push(if identity.starts_with("AGE-SECRET-KEY-PQ-") {
            Box::new(identity.parse::<age::pq::Identity>().unwrap())
        } else {
            Box::new(identity.parse::<age::x25519::Identity>().unwrap())
        });
    }
    let opened = age::Decryptor::new_buffered(&vector.file[..])
        .and_then(|file| file.decrypt(identities.iter().map(|identity| &**identity)));
    let mut payload = Vec::new();
    let outcome = match opened {
        Ok(mut stream) => match stream.read_to_end(&mut payload) {
            Ok(_) => "success",
            Err(_) => "payload failure",
        },
        Err(age::DecryptError::NoMatchingKeys | age::DecryptError::DecryptionFailed) => "no match",
        Err(age::DecryptError::InvalidMac) => "HMAC failure",
        Err(_) => "header failure",
    };
    (outcome, payload)
}

fn hash(payload: &[u8]) -> String {
    Sha256::hash(payload)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The vectors that the `age` crate opens, although the format rejects them. It
/// still reads a stanza as its beta versions wrote one, with no short last
/// line, and the header's HMAC has to match all the same.
const LENIENT: [&str; 2] = ["stanza_missing_body", "stanza_missing_final_line"];

/// The vectors are those of `c2sp.org/CCTV/age`, at
/// `v0.0.0-20261101064804-b88c4b206254`, without the 37 `armor_*` ones,
/// because a sealed value is never armored.
#[test]
fn the_published_test_vectors_give_their_outcomes() {
    let mut wrong = Vec::new();
    let (mut others, mut passphrases) = (0, 0);
    for entry in fs::read_dir(data("vectors")).unwrap() {
        let path = entry.unwrap().path();
        let vector = vector(&path);
        let is_lenient = LENIENT.iter().any(|name| path.ends_with(name));
        let expected = if is_lenient {
            assert_eq!(vector.expect, "header failure");
            "success"
        } else {
            vector.expect.as_str()
        };
        let (outcome, payload) = if let ([], [passphrase, ..]) =
            (&vector.identities[..], &vector.passphrases[..])
        {
            passphrases += 1;
            match open_with_passphrase(&vector.file, passphrase) {
                Ok(value) => ("success", value),
                Err(Unopened::WrongKey) => ("no match", Vec::new()),
                // `seal` doesn't say which part is damaged.
                Err(Unopened::Damaged) if expected.ends_with("failure") => (expected, Vec::new()),
                Err(Unopened::Damaged) => ("damaged", Vec::new()),
            }
        } else {
            others += 1;
            read(&vector)
        };
        let is_payload = |hashed: &String| *hashed == hash(&payload);
        if outcome != expected || !vector.payload.as_ref().is_none_or(is_payload) {
            wrong.push(format!("{}: {outcome}, not {expected}", path.display()));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!((others, passphrases), (86, 24));
}
