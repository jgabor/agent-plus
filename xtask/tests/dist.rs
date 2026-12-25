//! Runs `dist` in small checkouts, whose `ap` uses other crates in each way
//! that Cargo has.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the tests that build `ap` need Linux")
)]

use checkout::*;
use std::fs;
#[cfg(target_os = "linux")]
use std::process::Command;
use std::process::Output;

#[path = "common/dist.rs"]
mod checkout;
mod common;

/// The notice in the protocol that `noted` ships, as text.
#[cfg(target_os = "linux")]
const DRAWN: &str = "    Copyright 2021 A & B <ab@example.com>\n\n    Keep it.\n";

/// Refused, saying `message`, before anything was built.
#[track_caller]
fn assert_refused(checkout: &Checkout, output: &Output, message: &str) {
    assert_eq!(output.status.code(), Some(1), "{}", stderr(output));
    assert_eq!(stdout(output), "");
    assert!(stderr(output).contains(message), "{}", stderr(output));
    assert!(!checkout.0.join("target").exists());
}

/// The repository's `install.sh`, with what makes it the one of `tag`.
fn installer(tag: &str, digest: &str) -> String {
    let empty = "\ntag=\nversion=\nlinux=\n";
    assert_eq!(INSTALLER.matches(empty).count(), 1);
    let filled = format!("\ntag={tag}\nversion=0.2.0\nlinux={digest}\n");
    INSTALLER.replace(empty, &filled)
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
    assert_eq!(one.installer(), installer("v0.2.0", digest));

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
    assert_eq!(two.installer(), installer("v0.2.0-rc.1", digest));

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
        &format!(
            "\nnoted 0.0.0 (protocols/drawn.xml)\n{}\n\n{DRAWN}\n=",
            "-".repeat(78)
        ),
        "\nLLVM's libunwind (LLVM-exception)\n",
        "Copyrights in the Rust Standard Library are retained by their contributors.",
        &format!("\nmusl-1.2.5\n{}\n\n{MUSL}", "-".repeat(78)),
    ] {
        assert!(notices.contains(part), "{part}");
    }
    assert!(!notices.contains("For a test's data."));
    assert!(!notices.contains("bare.xml"), "{notices}");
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

    // A text that we keep counts for the one version it is of.
    let kept = checkout.0.join("harness/licenses");
    fs::write(kept.join("noted-3.1.4.txt"), NOTED).unwrap();
    fs::write(kept.join("silent-0.0.1.txt"), NOTED).unwrap();
    let output = checkout.dist(&[]);
    assert_refused(&checkout, &output, "the crate silent 0.0.0 has no license");
    assert!(!stderr(&output).contains("noted"), "{}", stderr(&output));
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
