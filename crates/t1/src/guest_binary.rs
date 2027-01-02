//! Finds or builds programs that run inside a guest, which are static musl
//! binaries for the host's own architecture, but for the compositor. The
//! gate's `cargo test` builds for the GNU target, so tests ask for them. The
//! gate builds each before the tests start, as
//! `[workspace.metadata.guest-programs]` in the root manifest says, and a test
//! finds it. In a test run by hand, each program builds once
//! in a process, which every test of it shares.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, PoisonError};

use super::target;

const TARGET: &str = if cfg!(target_arch = "aarch64") {
    "aarch64-unknown-linux-musl"
} else {
    "x86_64-unknown-linux-musl"
};
/// The compositor links libxkbcommon, which a static binary can't.
const DYNAMIC: &str = if cfg!(target_arch = "aarch64") {
    "aarch64-unknown-linux-gnu"
} else {
    "x86_64-unknown-linux-gnu"
};

/// The path of each program that the gate built for this process's tests,
/// joined as `PATH` is, and empty if it built none. Nothing sets it for a test
/// run by hand.
const BUILT: &str = "XTASK_GUEST_PROGRAMS";

/// Finds or builds the binary `name` of this package, and returns its path.
pub fn build(name: &str) -> PathBuf {
    build_in("t1", name)
}

/// Finds or builds `ap` itself, which boots as its own guest's init.
pub fn ap() -> PathBuf {
    build_in("ap", "ap")
}

/// Finds or builds the `ap` that a user starts on this host. On Linux it is
/// [`ap`]. On a Mac it is a program for macOS with [`ap`] inside, signed so
/// that it may start a VM.
pub fn host_ap() -> PathBuf {
    let guest = ap();
    if cfg!(target_os = "linux") {
        return guest;
    }
    once("ap", "the host's ap", || {
        let program = build_for_host("ap", "ap", |cargo| {
            cargo.env("AP_GUEST", guest);
        });
        // This signs the program, and then starts it.
        let signed = Command::new(target::workspace().join("harness/sign-macos.sh"))
            .arg(&program)
            .arg("--version")
            .output()
            .expect("the program that signs should run");
        assert!(signed.status.success(), "{signed:?}");
        program
    })
}

/// Finds or builds the fake harness, which stands in for a coding agent in the
/// guest.
pub fn fake_harness() -> PathBuf {
    build_in("fake-harness", "fake-harness")
}

/// Finds or builds the fake upstream, which stands in for a server on your
/// host, and runs there. So on a Mac it is a program for macOS.
pub fn fake_upstream() -> PathBuf {
    let name = "fake-upstream";
    match cfg!(target_os = "linux") {
        true => build_in(name, name),
        false => once(name, name, || build_for_host(name, name, |_| {})),
    }
}

/// Finds or builds the fake client, which stands in for a tool of yours that
/// speaks the control API.
pub fn fake_client() -> PathBuf {
    build_in("fake-client", "fake-client")
}

/// Finds or builds the compositor, which runs with the host's dynamic loader
/// and the libraries it finds.
pub fn compositor() -> PathBuf {
    once("compositor", "compositor", || {
        find_or_build("compositor", "compositor", DYNAMIC)
    })
}

fn build_in(package: &str, name: &str) -> PathBuf {
    once(package, name, || find_or_build(package, name, TARGET))
}

fn find_or_build(package: &str, name: &str, target: &str) -> PathBuf {
    let Some(built) = env::var_os(BUILT) else {
        return cargo_build(package, name, target);
    };
    find(&built, name).unwrap_or_else(|| {
        panic!(
            "the gate built no `{name}`. Name `{package}` for this test's package in `[workspace.metadata.guest-programs]`"
        )
    })
}

/// The program `name` among those that the gate built.
fn find(built: &OsStr, name: &str) -> Option<PathBuf> {
    env::split_paths(built).find(|program| program.file_name() == Some(OsStr::new(name)))
}

/// The path that `build` returned the first time this process asked for
/// `name` of `package`. Another test that asks meanwhile waits for it.
fn once(package: &str, name: &str, build: impl FnOnce() -> PathBuf) -> PathBuf {
    static BUILT: Mutex<BTreeMap<(String, String), PathBuf>> = Mutex::new(BTreeMap::new());
    // A build that panicked put nothing in the map, so the next ask builds.
    let mut built = BUILT.lock().unwrap_or_else(PoisonError::into_inner);
    let key = (package.to_owned(), name.to_owned());
    built.entry(key).or_insert_with(build).clone()
}

fn cargo_build(package: &str, name: &str, target: &str) -> PathBuf {
    let target_directory = target::directory().join("t1-guest");
    cargo(package, name, &target_directory, |cargo| {
        cargo.args(["--target", target]);
    });
    target_directory.join(target).join("debug").join(name)
}

/// Builds `name` of `package` for this host, with what `set` adds, and
/// returns its path.
fn build_for_host(package: &str, name: &str, set: impl FnOnce(&mut Command)) -> PathBuf {
    let target_directory = target::directory().join("t1-host");
    cargo(package, name, &target_directory, set);
    target_directory.join("debug").join(name)
}

/// Builds `name` of `package` in `directory`, with what `set` adds.
fn cargo(package: &str, name: &str, directory: &Path, set: impl FnOnce(&mut Command)) {
    let mut cargo = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cargo
        .current_dir(target::workspace())
        .args(["build", "--quiet", "--package", package, "--bin", name])
        .arg("--target-dir")
        .arg(directory);
    set(&mut cargo);
    let status = cargo.status().expect("cargo should run");
    assert!(status.success(), "{cargo:?} couldn't build {name}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_the_gate_built_is_found_by_its_whole_name() {
        let built = env::join_paths(["/t/compositor-init", "/t/compositor"]).unwrap();
        assert_eq!(
            find(&built, "compositor").as_deref(),
            Some(Path::new("/t/compositor"))
        );
        assert_eq!(find(&built, "init"), None);
        assert_eq!(find(OsStr::new(""), "init"), None);
    }

    #[test]
    fn a_program_builds_once_in_a_process() {
        let builds = Mutex::new(0);
        let build = || {
            *builds.lock().unwrap() += 1;
            PathBuf::from("built")
        };
        for _ in 0..2 {
            assert_eq!(once("a-package", "a-program", build), Path::new("built"));
            once("a-package", "another-program", build);
        }
        assert_eq!(*builds.lock().unwrap(), 2, "a second ask built it again");
    }
}
