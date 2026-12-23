//! Runs `dist` in small checkouts, whose `ap` uses other crates in each way
//! that Cargo has.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the tests that build `ap` need Linux")
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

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
const NOTED: &str = "Copyright 2026 The noted authors. Keep this notice.\n";
const TAKEN: &str = "Copyright 2020 The authors noted took a table from.\n";
/// What each checkout's own license says, which stands in for Apache-2.0's.
const LICENSE: &str = "The license of this checkout.\n";
const MUSL: &str = "Copyright 2005 The musl authors.\n";
const COMMITTED: &str = "2026-01-02T03:04:05Z";
const NAME: &str = "ap-0.2.0-x86_64-unknown-linux-musl";

struct Checkout(PathBuf);

impl Checkout {
    /// A checkout with one commit, where `files` are written over the rest.
    fn new(name: &str, files: &[(&str, &str)]) -> Checkout {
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
            ("harness/licenses/musl-1.2.5.txt", MUSL),
            ("crates/ap/Cargo.toml", AP),
            ("crates/ap/build.rs", "fn main() {}\n"),
            ("others/noted/Cargo.toml", &bare("noted")),
            (
                "others/noted/src/lib.rs",
                "pub fn name() -> &'static str {\n    \"noted\"\n}\n",
            ),
            ("others/noted/LICENSE-MIT", NOTED),
            ("others/noted/table/COPYING", TAKEN),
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
    fn again(&self, path: &str) -> Checkout {
        let other = self.0.with_file_name(path);
        self.git(&["clone", "-q", ".", other.to_str().unwrap()]);
        Checkout(other)
    }

    fn command(&self, program: &str) -> Command {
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

    fn dist(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_xtask"))
            .arg("dist")
            .args(args)
            .output()
            .unwrap()
    }

    /// A file that `dist` wrote.
    fn wrote(&self, name: &str) -> PathBuf {
        self.0.join("target/dist").join(name)
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Refused, saying `message`, before anything was built.
#[track_caller]
fn assert_refused(checkout: &Checkout, output: &Output, message: &str) {
    assert_eq!(output.status.code(), Some(1), "{}", stderr(output));
    assert_eq!(stdout(output), "");
    assert!(stderr(output).contains(message), "{}", stderr(output));
    assert!(!checkout.0.join("target").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn two_checkouts_of_a_commit_give_one_archive_that_holds_ap_and_its_licenses() {
    let one = Checkout::new("same", &[]);
    let output = one.dist(&["v0.2.0"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let archive = one.wrote(&format!("{NAME}.tar.gz"));
    let sums = one.wrote(&format!("{NAME}.tar.gz.sha256"));
    let sum = fs::read_to_string(&sums).unwrap();
    let digest = sum.split(' ').next().unwrap();
    assert_eq!(sum, format!("{digest}  {NAME}.tar.gz\n"));
    assert_eq!(
        stdout(&output),
        format!("{digest}  {}\n", archive.display())
    );
    let checked = Command::new("sha256sum")
        .args(["--check", "--strict"])
        .arg(&sums)
        .current_dir(sums.parent().unwrap())
        .output()
        .unwrap();
    assert!(checked.status.success(), "{}", stderr(&checked));

    // Another path, a stricter umask, and later files.
    let two = one.again("deeper/copy");
    let output = two
        .command("sh")
        .env("TAR_OPTIONS", "--exclude=NOTICES")
        .args(["-c", "umask 077 && exec \"$0\" dist v0.2.0-rc.1"])
        .arg(env!("CARGO_BIN_EXE_xtask"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        fs::read(&archive).unwrap() == fs::read(two.wrote(&format!("{NAME}.tar.gz"))).unwrap(),
        "the archives differ"
    );

    let listing = Command::new("tar")
        .args(["-tvz", "--numeric-owner", "--full-time", "--utc", "-f"])
        .arg(&archive)
        .output()
        .unwrap();
    let entries: Vec<Vec<String>> = stdout(&listing)
        .lines()
        .map(|line| line.split_whitespace().map(str::to_string).collect())
        .collect();
    let expected = [
        ("drwxr-xr-x", format!("{NAME}/")),
        ("-rw-r--r--", format!("{NAME}/LICENSE")),
        ("-rw-r--r--", format!("{NAME}/NOTICES")),
        ("-rwxr-xr-x", format!("{NAME}/ap")),
    ];
    assert_eq!(entries.len(), expected.len(), "{entries:?}");
    for (entry, (mode, path)) in entries.iter().zip(&expected) {
        // The size is the third.
        assert_eq!(
            [&entry[..2], &entry[3..]].concat(),
            [mode, "0/0", "2026-01-02", "03:04:05", path],
        );
    }

    let unpacked = one.0.with_file_name("unpacked");
    fs::create_dir(&unpacked).unwrap();
    let tar = Command::new("tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(&unpacked)
        .status()
        .unwrap();
    assert!(tar.success());
    let files = unpacked.join(NAME);
    let built = one.0.join("target/x86_64-unknown-linux-musl/release/ap");
    assert!(fs::read(files.join("ap")).unwrap() == fs::read(built).unwrap());
    let ran = Command::new(files.join("ap")).output().unwrap();
    assert_eq!(stdout(&ran), "noted\n");
    assert_eq!(fs::read_to_string(files.join("LICENSE")).unwrap(), LICENSE);

    let notices = fs::read_to_string(files.join("NOTICES")).unwrap();
    for part in [
        "\nap 0.2.0: Apache-2.0\nnoted 0.0.0: MIT\n\n",
        &format!(
            "\nap 0.2.0 (Apache-2.0)\nLLVM's libunwind (Apache-2.0)\n{}\n\n{LICENSE}",
            "-".repeat(78)
        ),
        &format!("\nnoted 0.0.0 (LICENSE-MIT)\n{}\n\n{NOTED}", "-".repeat(78)),
        &format!(
            "\nnoted 0.0.0 (table/COPYING)\n{}\n\n{TAKEN}",
            "-".repeat(78)
        ),
        "\nLLVM's libunwind (LLVM-exception)\n",
        "Copyrights in the Rust Standard Library are retained by their contributors.",
        &format!("\nmusl-1.2.5\n{}\n\n{MUSL}", "-".repeat(78)),
    ] {
        assert!(notices.contains(part), "{part}");
    }
    assert!(!notices.contains("For a test's data."));
}

#[test]
fn each_crate_with_no_license_text_is_named() {
    let checkout = Checkout::new(
        "bare",
        &[
            (
                "others/noted/Cargo.toml",
                "[package]\nname = \"noted\"\nversion = \"3.1.4\"\nedition = \"2024\"\nlicense = \"MIT\"\n\n[dependencies]\nsilent = { path = \"../silent\" }\n",
            ),
            ("others/silent/Cargo.toml", &common::manifest("silent")),
            ("others/silent/src/lib.rs", ""),
        ],
    );
    let output = checkout.dist(&[]);
    assert_refused(&checkout, &output, "the crate silent 0.0.0 has no license");
    assert!(!stderr(&output).contains("noted"), "{}", stderr(&output));

    // What `noted` took from elsewhere has a license, and `noted` has none.
    fs::remove_file(checkout.0.join("others/noted/LICENSE-MIT")).unwrap();
    let output = checkout.dist(&[]);
    assert_refused(&checkout, &output, "the crate silent 0.0.0 has no license");
    assert_refused(&checkout, &output, "the crate noted 3.1.4 has no license");
}

#[test]
fn a_tag_of_another_version_is_refused() {
    let checkout = Checkout::new("tag", &[]);
    let output = checkout.dist(&["v0.2.1"]);
    assert_refused(
        &checkout,
        &output,
        "the tag is v0.2.1, but the version in crates/ap/Cargo.toml is 0.2.0",
    );
}
