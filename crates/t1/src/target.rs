//! The target directory, as a test finds it while it runs. The path that
//! `env!` gives a test goes into its program's bytes, and the tree of a proof
//! is at a path of its own, so such a program would never keep a proof's
//! result.

use std::env;
use std::path::{Path, PathBuf};

/// The root of the workspace that the running test's package is in.
pub fn workspace() -> PathBuf {
    let package = env::var_os("CARGO_MANIFEST_DIR").expect("cargo names the package of a test");
    let root = Path::new(&package).ancestors().nth(2);
    root.expect("a package is in crates/").to_owned()
}

/// The workspace's target directory, which `CARGO_TARGET_DIR` can move.
pub fn directory() -> PathBuf {
    let moved = env::var_os("CARGO_TARGET_DIR").filter(|moved| !moved.is_empty());
    workspace().join(moved.unwrap_or_else(|| "target".into()))
}

/// Where tests keep files of their own, which cargo makes before it builds
/// them, and names `CARGO_TARGET_TMPDIR`.
pub fn tmp() -> PathBuf {
    directory().join("tmp")
}
