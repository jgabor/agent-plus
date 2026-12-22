use std::process::Command;

fn ap(args: &[&str]) -> std::process::Output {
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
