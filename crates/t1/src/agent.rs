//! Builds an agent of the fake harness with a static `ap`, in a home of its
//! own that holds all the build needs, so that `ap` reads none of the
//! owner's files and fetches nothing.

use std::fs::{self, File};
use std::path::Path;
use std::process::{Command, Stdio};

use ap::fetch;
use ap::store::Store;

use crate::{guest_binary, kernel, os};

/// How long a build may take, in seconds, before `timeout` stops it.
const TIMEOUT: &str = "120";

/// Puts the pinned kernel and `OS minimal` in the store of the home `home`,
/// and the fake harness in its download cache. Returns the fake harness's
/// SHA-256 digest, which pins it in a lockfile.
pub fn prepare(home: &Path) -> String {
    let data = home.join(".local/share/ap");
    Store::new(&data)
        .put(
            fetch::kernel().sha256,
            File::open(kernel::vmlinux()).unwrap(),
        )
        .unwrap();
    os::put(&data);
    let fake = guest_binary::fake_harness();
    let harness = crate::sha256(&fake);
    let cache = home.join(".cache/ap");
    fs::create_dir_all(&cache).unwrap();
    fs::copy(&fake, cache.join(&harness)).unwrap();
    harness
}

/// Builds the agent whose build context is `dir` from `agentfile` and its
/// lockfile `lock`, with `home`, which [`prepare`] prepared, as `ap`'s only
/// environment. It approves what the Agentfile asks, in a file beside
/// `dir`. Fails unless the build succeeded, and found `OS minimal` in the
/// store, so that it downloaded nothing.
pub fn build(home: &Path, dir: &Path, agentfile: &str, lock: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("Agentfile"), agentfile).unwrap();
    fs::write(dir.join("Agentfile.lock"), lock).unwrap();
    let instructions = agentfile::parse(agentfile).unwrap();
    let grants = ap::approval::grants(&instructions, |text| {
        ap::paths::HostPath::resolve(text, dir, home)
    })
    .unwrap();
    let approved = dir.with_file_name("approved-grants");
    fs::write(&approved, grants.to_string()).unwrap();
    let built = Command::new("timeout")
        .args(["-k", "10", TIMEOUT])
        .arg(guest_binary::ap())
        .arg("build")
        .arg(format!("--approve={}", approved.display()))
        .arg(dir)
        .env_clear()
        .env("HOME", home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(built.status.code(), Some(0), "{built:?}");
    let stdout = String::from_utf8_lossy(&built.stdout);
    assert!(stdout.starts_with("hit OS minimal\n"), "{built:?}");
}
