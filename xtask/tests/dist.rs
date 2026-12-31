//! Runs `dist` in small checkouts, whose `ap` uses other crates in each way
//! that Cargo has.

use checkout::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};

#[path = "common/dist.rs"]
mod checkout;
mod common;

/// The notice in the protocol that `noted` ships, as text.
const DRAWN: &str = "    Copyright 2021 A & B <ab@example.com>\n\n    Keep it.\n";
/// The archive of the release's other host, which another machine builds.
#[cfg(target_os = "macos")]
const OTHER: &str = "ap-0.2.0-x86_64-unknown-linux-musl.tar.gz";
#[cfg(not(target_os = "macos"))]
const OTHER: &str = "ap-0.2.0-aarch64-apple-darwin.tar.gz";

/// Refused, saying `message`, before anything was built.
#[track_caller]
fn assert_refused(checkout: &Checkout, output: &Output, message: &str) {
    assert_eq!(output.status.code(), Some(1), "{}", stderr(output));
    assert_eq!(stdout(output), "");
    assert!(stderr(output).contains(message), "{}", stderr(output));
    assert!(!checkout.0.join("target").exists());
}

/// The repository's `install.sh`, with what makes it the one of `tag`: the
/// digest of this host's archive, and the `other` host's, if it was given.
fn installer(tag: &str, digest: &str, other: &str) -> String {
    let empty = "\ntag=\nversion=\nlinux=\nmacos=\n";
    assert_eq!(INSTALLER.matches(empty).count(), 1);
    let (linux, macos) = if cfg!(target_os = "macos") {
        (other, digest)
    } else {
        (digest, other)
    };
    let filled = format!("\ntag={tag}\nversion=0.2.0\nlinux={linux}\nmacos={macos}\n");
    INSTALLER.replace(empty, &filled)
}

#[cfg(target_os = "macos")]
fn assert_signed_with_hypervisor(ap: &std::path::Path) {
    let verified = Command::new("codesign")
        .args(["--verify", "--strict"])
        .arg(ap)
        .output()
        .unwrap();
    assert!(verified.status.success(), "{}", stderr(&verified));
    let entitlements = Command::new("codesign")
        .args(["--display", "--entitlements", "-", "--xml"])
        .arg(ap)
        .output()
        .unwrap();
    assert!(entitlements.status.success(), "{}", stderr(&entitlements));
    assert!(
        stdout(&entitlements).contains("com.apple.security.hypervisor"),
        "{}",
        stdout(&entitlements)
    );
}

#[cfg(target_os = "macos")]
fn assert_ustar_entries(archive: &std::path::Path, expected: &[(u8, u32, String)]) {
    let unpacked = Command::new("gzip")
        .args(["--decompress", "--stdout"])
        .arg(archive)
        .output()
        .unwrap();
    assert!(unpacked.status.success(), "{}", stderr(&unpacked));
    let bytes = &unpacked.stdout;
    assert_eq!(bytes.len() % 512, 0, "tar stream isn't 512-byte aligned");
    let mut offset = 0;
    let mut entries = Vec::new();
    while offset + 512 <= bytes.len() {
        let header = &bytes[offset..offset + 512];
        offset += 512;
        if header.iter().all(|&b| b == 0) {
            assert_eq!(
                bytes.len() - offset,
                512,
                "expected two trailing zero blocks"
            );
            assert!(bytes[offset..].iter().all(|&b| b == 0));
            break;
        }
        assert_eq!(&header[257..263], b"ustar\0");
        assert_eq!(&header[263..265], b"00");
        fn str_field(slice: &[u8]) -> &str {
            let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
            std::str::from_utf8(&slice[..end]).unwrap()
        }
        let oct_field = |slice: &[u8]| u64::from_str_radix(str_field(slice).trim(), 8).unwrap();
        let stored_sum = oct_field(&header[148..156]) as u32;
        let computed_sum: u32 = header[..148]
            .iter()
            .chain(b"        ")
            .chain(&header[156..])
            .map(|&b| u32::from(b))
            .sum();
        assert_eq!(stored_sum, computed_sum, "bad ustar checksum");
        let name = str_field(&header[0..100]).to_string();
        let mode = oct_field(&header[100..108]) as u32;
        let uid = oct_field(&header[108..116]);
        let gid = oct_field(&header[116..124]);
        let size = oct_field(&header[124..136]) as usize;
        let mtime = oct_field(&header[136..148]);
        let kind = header[156];
        let uname = str_field(&header[265..297]);
        let gname = str_field(&header[297..329]);
        assert_eq!((uid, gid, uname, gname), (0, 0, "", ""));
        assert_eq!(mtime, 1_767_323_045);
        entries.push((kind, mode, name));
        offset += size.div_ceil(512) * 512;
    }
    assert_eq!(entries, expected);
}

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
    #[cfg(target_os = "macos")]
    let checked = Command::new("shasum")
        .args(["-a", "256", "--check", "--strict"])
        .arg(&sums)
        .current_dir(sums.parent().unwrap())
        .output()
        .unwrap();
    #[cfg(not(target_os = "macos"))]
    let checked = Command::new("sha256sum")
        .args(["--check", "--strict"])
        .arg(&sums)
        .current_dir(sums.parent().unwrap())
        .output()
        .unwrap();
    assert!(checked.status.success(), "{}", stderr(&checked));
    assert_eq!(one.installer(), installer("v0.2.0", digest, ""));

    // Another path, a stricter umask, later files, and the other archive.
    let two = one.again("deeper/copy");
    let other = "0123456789abcdef".repeat(4);
    let sums = one.0.with_file_name("other.sha256");
    fs::write(&sums, format!("{other}  {OTHER}\n")).unwrap();
    let output = two
        .command("sh")
        .env("TAR_OPTIONS", "--exclude=NOTICES")
        .args(["-c", "umask 077 && exec \"$0\" dist v0.2.0-rc.1 \"$1\""])
        .arg(env!("CARGO_BIN_EXE_xtask"))
        .arg(&sums)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        fs::read(&archive).unwrap() == fs::read(two.wrote(&format!("{NAME}.tar.gz"))).unwrap(),
        "the archives differ"
    );
    assert_eq!(two.installer(), installer("v0.2.0-rc.1", digest, &other));

    #[cfg(target_os = "linux")]
    {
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
    }
    #[cfg(target_os = "macos")]
    assert_ustar_entries(
        &archive,
        &[
            (b'5', 0o755, format!("{NAME}/")),
            (b'0', 0o644, format!("{NAME}/LICENSE")),
            (b'0', 0o644, format!("{NAME}/NOTICES")),
            (b'0', 0o755, format!("{NAME}/ap")),
        ],
    );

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
    #[cfg(target_os = "linux")]
    let built = one.0.join("target/x86_64-unknown-linux-musl/release/ap");
    #[cfg(target_os = "macos")]
    let built = one.0.join("target/release/ap");
    assert!(fs::read(files.join("ap")).unwrap() == fs::read(built).unwrap());
    assert_eq!(
        fs::metadata(files.join("ap")).unwrap().permissions().mode() & 0o777,
        0o755
    );
    #[cfg(target_os = "macos")]
    assert_signed_with_hypervisor(&files.join("ap"));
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

#[test]
fn a_digest_of_anything_but_the_other_hosts_archive_is_refused() {
    let checkout = Checkout::new("other", &[]);
    let sums = checkout.0.with_file_name("other.sha256");
    let digest = "0123456789abcdef".repeat(4);
    for text in [
        format!("{digest}  {NAME}.tar.gz\n"),
        format!("{digest}  {}\n", OTHER.replace("0.2.0", "0.2.1")),
        format!("{}  {OTHER}\n", &digest[1..]),
        format!("{}  {OTHER}\n", digest.replace('0', "$")),
        String::new(),
    ] {
        fs::write(&sums, &text).unwrap();
        let output = checkout.dist(&["v0.2.0", sums.to_str().unwrap()]);
        let message = format!("doesn't hold the SHA-256 of {OTHER}");
        assert_refused(&checkout, &output, &message);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_archive_embeds_guest_and_notices_cover_host_and_guest_crates() {
    const EM_AARCH64: u16 = 183;
    const HOST_LICENSE: &str = "Copyright 2026 Host crate authors.\n";
    const GUEST_LICENSE: &str = "Copyright 2026 Guest crate authors.\n";
    let ap_manifest = r#"[package]
name = "ap"
version = "0.2.0"
edition = "2024"
license = "Apache-2.0"

[dependencies]
noted = { path = "../../others/noted" }

[target.'cfg(target_os = "macos")'.dependencies]
host_only = { path = "../../others/host_only" }

[target.'cfg(target_os = "linux")'.dependencies]
guest_only = { path = "../../others/guest_only" }
"#;
    let ap_main = r#"#[cfg(target_os = "macos")]
static GUEST: &[u8] = include_bytes!(env!("AP_GUEST"));

fn main() {
    #[cfg(target_os = "macos")]
    {
        if std::env::args().nth(1).as_deref() == Some("--guest") {
            std::io::Write::write_all(&mut std::io::stdout(), GUEST).unwrap();
            return;
        }
        println!("{} {}", noted::name(), host_only::name());
    }
    #[cfg(target_os = "linux")]
    println!("{} {}", noted::name(), guest_only::name());
}
"#;
    let bare = |name: &str| format!("{}license = \"MIT\"\n", common::manifest(name));
    let checkout = Checkout::new(
        "macos-dual",
        &[
            ("crates/ap/Cargo.toml", ap_manifest),
            ("crates/ap/src/main.rs", ap_main),
            ("others/host_only/Cargo.toml", &bare("host_only")),
            (
                "others/host_only/src/lib.rs",
                "pub fn name() -> &'static str { \"host\" }\n",
            ),
            ("others/host_only/LICENSE-MIT", HOST_LICENSE),
            ("others/guest_only/Cargo.toml", &bare("guest_only")),
            (
                "others/guest_only/src/lib.rs",
                "pub fn name() -> &'static str { \"guest\" }\n",
            ),
        ],
    );

    // A crate linked only into the embedded guest with no license fails before building.
    let output = checkout.dist(&[]);
    assert_refused(
        &checkout,
        &output,
        "the crate guest_only 0.0.0 has no license",
    );

    // A crate linked only into the macOS host with no license also fails before building.
    fs::write(
        checkout.0.join("others/guest_only/LICENSE-MIT"),
        GUEST_LICENSE,
    )
    .unwrap();
    fs::remove_file(checkout.0.join("others/host_only/LICENSE-MIT")).unwrap();
    let output = checkout.dist(&[]);
    assert_refused(
        &checkout,
        &output,
        "the crate host_only 0.0.0 has no license",
    );

    // With both licenses present, the archive embeds the arm64 guest and lists both crates once.
    fs::write(
        checkout.0.join("others/host_only/LICENSE-MIT"),
        HOST_LICENSE,
    )
    .unwrap();
    let output = checkout.dist(&["v0.2.0"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    let unpacked = checkout.0.with_file_name("unpacked");
    fs::create_dir(&unpacked).unwrap();
    let tar = Command::new("tar")
        .arg("-xzf")
        .arg(checkout.wrote(&format!("{NAME}.tar.gz")))
        .arg("-C")
        .arg(&unpacked)
        .status()
        .unwrap();
    assert!(tar.success());
    let files = unpacked.join(NAME);
    assert_signed_with_hypervisor(&files.join("ap"));

    let ran = Command::new(files.join("ap")).output().unwrap();
    assert_eq!(stdout(&ran), "noted host\n");

    let embedded = Command::new(files.join("ap"))
        .arg("--guest")
        .output()
        .unwrap();
    assert!(embedded.status.success(), "{}", stderr(&embedded));
    let packed = unpacked.join("guest.gz");
    fs::write(&packed, &embedded.stdout).unwrap();
    let guest = Command::new("gzip")
        .args(["--decompress", "--stdout"])
        .arg(&packed)
        .output()
        .unwrap();
    assert!(guest.status.success(), "{}", stderr(&guest));
    assert_eq!(&guest.stdout[0..4], b"\x7fELF");
    assert_eq!(guest.stdout[18..20], EM_AARCH64.to_le_bytes());

    let notices = fs::read_to_string(files.join("NOTICES")).unwrap();
    assert_eq!(
        notices.matches("\nnoted 0.0.0: MIT\n").count(),
        1,
        "{notices}"
    );
    assert_eq!(
        notices.matches("\nhost_only 0.0.0: MIT\n").count(),
        1,
        "{notices}"
    );
    assert_eq!(
        notices.matches("\nguest_only 0.0.0: MIT\n").count(),
        1,
        "{notices}"
    );
    assert!(notices.contains(HOST_LICENSE), "{notices}");
    assert!(notices.contains(GUEST_LICENSE), "{notices}");
}
