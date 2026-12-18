//! Fetches each pinned OS layer for tests once, so that a test's store can
//! start with it, and only the tests about fetching it download it.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::{Mutex, PoisonError};

use store::Layers;

const PIN: &str = include_str!("../../../guest/os/pin.toml");
/// The level `ap build` keeps the OS layer at.
const LEVEL: i8 = 3;
/// Where a store keeps each layer, compressed and uncompressed.
const DIRECTORIES: [&str; 2] = ["zstd-layers", "plain-layers"];
/// The verified stamp inside a seed directory.
pub const STAMP: &str = "verified";

/// The layers of the `desktop` tier's OS image, lowest first.
pub const DESKTOP: [&str; 4] = ["minimal", "standard", "desktop", "compositor"];

/// How [`seed_in`] produced the seed directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seed {
    /// The verified stamp matched both layer files, without full validation.
    Stamped,
    /// Full validation passed under the lock, and the stamp was written.
    Validated,
    /// The seed was missing or invalid, so it was fetched and rebuilt.
    Rebuilt,
}

/// Puts the pinned `OS minimal` layer in the store at `root`, compressed and
/// uncompressed, as a build that fetched it leaves it.
pub fn put(root: &Path) {
    put_layer(root, "minimal");
}

/// Puts each pinned layer of the `desktop` tier's OS image in the store at
/// `root`, as [`put`] does.
pub fn put_desktop(root: &Path) {
    for name in DESKTOP {
        put_layer(root, name);
    }
}

/// The value of `key` for the OS layer `name` in `guest/os/pin.toml`, at its
/// top level for `minimal`, and in the table of its name for the others.
fn pinned(name: &str, key: &str) -> &'static str {
    crate::pinned_in(PIN, (name != "minimal").then_some(name), key)
}

/// Puts the pinned OS layer `name` in the store at `root`, as [`put`] does.
fn put_layer(root: &Path, name: &str) {
    let digest = pinned(name, "sha256");
    let seed = seed(name);
    for directory in DIRECTORIES {
        let from = seed.join(directory).join(digest);
        let to = root.join(directory).join(digest);
        fs::create_dir_all(root.join(directory)).unwrap();
        // A store replaces or removes a layer's file, and never writes into
        // it, so its stores can share one. A copy works across filesystems.
        match fs::hard_link(&from, &to) {
            Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                fs::copy(&from, &to).unwrap();
            }
            linked => linked.unwrap(),
        }
    }
}

/// A store that holds only the pinned layer `name`, checked against
/// `pin.toml` once in each process. Test binaries make and check it under a
/// lock, and its directory moves into place only when it's complete, so none
/// can use part of one, even after a killed one.
fn seed(name: &str) -> PathBuf {
    static SEEDS: Mutex<Vec<(String, PathBuf)>> = Mutex::new(Vec::new());
    let mut seeds = SEEDS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, seed)) = seeds.iter().find(|(seeded, _)| seeded == name) {
        return seed.clone();
    }
    let seed = make_seed(name);
    seeds.push((name.to_owned(), seed.clone()));
    seed
}

/// Makes the store that [`seed`] gives for `name`, unless it's complete.
fn make_seed(name: &str) -> PathBuf {
    let digest = pinned(name, "sha256");
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/guest");
    let url = pinned(name, "url");
    seed_in(&directory, digest, |download| {
        assert!(
            crate::download(curl(), url, download),
            "curl couldn't fetch the OS layer"
        );
    })
    .0
}

/// Makes the store that [`seed`] gives for `digest` in `directory`, calling
/// `fetch` to write the layer's uncompressed bytes to the given path only when
/// no valid seed is already there.
pub fn seed_in(directory: &Path, digest: &str, fetch: impl FnOnce(&Path)) -> (PathBuf, Seed) {
    let seed = directory.join(format!("os-{digest}"));
    fs::create_dir_all(directory).expect("target/guest should be writable");
    let lock = File::create(directory.join(format!("os-{digest}.lock"))).unwrap();
    lock.lock().unwrap();
    if complete(&seed, digest) {
        return (seed, Seed::Validated);
    }
    let _ = fs::remove_dir_all(&seed);
    let partial = directory.join(format!(".os-{digest}.{}", process::id()));
    let _ = fs::remove_dir_all(&partial);
    fs::create_dir_all(&partial).unwrap();
    let download = partial.join("download");
    fetch(&download);
    assert!(
        crate::digest_matches(&download, digest),
        "the downloaded OS layer doesn't match pin.toml"
    );
    let layers = Layers::new(&partial);
    let data = fs::read(&download).unwrap();
    fs::remove_file(&download).unwrap();
    assert_eq!(layers.put(&data, LEVEL).unwrap(), digest);
    drop(layers.open(digest).unwrap());
    fs::rename(&partial, &seed).unwrap();
    (seed, Seed::Rebuilt)
}

/// The `curl` command the OS layer downloads with, which `t1::download`
/// gives the rest. A download that stalls for 30 seconds fails and is
/// retried, and no retry starts after 15 minutes. A layer can hold gigabytes,
/// so a download that keeps going has no time limit.
pub fn curl() -> Command {
    let mut curl = Command::new("curl");
    curl.args(["--retry", "3", "--connect-timeout", "30"])
        .args(["--speed-limit", "1", "--speed-time", "30"])
        .args(["--retry-max-time", "900"]);
    curl
}

/// Whether `seed` holds the layer with this digest, at the level `ap build`
/// keeps it at, and both its frame and its uncompressed copy hold bytes with
/// this digest.
fn complete(seed: &Path, digest: &str) -> bool {
    let layers = Layers::new(seed);
    let plain = seed.join("plain-layers").join(digest);
    layers.level(digest).ok().flatten() == Some(LEVEL)
        && layers.get(digest).is_ok()
        && plain.is_file()
        && crate::digest_matches(&plain, digest)
}
