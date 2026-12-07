use super::*;

/// What Cargo says as it builds `outside`, the crate from git.
const OUTSIDE: &str = " outside v0.0.0 (file://";

/// A repository whose `demo` crate uses `outside`, a crate from git, which
/// Cargo trusts by its commit, as it trusts a crate from a registry by its
/// version. The fixtures fetch nothing from a registry.
fn with_outside(name: &str) -> Repo {
    let outside = tmp().join("outside").join(name);
    if outside.exists() {
        fs::remove_dir_all(&outside).unwrap();
    }
    common::write(&outside, "Cargo.toml", &common::manifest("outside"));
    common::write(&outside, "src/lib.rs", "pub fn one() -> u32 {\n    1\n}\n");
    let git = |args: &[&str]| {
        let output = Command::new(real("git"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(&outside)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "outside"]);
    let manifest = format!(
        "{}\n[dependencies]\noutside = {{ git = \"file://{}\" }}\n",
        common::manifest("demo"),
        outside.display()
    );
    let base = record(0, 1, "");
    Repo::with(
        name,
        &[
            ("harness/ledger/3.toml", base.as_str()),
            ("crates/demo/Cargo.toml", manifest.as_str()),
            (
                "crates/demo/src/lib.rs",
                "pub fn f() -> u32 {\n    outside::one()\n}\n",
            ),
        ],
        &[(JOURNEY_READS, "x\n")],
    )
}

/// Cargo's lines about `outside`.
fn outside_lines(output: &Output) -> Vec<String> {
    stderr(output)
        .lines()
        .filter(|line| line.contains(OUTSIDE))
        .map(|line| line.trim().to_string())
        .collect()
}

impl Repo {
    /// Takes the record that a proof pushed, and pushes a change to `path`.
    fn change_proven_branch(&self, path: &str, content: &str) {
        self.git(&["fetch", "-q", "origin", BRANCH]);
        self.git(&["reset", "-q", "--hard", "FETCH_HEAD"]);
        self.change_branch(path, content);
    }

    /// Squashes the proven branch onto `main` as GitHub does, so `main` has
    /// the tree of the branch's head, and checks out a branch from it.
    fn squash(&self) {
        let head = self.head();
        let squashed = self.origin(&[
            "commit-tree",
            &format!("{head}^{{tree}}"),
            "-p",
            "refs/heads/main",
            "-m",
            "squash",
        ]);
        self.origin(&["update-ref", "refs/heads/main", &squashed]);
        self.git(&["fetch", "-q", "origin", "main"]);
        self.git(&["checkout", "-q", "-b", "next", "FETCH_HEAD"]);
    }
}

/// The next proof takes what Cargo built in the last one. It builds no crate
/// from outside the workspace again, and each of the workspace's crates
/// again, so a crate that the PR changed is tested as it is now.
#[cfg(target_os = "linux")]
#[test]
fn a_proof_builds_no_crate_from_outside_that_the_last_one_built() {
    let repo = with_outside("kept-next");
    let first = repo.prepare();
    assert_prepared(&repo, &first);
    let built = outside_lines(&first);
    assert!(
        built.iter().any(|line| line.starts_with("Compiling")),
        "{built:?}"
    );

    repo.change_proven_branch("crates/demo/src/lib.rs", "pub fn f() -> u32 {\n    2\n}\n");
    repo.change_branch(
        "crates/demo/tests/two.rs",
        "#[test]\nfn two() {\n    assert_eq!(demo::f(), 2);\n}\n",
    );
    let second = repo.prepare();
    assert_prepared(&repo, &second);
    assert_eq!(outside_lines(&second), Vec::<String>::new());
    assert!(
        stderr(&second).contains("Compiling demo v0.0.0 ("),
        "{}",
        stderr(&second)
    );
}

/// A proof that was killed leaves the next one what Cargo finished: here,
/// what the lint checked, and not what the tests compile.
#[cfg(target_os = "linux")]
#[test]
fn a_killed_proof_leaves_the_next_one_what_cargo_finished() {
    let repo = with_outside("kept-killed");
    // Nothing else runs once the second lint has ended.
    let killed = repo.merge_killed(
        "clippy --workspace --all-targets --locked --target",
        "after",
    );
    assert_eq!(killed.status.code(), None, "{}", stderr(&killed));

    let output = repo.merge();
    assert_merged(&repo, &output);
    let built = outside_lines(&output);
    assert!(
        !built.iter().any(|line| line.starts_with("Checking")),
        "{built:?}"
    );
    assert!(
        built.iter().any(|line| line.starts_with("Compiling")),
        "{built:?}"
    );
}

/// A bench takes the `ap` that a proof built of its base's tree, which the
/// squash gives `main`, and doesn't build it again.
#[cfg(target_os = "linux")]
#[test]
fn a_bench_takes_the_base_that_a_proof_built() {
    let base = record(0, 1, "");
    let repo = Repo::with(
        "kept-base",
        &[("harness/ledger/3.toml", base.as_str())],
        &[("crates/ap/src/main.rs", "fn main() {\n    println!();\n}\n")],
    );
    let output = repo.prepare();
    assert_prepared(&repo, &output);
    assert!(
        stdout(&output).contains("bench: pass"),
        "{}",
        stdout(&output)
    );
    assert!(repo.calls().contains("/bench/base/"), "{}", repo.calls());

    repo.squash();
    repo.write(
        "crates/ap/src/main.rs",
        "fn main() {\n    print!(\"\");\n}\n",
    );
    repo.commit();
    repo.forget_calls();
    let output = repo.xtask(&["bench"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("bench: a proof built the base's `ap` from its tree"),
        "{}",
        stderr(&output)
    );
    assert!(!repo.calls().contains("/bench/base/"), "{}", repo.calls());
}
