//! `ap apply`, from SPEC.md's `SHARE` section, where your filesystem takes
//! two names for one directory. Mounting vfat takes root, so a bind mount
//! gives a directory its second name, as a short name does there. The rest
//! of `ap apply` is in `apply.rs`.
//!
//! Its tests read the whole tree, because they mount file systems, which
//! `confine` can't allow.

#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use store::Runs;

// spec(SHARE): Where your filesystem takes two other names for one directory, as vfat does a long name and its short one, `ap apply` counts what already landed there under either name, so it completes no bare repository.
// spec(SHARE): As an exception, `ap diff` shows a file skipped for that reason as a change, because it can't tell before anything lands.
#[test]
fn a_bare_repository_under_two_names_your_filesystem_joins_isn_t_completed() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("apply-mount");
    let _ = fs::remove_dir_all(&root);
    let share = root.join("share");
    let [long, short] = ["long name", "LONGNA~1"].map(|name| share.join(name));
    fs::create_dir_all(&long).unwrap();
    fs::create_dir(&short).unwrap();
    let runs = Runs::new(root.join(".local/share/ap"));
    let run = runs.create("notes", 1).unwrap().name;
    let pending = runs.create_pending(&run).unwrap();
    let written = runs
        .create_pending_share(&run, &share.canonicalize().unwrap())
        .unwrap();
    // What the agent wrote. Only `refs` completes `b`, and nothing does `c`.
    let paths = [
        "LONGNA~1/a/HEAD",
        "LONGNA~1/a/config",
        "long name/a/objects/a",
        "long name/a/refs/a",
        "LONGNA~1/b/HEAD",
        "LONGNA~1/b/objects/a",
        "long name/b/config",
        "long name/b/refs/a",
        "LONGNA~1/c/HEAD",
        "long name/c/config",
    ];
    let mut records = String::new();
    for path in paths {
        let file = written.join("tree").join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "the agent's\n").unwrap();
        records.push_str(&format!("FILE \"{path}\" 644\n"));
    }
    fs::write(written.join("records"), records).unwrap();
    // In a mount namespace of its own, where both names are one directory.
    let ap = |command: &str| {
        let output = Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount", "sh", "-c"])
            .arg(r#"mount --bind "$1" "$2" && shift 2 && exec "$@""#)
            .arg("sh")
            .args([&long, &short])
            .args([env!("CARGO_BIN_EXE_ap"), command, &run])
            .env_clear()
            .env("HOME", &root)
            .env("PATH", std::env::var_os("PATH").unwrap())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };

    let diff = ap("diff");
    let applied = ap("apply");

    assert!(!diff.contains("skipped"), "{diff}");
    for path in paths {
        assert!(diff.contains(&format!("+++ b/{path}")), "{path}: {diff}");
    }
    assert_eq!(
        applied,
        concat!(
            "skipped long name/a/objects/a: it is in a bare repository\n",
            "skipped long name/a/refs/a: it is in a bare repository\n",
            "skipped long name/b/config: it is in a bare repository\n",
            "skipped long name/b/refs/a: it is in a bare repository\n",
        )
    );
    let landed = |path: &str| fs::symlink_metadata(long.join(path)).is_ok();
    assert!(landed("a/HEAD") && landed("a/config"));
    assert!(!landed("a/objects") && !landed("a/refs"));
    assert!(landed("b/HEAD") && landed("b/objects/a"));
    assert!(!landed("b/config") && !landed("b/refs"));
    assert!(landed("c/HEAD") && landed("c/config"));
    // Left out on purpose, so none of it stays pending.
    assert!(!pending.exists());
}
