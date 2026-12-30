//! Builds the guest's `ap`, which a Mac's `ap` has inside. The guest is Linux,
//! so its init can't be the Mac's own file. The Mac's build reads the file
//! that `AP_GUEST` names, so it needs no build script.

use crate::workspace::{self, Package, no_cargo};
use crate::{Problem, lock};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The target of a Mac's guest, which has the Mac's own architecture.
pub const TARGET: &str = "aarch64-unknown-linux-musl";
/// Names the packed guest to the Mac's build. `.cargo/config.toml` names an
/// empty one, for a build that isn't given this.
pub const VARIABLE: &str = "AP_GUEST";
/// The commands of Cargo that build a program to keep or to run.
const BUILDS: [&str; 10] = [
    "build", "b", "test", "t", "run", "r", "bench", "rustc", "install", "nextest",
];
/// What the guest's build takes from the command that it comes before.
const PASSED: [&str; 5] = ["--release", "-r", "--locked", "--offline", "--frozen"];

/// Whether `command` has Cargo build the `ap` of the workspace at `root`.
pub fn is_built_by(root: &Path, command: &[&str]) -> Result<bool, Problem> {
    let cargo = command
        .first()
        .is_some_and(|program| Path::new(program).ends_with("cargo"));
    Ok(cargo && builds_ap(&command[1..], &workspace::packages(root)?))
}

/// Whether Cargo builds the `ap` of `packages` when it is given `arguments`.
/// One that names no package, or one that isn't known, counts as every one.
fn builds_ap(arguments: &[&str], packages: &[Package]) -> bool {
    let own = own(arguments);
    if !own.iter().any(|argument| BUILDS.contains(argument)) {
        return false;
    }
    let has_ap = |package: &Package| package.tested_with.iter().any(|name| name == "ap");
    let named = named(own);
    if named.is_empty() {
        return packages.iter().any(has_ap);
    }
    named.iter().any(|name| {
        let known = packages.iter().find(|package| package.name == *name);
        known.map_or_else(|| packages.iter().any(has_ap), has_ap)
    })
}

/// Cargo's own arguments, without those of the program that it runs.
fn own<'a>(arguments: &'a [&'a str]) -> &'a [&'a str] {
    let end = arguments.iter().position(|argument| *argument == "--");
    &arguments[..end.unwrap_or(arguments.len())]
}

/// The packages that `arguments` name.
fn named<'a>(arguments: &[&'a str]) -> Vec<&'a str> {
    let mut named = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if matches!(*argument, "-p" | "--package") {
            named.extend(arguments.next());
        } else if let Some(name) = argument
            .strip_prefix("--package=")
            .or_else(|| argument.strip_prefix("-p"))
        {
            named.push(name);
        }
    }
    named
}

/// Builds the guest's `ap` for `command`, which builds the Mac's, and packs
/// it. Returns the packed file, or `None` if it doesn't compile.
pub fn build(root: &Path, command: &[&str]) -> Result<Option<PathBuf>, Problem> {
    let target = lock::target(root);
    let passed: Vec<&str> = own(command)
        .iter()
        .copied()
        .filter(|argument| PASSED.contains(argument))
        .collect();
    build_packed(root, &target, &passed, false)
}

/// Builds the guest's `ap` into `target` with `flags` and packs it beside
/// itself. Sets `CC=false` and `CXX=false` when `no_c` is true. Returns
/// `None` if it doesn't compile.
pub fn build_packed(
    root: &Path,
    target: &Path,
    flags: &[&str],
    no_c: bool,
) -> Result<Option<PathBuf>, Problem> {
    let mut cargo = Command::new("cargo");
    cargo
        .args(["build", "--package", "ap", "--bin", "ap"])
        .args(["--target", TARGET])
        .args(flags)
        .arg("--target-dir")
        .arg(target)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(io::stderr()));
    if no_c {
        cargo.env("CC", "false").env("CXX", "false");
    }
    let status = cargo.status().map_err(no_cargo)?;
    if !status.success() {
        return Ok(None);
    }
    let release = flags.iter().any(|flag| matches!(*flag, "--release" | "-r"));
    let profile = if release { "release" } else { "debug" };
    pack(&target.join(TARGET).join(profile).join("ap")).map(Some)
}

/// Packs `program` beside itself, as a gzip file with no name or time in it.
/// One that packs to the same bytes as before keeps its file, so that Cargo
/// doesn't build the Mac's `ap` again.
fn pack(program: &Path) -> Result<PathBuf, Problem> {
    let packed = program.with_extension("gz");
    let output = Command::new("gzip")
        .env_remove("GZIP")
        .args(["--no-name", "--stdout"])
        .arg(program)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| Problem(format!("couldn't run `gzip`: {e}")))?;
    if !output.status.success() {
        return Err(Problem(format!("couldn't pack {}", program.display())));
    }
    if !fs::read(&packed).is_ok_and(|kept| kept == output.stdout) {
        fs::write(&packed, &output.stdout)
            .map_err(|e| Problem(format!("couldn't write {}: {e}", packed.display())))?;
    }
    Ok(packed)
}

#[cfg(test)]
mod tests {
    use super::builds_ap;
    use crate::workspace::Package;
    use std::path::PathBuf;

    fn package(name: &str, tested_with: &[&str]) -> Package {
        Package {
            name: name.to_string(),
            directory: PathBuf::new(),
            fake: false,
            built_from: Vec::new(),
            tested_with: tested_with.iter().map(|name| name.to_string()).collect(),
            programs: Vec::new(),
            guest_programs: Vec::new(),
        }
    }

    #[test]
    fn only_a_command_that_builds_ap_needs_the_guest_s() {
        let packages = [
            package("ap", &["ap", "lint"]),
            package("lint", &["lint"]),
            package("t1", &["ap", "lint", "t1"]),
        ];
        for command in [
            "test --workspace --locked --no-fail-fast",
            "+1.100.0 build",
            "--locked b --release",
            "test -p ap --test boot",
            "test -pt1",
            "run --package=ap -- ls",
            "test --package lint --package t1",
            "test -p path+file:///ap",
        ] {
            let arguments: Vec<&str> = command.split(' ').collect();
            assert!(builds_ap(&arguments, &packages), "{command}");
        }
        for command in [
            "test -p lint",
            "test --package=lint -- -p ap",
            "fmt --check",
            "clippy --workspace",
            "metadata -- test",
        ] {
            let arguments: Vec<&str> = command.split(' ').collect();
            assert!(!builds_ap(&arguments, &packages), "{command}");
        }
        assert!(!builds_ap(&["test"], &[package("lint", &["lint"])]));
    }
}
