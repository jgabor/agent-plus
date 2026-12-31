//! A small checkout that `dist` builds a release from, for its own tests and
//! the installer's.

use crate::common;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Uses `noted`, and in ways that leave nothing in the binary, three crates
/// with no license text.
const AP: &str = r#"[package]
name = "ap"
version = "0.2.0"
edition = "2024"
license = "Apache-2.0"

[dependencies]
noted = { path = "../../others/noted" }
macros = { path = "../../others/macros" }

[build-dependencies]
builds = { path = "../../others/builds" }

[dev-dependencies]
tests = { path = "../../others/tests" }
"#;
const MAIN: &str = "fn main() {\n    println!(\"{}\", noted::name());\n}\n";
pub const NOTED: &str = "Copyright 2026 The noted authors. Keep this notice.\n";
pub const TAKEN: &str = "Copyright 2020 The authors noted took a table from.\n";
/// A protocol that `noted` makes code from, which holds its own notice.
const PROTOCOL: &str = "<protocol name=\"drawn\">\n  <copyright>\n    \
     Copyright 2021 A &amp; B &lt;ab@example.com&gt;\n\n    Keep it.\n  </copyright>\n  \
     <interface name=\"drawn\"/>\n</protocol>\n";
/// What each checkout's own license says, which stands in for Apache-2.0's.
pub const LICENSE: &str = "The license of this checkout.\n";
pub const MUSL: &str = "Copyright 2005 The musl authors.\n";
const COMMITTED: &str = "2026-01-02T03:04:05Z";
/// The repository's own, before `dist` writes a release into it.
pub const INSTALLER: &str = include_str!("../../../install.sh");
/// Entitlements signed onto the Mac's `ap` so it can start a VM.
const ENTITLEMENTS: &str = include_str!("../../../crates/ap/ap.entitlements");
#[cfg(target_os = "macos")]
pub const NAME: &str = "ap-0.2.0-aarch64-apple-darwin";
#[cfg(not(target_os = "macos"))]
pub const NAME: &str = "ap-0.2.0-x86_64-unknown-linux-musl";

pub struct Checkout(pub PathBuf);

impl Checkout {
    /// A checkout with one commit, where `files` are written over the rest.
    pub fn new(name: &str, files: &[(&str, &str)]) -> Checkout {
        let parent = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("dist")
            .join(name);
        if parent.exists() {
            fs::remove_dir_all(&parent).unwrap();
        }
        let checkout = Checkout(parent.join("repo"));
        let bare = |name: &str| format!("{}license = \"MIT\"\n", common::manifest(name));
        let macros = format!("{}\n[lib]\nproc-macro = true\n", bare("macros"));
        let ours = [
            ("LICENSE", LICENSE),
            ("install.sh", INSTALLER),
            ("harness/licenses/musl-1.2.5.txt", MUSL),
            ("crates/ap/Cargo.toml", AP),
            ("crates/ap/ap.entitlements", ENTITLEMENTS),
            ("crates/ap/build.rs", "fn main() {}\n"),
            ("others/noted/Cargo.toml", &bare("noted")),
            (
                "others/noted/src/lib.rs",
                "pub fn name() -> &'static str {\n    \"noted\"\n}\n",
            ),
            ("others/noted/LICENSE-MIT", NOTED),
            ("others/noted/table/COPYING", TAKEN),
            ("others/noted/protocols/drawn.xml", PROTOCOL),
            ("others/noted/protocols/bare.xml", "<protocol/>\n"),
            ("others/noted/tests/data/LICENSE", "For a test's data.\n"),
            ("others/macros/Cargo.toml", &macros),
            ("others/macros/src/lib.rs", ""),
            ("others/builds/Cargo.toml", &bare("builds")),
            ("others/builds/src/lib.rs", ""),
            ("others/tests/Cargo.toml", &bare("tests")),
            ("others/tests/src/lib.rs", ""),
        ];
        common::workspace(&checkout.0, MAIN, ours.iter().chain(files));
        checkout.git(&["init", "-q", "-b", "main"]);
        checkout.git(&["add", "-A"]);
        let commit = checkout
            .command("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["commit", "-q", "-m", "change"])
            .env("GIT_COMMITTER_DATE", COMMITTED)
            .status()
            .unwrap();
        assert!(commit.success());
        checkout
    }

    /// Another checkout of the same commit, at `path` beside this one.
    #[allow(dead_code, reason = "each test binary uses only some of this module")]
    pub fn again(&self, path: &str) -> Checkout {
        let other = self.0.with_file_name(path);
        self.git(&["clone", "-q", ".", other.to_str().unwrap()]);
        Checkout(other)
    }

    pub fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.0)
            .env("CARGO_HOME", common::cargo_home())
            .env("PATH", common::path(&[]))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("XTASK_ACTIVITY_HELD");
        command
    }

    #[track_caller]
    fn git(&self, args: &[&str]) {
        let output = self.command("git").args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
    }

    pub fn dist(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_xtask"))
            .arg("dist")
            .args(args)
            .output()
            .unwrap()
    }

    /// A file that `dist` wrote.
    pub fn wrote(&self, name: &str) -> PathBuf {
        self.0.join("target/dist").join(name)
    }

    /// The installer that `dist` wrote.
    pub fn installer(&self) -> String {
        fs::read_to_string(self.wrote("install.sh")).unwrap()
    }
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}
