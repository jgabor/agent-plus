//! Runs `cargo xtask score` against throwaway workspaces.
//!
//! Its tests read the whole tree, because they run `xtask`, cargo, and git
//! on it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

fn workspace(name: &str, spec: Option<&str>) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("score")
        .join(name);
    if root.exists() {
        fs::remove_dir_all(&root).unwrap();
    }
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = []\nresolver = \"3\"\n",
    )
    .unwrap();
    if let Some(spec) = spec {
        fs::write(root.join("SPEC.md"), spec).unwrap();
    }
    root
}

fn score(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("score")
        .args(args)
        .current_dir(root)
        .env("CARGO_HOME", common::cargo_home())
        .output()
        .unwrap()
}

#[test]
fn counts_the_units_of_the_spec() {
    let root = workspace("counts", Some("# A\n\nOne. Two.\n\n- Three.\n"));
    let output = score(&root, &[]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "spec 0 of 3\n");
}

#[test]
fn a_missing_spec_is_an_environment_error() {
    let root = workspace("missing", None);
    let output = score(&root, &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("SPEC.md"));
}

#[test]
fn a_duplicate_heading_names_the_heading() {
    let root = workspace("duplicate", Some("# A\n\n## B\n\n## B\n"));
    let output = score(&root, &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("`B`"));
}

#[test]
fn a_stray_argument_exits_2() {
    let root = workspace("stray", Some("# A\n"));
    assert_eq!(score(&root, &["extra"]).status.code(), Some(2));
}

const SPEC: &str = "# A\n\nOne. Two.\n";
const CHECK_ONE: &str = "// spec(A): One.\n#[test]\nfn one() {}\n";

/// A workspace whose packages are each a name and the `src/lib.rs` it holds.
fn with_packages(name: &str, packages: &[(&str, &str)]) -> PathBuf {
    let root = workspace(name, Some(SPEC));
    common::crates(&root, packages);
    root
}

/// A workspace cargo can't lock fails the test with what cargo said.
#[test]
fn a_workspace_cargo_cannot_lock_shows_cargo_error() {
    let root = workspace("unlockable", Some(SPEC));
    let failure = std::panic::catch_unwind(|| common::crates(&root, &[("not a name", "")]))
        .expect_err("cargo locked a package named `not a name`");
    let message = failure.downcast_ref::<String>().expect("a formatted panic");
    assert!(message.contains("`not a name`"), "{message}");
}

fn xtask_in(root: &Path, command: &str) -> (Option<i32>, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg(command)
        .current_dir(root)
        .env("CARGO_HOME", common::cargo_home())
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    (
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr),
    )
}

#[test]
fn a_promise_only_a_t2_check_quotes_fails() {
    let root = with_packages("t2-only", &[("t2", CHECK_ONE)]);
    let (code, _, stderr) = xtask_in(&root, "score");
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("t2/src/lib.rs:1"), "{stderr}");
    assert!(stderr.contains("another tier"), "{stderr}");
}

#[test]
fn a_t2_quote_passes_with_a_check_in_another_package() {
    let root = with_packages("t2-and-demo", &[("t2", CHECK_ONE), ("demo", CHECK_ONE)]);
    let (code, stdout, stderr) = xtask_in(&root, "score");
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "spec 1 of 2\n");
}

#[test]
fn a_check_linked_to_a_fake_is_not_another_tier() {
    let root = with_packages(
        "t2-and-fake",
        &[("t2", CHECK_ONE), ("fake-demo", CHECK_ONE)],
    );
    let (code, _, stderr) = xtask_in(&root, "score");
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("another tier"), "{stderr}");
}

const IGNORED_ONE: &str = "// spec(A): One.\n#[test]\n#[ignore]\nfn one() {}\n";

#[test]
fn an_ignored_check_is_not_another_tier() {
    let root = with_packages(
        "t2-and-ignored",
        &[("t2", CHECK_ONE), ("demo", IGNORED_ONE)],
    );
    let (code, _, stderr) = xtask_in(&root, "score");
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("another tier"), "{stderr}");
}

/// A check quoting `sentence` whose test leaves a marker in its package when
/// it runs.
fn marks(sentence: &str) -> String {
    format!(
        "// spec(A): {sentence}\n#[test]\nfn one() {{\n    std::fs::write(std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"marker\"), \"\").unwrap();\n}}\n"
    )
}

#[test]
fn spec_reports_a_stale_quote_without_running_a_test() {
    let stale = marks("Gone.");
    let root = with_packages("spec-stale", &[("demo", &stale)]);
    let (code, stdout, stderr) = xtask_in(&root, "spec");
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("demo/src/lib.rs:1"), "{stderr}");
    assert!(stderr.contains("Gone."), "{stderr}");
    assert_eq!(stdout, "");
    assert!(!root.join("demo/marker").exists(), "{stderr}");
}

#[test]
fn spec_fails_a_promise_only_a_t2_check_quotes_without_running_a_test() {
    let one = marks("One.");
    let root = with_packages("spec-t2-only", &[("t2", &one)]);
    let (code, stdout, stderr) = xtask_in(&root, "spec");
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("t2/src/lib.rs:1"), "{stderr}");
    assert!(stderr.contains("another tier"), "{stderr}");
    assert_eq!(stdout, "");
    assert!(!root.join("t2/marker").exists(), "{stderr}");
}

#[test]
fn spec_fails_when_only_a_fake_package_quotes_a_t2_promise() {
    let root = with_packages(
        "spec-t2-and-fake",
        &[("t2", CHECK_ONE), ("fake-demo", CHECK_ONE)],
    );
    let (code, stdout, stderr) = xtask_in(&root, "spec");
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("t2/src/lib.rs:1"), "{stderr}");
    assert!(stderr.contains("another tier"), "{stderr}");
    assert_eq!(stdout, "");
}

#[test]
fn spec_passes_when_another_package_also_quotes_a_t2_promise() {
    let root = with_packages(
        "spec-t2-and-demo",
        &[("t2", CHECK_ONE), ("demo", CHECK_ONE)],
    );
    let (code, stdout, stderr) = xtask_in(&root, "spec");
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!((stdout.as_str(), stderr.as_str()), ("", ""));
}

#[test]
fn spec_leaves_what_needs_a_test_result_to_the_tests() {
    let root = with_packages(
        "spec-t2-and-ignored",
        &[("t2", CHECK_ONE), ("demo", IGNORED_ONE)],
    );
    let (code, stdout, stderr) = xtask_in(&root, "spec");
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!((stdout.as_str(), stderr.as_str()), ("", ""));
}

const MARK_PLAIN: &str = "#[test]\nfn plain() {\n    std::fs::write(std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"marker\"), \"\").unwrap();\n}\n";
const FAILING_ONE: &str =
    "// spec(A): One.\n#[test]\nfn one() {\n    panic!(\"outside check failed\");\n}\n";

#[test]
fn score_skips_xtask_fakes_zero_spec_crates_and_t2_on_healthy_trees() {
    let mark_one = marks("One.");
    let mark_two = marks("Two.");
    let root = with_packages(
        "scoped-healthy",
        &[
            ("demo", CHECK_ONE),
            ("xtask", &mark_two),
            ("fake-demo", &mark_one),
            ("uses-fake", &mark_one),
            ("plain", MARK_PLAIN),
            ("t2", &mark_one),
        ],
    );
    common::write(
        &root,
        "uses-fake/Cargo.toml",
        &format!(
            "{}[dependencies]\nfake-demo = {{ path = \"../fake-demo\" }}\n",
            common::manifest("uses-fake")
        ),
    );
    common::lockfile(&root);

    let (code, stdout, stderr) = xtask_in(&root, "score");
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "spec 1 of 2\n");
    assert!(!stderr.contains("spec: "), "{stderr}");
    for skipped in ["xtask", "fake-demo", "uses-fake", "plain", "t2"] {
        assert!(
            !root.join(skipped).join("marker").exists(),
            "{skipped} should not have run:\n{stderr}"
        );
    }
}

#[test]
fn score_runs_t2_fallback_when_outside_check_fails() {
    let mark_one = marks("One.");
    let root = with_packages(
        "scoped-t2-fallback",
        &[
            ("demo", FAILING_ONE),
            ("xtask", &mark_one),
            ("fake-demo", &mark_one),
            ("plain", MARK_PLAIN),
            ("t2", &mark_one),
        ],
    );

    let (code, stdout, stderr) = xtask_in(&root, "score");
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(stdout, "spec 1 of 2\n");
    assert!(stderr.contains("t2/src/lib.rs:1"), "{stderr}");
    assert!(stderr.contains("no passing check outside t2"), "{stderr}");
    assert!(
        root.join("t2/marker").exists(),
        "t2 fallback should have run:\n{stderr}"
    );
    for skipped in ["xtask", "fake-demo", "plain"] {
        assert!(
            !root.join(skipped).join("marker").exists(),
            "{skipped} should not have run:\n{stderr}"
        );
    }
}

#[test]
fn score_statically_scans_skipped_packages_for_findings() {
    let stale_fake = marks("Gone.");
    let orphan_plain = format!("// spec(A): One.\nfn not_a_test() {{}}\n{MARK_PLAIN}");
    let t2_with_stale = format!(
        "{}\n// spec(A): Gone2.\n#[test]\nfn stale() {{\n    std::fs::write(std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"marker\"), \"\").unwrap();\n}}\n",
        marks("One.")
    );
    let root = with_packages(
        "scoped-static-findings",
        &[
            ("demo", CHECK_ONE),
            ("fake-demo", &stale_fake),
            ("plain", &orphan_plain),
            ("t2", &t2_with_stale),
        ],
    );

    let (code, stdout, stderr) = xtask_in(&root, "score");
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(stdout, "spec 1 of 2\n");
    assert!(stderr.contains("fake-demo/src/lib.rs:1"), "{stderr}");
    assert!(stderr.contains("Gone."), "{stderr}");
    assert!(stderr.contains("plain/src/lib.rs:1"), "{stderr}");
    assert!(stderr.contains("t2/src/lib.rs:"), "{stderr}");
    assert!(stderr.contains("Gone2."), "{stderr}");
    for skipped in ["fake-demo", "plain", "t2"] {
        assert!(
            !root.join(skipped).join("marker").exists(),
            "{skipped} should not have run:\n{stderr}"
        );
    }
}

const UNCOMPILABLE_LIB: &str = "\
/// ```
/// compile_error!(\"doc-test should not run\");
/// ```
pub fn helper() {}

#[cfg(test)]
mod unit {
    compile_error!(\"0-spec lib unit tests should not build\");
}
";

const UNCOMPILABLE_ZERO_SPEC: &str =
    "compile_error!(\"0-spec integration target should not build\");\n";

#[test]
fn score_skips_doc_tests_and_zero_spec_integration_targets() {
    let lib_with_marker_doctest = format!(
        "/// ```\n\
         /// std::fs::write(std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"doc-marker\"), \"\").unwrap();\n\
         /// ```\n\
         pub fn documented() {{}}\n\
         {CHECK_ONE}"
    );
    let root = with_packages(
        "target-scoped-basic",
        &[
            ("demo", UNCOMPILABLE_LIB),
            ("lib-spec", &lib_with_marker_doctest),
        ],
    );
    common::write(&root, "demo/tests/spec_pass.rs", CHECK_ONE);
    common::write(
        &root,
        "demo/tests/spec_fail.rs",
        "// spec(A): Two.\n#[test]\nfn two() {\n    panic!(\"spec check failed\");\n}\n",
    );
    common::write(&root, "demo/tests/zero_spec.rs", UNCOMPILABLE_ZERO_SPEC);

    let (code, stdout, stderr) = xtask_in(&root, "score");
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "spec 1 of 2\n");
    assert!(!stderr.contains("Doc-tests"), "{stderr}");
    assert!(!stderr.contains("zero_spec"), "{stderr}");
    assert!(
        !root.join("lib-spec/doc-marker").exists(),
        "doc-test should not have run:\n{stderr}"
    );
}

#[test]
fn score_selects_targets_via_modules_path_attrs_and_dir_targets() {
    let root = workspace(
        "target-scoped-discovery",
        Some("# A\n\nOne. Two.\n\n# B\n\nThree. Four.\n"),
    );
    common::crates(&root, &[("demo", UNCOMPILABLE_LIB)]);
    common::write(
        &root,
        "demo/tests/imported.rs",
        "mod sub;\n#[test]\nfn placeholder() {}\n",
    );
    common::write(&root, "demo/tests/sub/mod.rs", "mod inner;\n");
    common::write(&root, "demo/tests/sub/inner.rs", CHECK_ONE);
    common::write(
        &root,
        "demo/tests/via_path.rs",
        "#[path = \"../extra/linked.rs\"]\nmod linked;\n",
    );
    common::write(&root, "demo/extra/linked.rs", "mod leaf;\n");
    common::write(
        &root,
        "demo/extra/leaf.rs",
        "// spec(A): Two.\n#[test]\nfn two() {}\n",
    );
    common::write(&root, "demo/tests/nested/main.rs", "mod cases;\n");
    common::write(
        &root,
        "demo/tests/nested/cases.rs",
        "// spec(B): Three.\n#[test]\nfn three() {}\n",
    );
    common::write(
        &root,
        "demo/src/main.rs",
        "mod commands {\n    pub mod check;\n}\nfn main() {}\n",
    );
    common::write(
        &root,
        "demo/src/commands/check.rs",
        "// spec(B): Four.\n#[test]\nfn four() {}\n",
    );
    common::write(&root, "demo/tests/zero_nested/main.rs", "mod helper;\n");
    common::write(
        &root,
        "demo/tests/zero_nested/helper.rs",
        UNCOMPILABLE_ZERO_SPEC,
    );

    let (code, stdout, stderr) = xtask_in(&root, "score");
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "spec 4 of 4\n");
    assert!(!stderr.contains("Doc-tests"), "{stderr}");
    assert!(!stderr.contains("zero_nested"), "{stderr}");
}

#[test]
fn score_statically_scans_unselected_targets_and_unreferenced_files() {
    let root = with_packages("target-scoped-static", &[("demo", UNCOMPILABLE_LIB)]);
    common::write(&root, "demo/tests/spec_pass.rs", CHECK_ONE);
    common::write(
        &root,
        "demo/tests/zero_spec_orphan.rs",
        "// spec(A): Two.\nfn not_a_test() {}\ncompile_error!(\"orphan-only target should not build\");\n",
    );
    common::write(
        &root,
        "demo/src/unreferenced.rs",
        "// spec(A): Gone.\n#[test]\nfn stale() {}\n",
    );

    let (code, stdout, stderr) = xtask_in(&root, "score");
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(stdout, "spec 1 of 2\n");
    assert!(
        stderr.contains("demo/tests/zero_spec_orphan.rs:1"),
        "{stderr}"
    );
    assert!(stderr.contains("demo/src/unreferenced.rs:1"), "{stderr}");
    assert!(stderr.contains("Gone."), "{stderr}");
}

#[test]
fn score_t2_fallback_skips_doc_tests_and_zero_spec_targets() {
    let root = with_packages(
        "target-scoped-t2-fallback",
        &[("demo", FAILING_ONE), ("t2", UNCOMPILABLE_LIB)],
    );
    common::write(&root, "t2/tests/spec_t2.rs", CHECK_ONE);
    common::write(&root, "t2/tests/zero_spec.rs", UNCOMPILABLE_ZERO_SPEC);

    let (code, stdout, stderr) = xtask_in(&root, "score");
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(stdout, "spec 1 of 2\n");
    assert!(stderr.contains("t2/tests/spec_t2.rs:1"), "{stderr}");
    assert!(stderr.contains("no passing check outside t2"), "{stderr}");
    assert!(!stderr.contains("Doc-tests"), "{stderr}");
    assert!(!stderr.contains("zero_spec"), "{stderr}");
}

/// Each check passes where it is compiled, so a Mac and Linux count the same.
#[test]
fn score_says_how_many_sentences_only_a_mac_proves() {
    let linux = format!("#[cfg(target_os = \"linux\")]\nmod linux {{\n{CHECK_ONE}}}\n");
    let root = with_packages("only-mac", &[("demo", &linux)]);
    common::write(
        &root,
        "demo/tests/mac.rs",
        "#![cfg(target_os = \"macos\")]\n// spec(A): One.\n// spec(A): Two.\n#[test]\nfn two() {}\n",
    );
    let (code, stdout, stderr) = xtask_in(&root, "score");
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "spec 2 of 2\nonly a Mac proves 1 of them\n");
    let json = score(&root, &["--json"]);
    assert_eq!(
        String::from_utf8_lossy(&json.stdout),
        "{\"spec\":{\"proven\":2,\"promises\":2,\"only_mac\":1}}\n"
    );
}

/// A Mac runs the check, so only a pass counts there, and one that ends its
/// program has no result.
#[cfg(target_os = "macos")]
#[test]
fn a_check_that_fails_or_crashes_on_this_mac_proves_nothing() {
    let crashing = FAILING_ONE.replace("panic!(\"outside check failed\")", "std::process::exit(1)");
    assert!(crashing.contains("exit"));
    for (name, check) in [("failing-mac", FAILING_ONE), ("crashing-mac", &crashing)] {
        let lib = format!("#[cfg(target_os = \"macos\")]\nmod mac {{\n{check}}}\n");
        let root = with_packages(name, &[("demo", &lib)]);
        let (code, stdout, stderr) = xtask_in(&root, "score");
        assert_eq!(code, Some(0), "{stderr}");
        assert_eq!(stdout, "spec 0 of 2\n", "{name}");
    }
}
