//! What SPEC.md's Commands section says of every command, and `ap --version`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn ap(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ap"))
        .args(args)
        .output()
        .unwrap()
}

// spec(ap --version): `ap --version` prints the version.
#[test]
fn version_prints_the_name_and_version() {
    let output = ap(&["--version"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("ap {}\n", env!("CARGO_PKG_VERSION"))
    );
}

/// Every check builds `ap` with the pinned toolchain, so nothing proves that
/// an older one works.
#[test]
fn an_older_rust_than_the_pinned_one_is_refused() {
    let pins = include_str!("../../../rust-toolchain.toml");
    let version = env!("CARGO_PKG_RUST_VERSION");
    assert!(
        pins.contains(&format!("\nchannel = \"{version}\"\n")),
        "`rust-version` is {version:?}, and rust-toolchain.toml pins:\n{pins}"
    );
}

// spec(Commands): On bad usage, such as an argument that a command doesn't take, `ap` prints its usage, or what is wrong, on standard error, and exits with status 2.
#[test]
fn anything_else_prints_usage_and_exits_2() {
    for args in [&[][..], &["--nope"][..], &["--version", "x"][..]] {
        let output = ap(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("usage"));
    }
}

#[test]
fn an_argument_that_is_not_utf8_prints_usage_and_exits_2() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let output = Command::new(env!("CARGO_BIN_EXE_ap"))
        .arg(OsStr::from_bytes(&[0xff]))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
}

/// Every command that the usage message lists.
fn commands() -> BTreeSet<String> {
    let usage = String::from_utf8(ap(&[]).stderr).unwrap();
    let commands = (usage.lines())
        .filter_map(|line| line.trim_start_matches("usage:").trim().strip_prefix("ap "))
        .map(|line| line.split(' ').next().unwrap().to_owned())
        .collect();
    commands
}

/// Runs `ap` in `dir`, with only `HOME` in its environment.
fn ap_in(dir: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ap"))
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("HOME", home)
        .output()
        .unwrap()
}

/// An empty directory for one test.
fn scratch(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("commands")
        .join(name);
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root.canonicalize().unwrap()
}

// spec(Commands): On bad usage, such as an argument that a command doesn't take, `ap` prints its usage, or what is wrong, on standard error, and exits with status 2.
#[test]
fn every_command_exits_2_on_an_argument_it_does_not_take() {
    let commands = commands();
    assert!(commands.len() > 20, "{commands:?}");
    let root = scratch("usage");
    for command in commands {
        // `ap exec` takes any arguments after the run's name, and a few
        // commands take any one argument as a name.
        let args = match command.as_str() {
            "exec" => vec!["exec"],
            command => vec![command, "--nope", "--nope"],
        };
        let output = ap_in(&root, &root, &args);
        assert_eq!(output.status.code(), Some(2), "{command}: {output:?}");
        assert!(output.stdout.is_empty(), "{command}: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.starts_with("usage: ap "), "{command}: {stderr}");
    }
}

// spec(Commands): Unless this file gives another status, a command that succeeds exits with status 0.
#[test]
fn a_command_that_succeeds_exits_0() {
    let root = scratch("succeeds");
    for args in [
        &["--version"][..],
        &["init"],
        &["fmt"],
        &["fmt", "--check"],
        &["lint"],
        &["ls"],
        &["ps", "-a"],
        &["secret", "set", "TOKEN", "--command", "cat token"],
        &["secret", "show", "TOKEN"],
        &["secret", "ls"],
        &["secret", "rm", "TOKEN"],
    ] {
        let output = ap_in(&root, &root, args);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
    }
}

// spec(Commands): One that fails says why on standard error, and exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap api`, `ap mcp`, `ap boot`, or `ap inspect --network`, and with status 1 if it is any other.
#[test]
fn a_command_that_fails_says_why_and_exits_125_or_1() {
    // No Agentfile is here, and a relative `HOME` gives the store no place.
    let root = scratch("fails");
    fs::create_dir(root.join("taken")).unwrap();
    fs::write(root.join("taken/Agentfile"), "").unwrap();
    let fails = [
        (125, &["run", "coder"][..]),
        (125, &["attach", "k3x9q2mf"]),
        (125, &["exec", "k3x9q2mf", "true"]),
        (125, &["acp", "coder"]),
        (125, &["api"]),
        (125, &["mcp", "k3x9q2mf"]),
        (125, &["boot"]),
        (125, &["inspect", "--network=example.com", "coder"]),
        (1, &["inspect", "coder"]),
        (1, &["inspect", "--grants", "coder"]),
        (1, &["init", "taken"]),
        (1, &["fmt"]),
        (1, &["lint"]),
        (1, &["check"]),
        (1, &["build"]),
        (1, &["update"]),
        (1, &["ls"]),
        (1, &["rm", "coder"]),
        (1, &["reset", "coder"]),
        (1, &["ps"]),
        (1, &["logs", "k3x9q2mf"]),
        (1, &["trace", "k3x9q2mf"]),
        (1, &["stop", "k3x9q2mf"]),
        (1, &["diff", "coder"]),
        (1, &["apply", "coder"]),
        (1, &["discard", "coder"]),
        (1, &["secret", "ls"]),
    ];
    for (status, args) in fails {
        let output = ap_in(&root, Path::new("home"), args);
        assert_eq!(output.status.code(), Some(status), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.starts_with("ap: "), "{args:?}: {stderr}");
    }
    // `ap --version` fails only to write, which `ps.rs` checks.
    let mut listed = commands();
    listed.remove("--version");
    let failed = fails.iter().map(|(_, args)| args[0].to_owned());
    assert_eq!(failed.collect::<BTreeSet<_>>(), listed);
}
