//! The nightly mutation step: changes the code that changed since the last
//! report, and files an issue for each crate where a check didn't notice.

use crate::forge::{Gh, OpenIssue};
use crate::limit::{self, Deadline};
use crate::lock::Hold;
use crate::workspace::{self, Package};
use crate::{Problem, Verdict, base, remove, report};
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const SECONDS: u64 = 3600;
const SECONDS_OVERRIDE: &str = "XTASK_MUTATION_SECONDS";
const OUTPUT: &str = "target/mutants";
const MAX_LISTED: usize = 100;
/// `cargo mutants` ran to the end: nothing missed, missed, or timed out.
const COMPLETED: [i32; 3] = [0, 2, 3];
/// The harness's own packages, which fakes join by their `fake-` prefix.
const NOT_PRODUCT: [&str; 4] = ["fuzz", "t1", "t2", "xtask"];

/// Whether `cargo mutants` covers a workspace package of this name: every
/// workspace member except `fuzz`, `t1`, `t2`, `xtask`, and `fake-*`.
pub fn is_product(name: &str) -> bool {
    !name.starts_with("fake-") && !NOT_PRODUCT.contains(&name)
}

/// Fails before the nightly's first step when `cargo mutants` can't run, so a
/// night doesn't spend its earlier steps only to fail at the last one.
pub fn require_tool(root: &Path) -> Result<(), Problem> {
    let output = Command::new("cargo")
        .args(["mutants", "--version"])
        .current_dir(root)
        .output()
        .map_err(workspace::no_cargo)?;
    if output.status.success() {
        return Ok(());
    }
    Err(Problem(format!(
        "`cargo mutants` can't run: {}. Install it with `cargo install --locked cargo-mutants`",
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// `None` when nothing it covers has changed. Survivors become issues, so they
/// don't fail the night. The job stops at its own limit, or at `deadline`,
/// whichever comes first.
pub fn run(root: &Path, hold: &Hold, deadline: Deadline) -> Result<Option<Verdict>, Problem> {
    let gh = Gh::new(root);
    let issues = gh.open_issues()?;
    let changed = changed_packages(root, &gh, &issues)?;
    if changed.is_empty() {
        return Ok(None);
    }
    let output = root.join(OUTPUT);
    clear_output(&output)?;
    // A killed run can't clean up its copies of the tree. Here, the next run does.
    let temp = output.join("tmp");
    fs::create_dir_all(&temp).map_err(|e| Problem(format!("couldn't create {OUTPUT}: {e}")))?;
    // Each test binary runs as a job of its own, so a mutant that runs away
    // takes only its own processes with it, and `cargo test` sees it fail.
    let runner = output.join("runner");
    write_script(&runner, &limit::job_script()?)?;
    let limit = deadline.limit(limit::seconds(SECONDS_OVERRIDE, SECONDS)?)?;
    let finished = limit::run(
        hold,
        root,
        Path::new("cargo"),
        &arguments(&changed, &runner),
        &[("TMPDIR", temp.as_os_str())],
        limit,
    )?;
    if finished.timed_out {
        println!("mutation: stopped at the {limit} second limit");
    } else if !finished
        .status
        .code()
        .is_some_and(|code| COMPLETED.contains(&code))
    {
        return Err(Problem(format!(
            "`cargo mutants` didn't finish: {}",
            finished.status
        )));
    }
    let missed = match fs::read_to_string(output.join("mutants.out/missed.txt")) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => return Err(Problem(format!("couldn't read the survivors: {error}"))),
    };
    for (package, directory) in &changed {
        file_issue(&gh, &issues, &package.name, directory, &missed)?;
    }
    Ok(Some(Verdict::Pass))
}

/// Clears `output`, first restoring owner permissions on any directories a
/// killed or failed mutant test left unreadable or read-only.
fn clear_output(output: &Path) -> Result<(), Problem> {
    remove::open(output);
    if let Err(error) = fs::remove_dir_all(output)
        && error.kind() != ErrorKind::NotFound
    {
        return Err(Problem(format!("couldn't clear {OUTPUT}: {error}")));
    }
    Ok(())
}

/// The product's crates touched since the last report, sorted by name, each
/// with its directory relative to `root`.
fn changed_packages(
    root: &Path,
    gh: &Gh,
    issues: &[OpenIssue],
) -> Result<Vec<(Package, String)>, Problem> {
    let start = report::mutation_start(root, gh, issues)?;
    let files = base::git_text(root, &["log", &start, "--name-only", "--format=", "HEAD"])?;
    let mut changed = Vec::new();
    for package in workspace::packages(root)? {
        let Ok(directory) = package.directory.strip_prefix(root) else {
            continue;
        };
        let directory = directory.to_string_lossy().into_owned();
        let prefix = format!("{directory}/");
        if is_product(&package.name) && files.lines().any(|file| file.starts_with(&prefix)) {
            changed.push((package, directory));
        }
    }
    changed.sort_by(|(a, _), (b, _)| a.name.cmp(&b.name));
    Ok(changed)
}

fn write_script(path: &Path, script: &str) -> Result<(), Problem> {
    fs::write(path, script)
        .and_then(|()| fs::set_permissions(path, fs::Permissions::from_mode(0o755)))
        .map_err(|error| Problem(format!("couldn't write {}: {error}", path.display())))
}

/// `runner` is given to `cargo` as a TOML string, which is quoted the way Rust
/// quotes one for debugging, as long as it holds no control characters. It is
/// set for the triple of a Rust that links glibc, as the nightly job's does,
/// because Cargo takes that before a runner for a `cfg`, such as the one that
/// `scripts/setup-worktree.sh` sets, and refuses two of those.
fn arguments(changed: &[(Package, String)], runner: &Path) -> Vec<String> {
    let mut arguments: Vec<String> = ["mutants", "--colors", "never", "--no-shuffle"]
        .map(String::from)
        .to_vec();
    arguments.push(format!(
        "--cargo-arg=--config=target.{}-unknown-linux-gnu.runner=[{:?}]",
        env::consts::ARCH,
        runner.to_string_lossy()
    ));
    arguments.extend(["-o", OUTPUT].map(String::from));
    for (package, _) in changed {
        arguments.push("-p".to_string());
        arguments.push(package.name.clone());
    }
    arguments
}

fn file_issue(
    gh: &Gh,
    issues: &[OpenIssue],
    name: &str,
    directory: &str,
    missed: &str,
) -> Result<(), Problem> {
    let prefix = format!("{directory}/");
    let survivors: Vec<&str> = missed
        .lines()
        .filter(|line| line.starts_with(&prefix))
        .collect();
    let title = format!("Mutants survive in {name}");
    if survivors.is_empty() || issues.iter().any(|issue| issue.title == title) {
        return Ok(());
    }
    let mut list = String::new();
    for survivor in survivors.iter().take(MAX_LISTED) {
        list.push_str(&format!("- `{survivor}`\n"));
    }
    if survivors.len() > MAX_LISTED {
        list.push_str(&format!("- and {} more\n", survivors.len() - MAX_LISTED));
    }
    let count = survivors.len();
    let noun = if count == 1 { "mutant" } else { "mutants" };
    // The list sits in a fold, so the issue is short for a person to read.
    // GitHub renders the list only with the blank line after the summary.
    let body = format!(
        "## Goal\nA check notices each of these changes to `{name}`, or the code they change is gone.\n\n## Definition of done\n`cargo mutants -p {name}` no longer reports these as missed:\n\n<details>\n<summary>{count} missed {noun}</summary>\n\n{list}\n</details>\n\n## Touches\n`{directory}`\n"
    );
    gh.create_issue(&title, &body)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{clear_output, is_product};
    use std::env;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let root =
                env::temp_dir().join(format!("xtask-mutation-{}-{name}", std::process::id()));
            crate::remove::open(&root);
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            crate::remove::open(&self.0);
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn product_selection_excludes_harness_and_fake_crates() {
        for name in ["ap", "vmm", "share", "agentfile", "store", "compositor"] {
            assert!(is_product(name), "{name} should be a product crate");
        }
        for name in [
            "fuzz",
            "t1",
            "t2",
            "xtask",
            "fake-harness",
            "fake-upstream",
            "fake-vm",
        ] {
            assert!(!is_product(name), "{name} should not be a product crate");
        }
    }

    #[test]
    fn clear_output_ignores_missing_directory() {
        let scratch = Scratch::new("missing");
        clear_output(&scratch.0.join("mutants")).unwrap();
    }

    #[test]
    fn clear_output_removes_restricted_tree_without_following_symlinks() {
        let scratch = Scratch::new("restricted");
        let output = scratch.0.join("mutants");
        let nested = output.join("tmp/outer/inner");
        fs::create_dir_all(&nested).unwrap();
        let file = nested.join("file");
        fs::write(&file, "x\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();

        let outside = scratch.0.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o555)).unwrap();
        symlink(&outside, output.join("tmp/link")).unwrap();

        fs::set_permissions(&nested, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(nested.parent().unwrap(), fs::Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(&output, fs::Permissions::from_mode(0o555)).unwrap();

        clear_output(&output).unwrap();
        assert!(!output.exists());
        assert_eq!(
            fs::symlink_metadata(&outside).unwrap().permissions().mode() & 0o777,
            0o555
        );
    }
}
