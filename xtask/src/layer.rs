//! The compositor's OS layer, which `guest/os/pin.toml` pins. A merge whose
//! rebased tree pins a layer that doesn't hold the compositor it builds
//! publishes the layer again, as HARNESS.md's merge sequence says.

use crate::forge::Gh;
use crate::json::{self, Json};
use crate::{Problem, base, workspace};
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

/// The file that pins the OS layers.
pub const PIN: &str = "guest/os/pin.toml";
/// The header of the compositor's table in it.
const TABLE: &str = "[compositor]";
/// The check that the pinned layer holds the compositor built here, as its
/// package, its test program, and its name. The gate runs it first, by the
/// same names, and the tests of `gate.rs` check that the tree has it.
const CHECK: [&str; 3] = [
    "erofs",
    "round_trip",
    "the_pinned_compositor_layer_holds_the_compositor_built_here",
];
/// How long a merge waits between two looks at the layer's build.
const LOOK_AGAIN: Duration = Duration::from_secs(15);
/// Where a merge clones the repository that publishes the layer, in its tree.
const CLONE: &str = "target/xtask-guest";

/// What comes before the compositor's table in a pin, the table, and what
/// comes after it. The table runs from its header to the next table.
fn split(text: &str) -> Option<(&str, &str, &str)> {
    let starts = || {
        let after = text.match_indices('\n').map(|(at, _)| at + 1);
        std::iter::once(0)
            .chain(after)
            .filter(|&at| at < text.len())
    };
    let start = starts().find(|&at| text[at..].lines().next() == Some(TABLE))?;
    let end = starts()
        .find(|&at| at > start && text[at..].starts_with('['))
        .unwrap_or(text.len());
    Some((&text[..start], &text[start..end], &text[end..]))
}

/// The pin that merging `theirs` into `ours`, from `base`, gives when they
/// differ outside the compositor's table on one side at most. It has the
/// table of `ours`.
fn with_our_table(base: &str, ours: &str, theirs: &str) -> Option<String> {
    let [base, ours, theirs] = [base, ours, theirs].map(split);
    let [
        (before, _, after),
        (ours_before, table, ours_after),
        (their_before, _, their_after),
    ] = [base?, ours?, theirs?];
    let (before, after) = if (their_before, their_after) == (before, after) {
        (ours_before, ours_after)
    } else if (ours_before, ours_after) == (before, after) {
        (their_before, their_after)
    } else {
        return None;
    };
    Some(format!("{before}{table}{after}"))
}

/// Resolves a rebase that stopped on a conflict when nothing but the
/// compositor's table in the pin conflicts. It takes the table that the
/// rebase builds on, which is `main`'s, and stages the pin. Says whether it
/// did.
pub fn take_mains_table(tree: &Path) -> Result<bool, Problem> {
    let unmerged = base::git_text(tree, &["diff", "--name-only", "--diff-filter=U"])?;
    if unmerged.trim() != PIN {
        return Ok(false);
    }
    // In a rebase, the side it builds on is ours, and the commit it replays
    // is theirs.
    let stage = |number: u8| -> Result<Option<String>, Problem> {
        let output = base::git(tree, &["show", &format!(":{number}:{PIN}")])?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        Ok(output.status.success().then_some(text))
    };
    let (Some(base), Some(ours), Some(theirs)) = (stage(1)?, stage(2)?, stage(3)?) else {
        return Ok(false);
    };
    let Some(merged) = with_our_table(&base, &ours, &theirs) else {
        return Ok(false);
    };
    fs::write(tree.join(PIN), merged).map_err(|e| Problem(format!("couldn't write {PIN}: {e}")))?;
    base::git_text(tree, &["add", "--", PIN])?;
    Ok(true)
}

/// Whether the tree pins a compositor's layer with what it is built from,
/// which the check of the pin compares.
pub fn pinned(tree: &Path) -> bool {
    let text = fs::read_to_string(tree.join(PIN)).unwrap_or_default();
    split(&text).is_some_and(|(_, table, _)| value(table, "sources").is_some())
}

/// The `sources` that the check of the compositor's pin asks for, when the
/// pinned layer doesn't hold the compositor that `tree` builds. The check
/// runs as the gate runs it, so the gate needn't build it again.
pub fn wanted_sources(tree: &Path) -> Result<Option<String>, Problem> {
    let [package, program, test] = CHECK;
    let args = ["test", "--package", package, "--locked", "--test", program];
    let output = Command::new("cargo")
        .args(args)
        .args(["--", "--exact", test])
        .current_dir(tree)
        .env("CC", "false")
        .env("CXX", "false")
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(workspace::no_cargo)?;
    if output.status.success() {
        return Ok(None);
    }
    let _ = io::stderr().write_all(&output.stdout);
    Ok(sources_in(&String::from_utf8_lossy(&output.stdout)))
}

/// The `sources` that a failed check names, as `sources = "<digest>"`.
fn sources_in(said: &str) -> Option<String> {
    let (_, rest) = said.split_once("sources = \"")?;
    let (sources, _) = rest.split_once('"')?;
    let digest = !sources.is_empty() && sources.bytes().all(|byte| byte.is_ascii_hexdigit());
    digest.then(|| sources.to_string())
}

/// The value of `key` in a table, as `key = "value"`.
fn value<'a>(table: &'a str, key: &str) -> Option<&'a str> {
    table.lines().find_map(|line| {
        let value = line.strip_prefix(key)?.strip_prefix(" = \"")?;
        value.strip_suffix('"')
    })
}

/// The table with each of `values` in place of what it held.
fn with_values(table: &str, values: &[(&str, &str)]) -> String {
    let line = |line: &str| {
        let held = |key: &str| value(line, key).is_some();
        match values.iter().find(|(key, _)| held(key)) {
            Some((key, value)) => {
                let end = if line.ends_with('\n') { "\n" } else { "" };
                format!("{key} = \"{value}\"{end}")
            }
            None => line.to_string(),
        }
    };
    table.split_inclusive('\n').map(line).collect()
}

/// Publishes the compositor's layer from `commit`, which GitHub has, in the
/// repository whose release the tree's pin names, and pins it in the tree,
/// with `sources`, in a commit of its own.
pub fn publish(gh: &Gh, tree: &Path, commit: &str, sources: &str) -> Result<(), Problem> {
    let path = tree.join(PIN);
    let text =
        fs::read_to_string(&path).map_err(|e| Problem(format!("couldn't read {PIN}: {e}")))?;
    let unpinned = || Problem(format!("{PIN} pins no compositor's layer from a release"));
    let (before, table, after) = split(&text).ok_or_else(unpinned)?;
    let (version, url) = (value(table, "version"), value(table, "url"));
    let (Some(version), Some(url)) = (version, url) else {
        return Err(unpinned());
    };
    // As https://github.com/<owner>/<repository>/releases/download/<tag>/<file>.
    let release = url
        .strip_prefix("https://github.com/")
        .ok_or_else(unpinned)?;
    let parts: Vec<&str> = release.split('/').collect();
    let [owner, name, "releases", "download", tag, file] = parts[..] else {
        return Err(unpinned());
    };
    let prefix = tag.strip_suffix(version).ok_or_else(unpinned)?;
    let repository = format!("{owner}/{name}");
    let remote = format!("https://github.com/{repository}.git");
    let tag = build(tree, &remote, tag, commit)?;
    let sha256 = built(gh, &repository, &tag, file)?;
    let values = [
        ("version", tag.strip_prefix(prefix).ok_or_else(unpinned)?),
        (
            "url",
            &format!("https://github.com/{repository}/releases/download/{tag}/{file}"),
        ),
        ("sha256", &sha256),
        ("sources", sources),
    ];
    let table = with_values(table, &values);
    fs::write(&path, format!("{before}{table}{after}"))
        .map_err(|e| Problem(format!("couldn't write {PIN}: {e}")))?;
    base::git_text(tree, &["add", "--", PIN])?;
    let message = format!("Pin the compositor's layer built from {}", &commit[..7]);
    base::git_text(tree, &["commit", "-q", "-m", &message])?;
    Ok(())
}

/// Has `remote` build the layer from `commit`, and gives the tag that starts
/// the build. Its `os/source.txt` names the commit on `main`, and a tag like
/// `tag`, which ends in a number after its last `.`, marks that: the one
/// after the newest, or the newest that an earlier merge pushed before it
/// stopped.
fn build(tree: &Path, remote: &str, tag: &str, commit: &str) -> Result<String, Problem> {
    let (stem, _) = tag
        .rsplit_once('.')
        .ok_or_else(|| Problem(format!("the tag {tag} ends in no number")))?;
    let clone = tree.join(CLONE);
    if clone.exists() {
        fs::remove_dir_all(&clone)
            .map_err(|e| Problem(format!("couldn't remove {}: {e}", clone.display())))?;
    }
    let path = clone.display().to_string();
    base::git_text(tree, &["clone", "-q", "--depth", "1", remote, &path])?;
    let source = clone.join("os/source.txt");
    let read = fs::read_to_string(&source)
        .map_err(|e| Problem(format!("couldn't read os/source.txt in {remote}: {e}")))?;
    if !read.lines().any(|line| line.starts_with("commit = ")) {
        return Err(Problem(format!(
            "os/source.txt in {remote} names no commit to build from"
        )));
    }
    let named = format!("commit = {commit}");
    if !read.lines().any(|line| line == named) {
        let line = |line: &str| match line.strip_prefix("commit = ") {
            Some(_) => format!("{named}\n"),
            None => format!("{line}\n"),
        };
        let written: String = read.lines().map(line).collect();
        fs::write(&source, written)
            .map_err(|e| Problem(format!("couldn't write os/source.txt: {e}")))?;
        let message = format!(
            "Build the compositor's OS layer from Agent+ at {}",
            &commit[..7]
        );
        base::git_text(&clone, &["commit", "-q", "-a", "-m", &message])?;
    }
    let head = base::git_text(&clone, &["rev-parse", "HEAD"])?;
    let listed = base::git_text(&clone, &["ls-remote", "--tags", "--refs", "origin"])?;
    // Each tag like `tag`, by its number, and whether it marks the head.
    let tags: Vec<(u64, &str, bool)> = listed
        .lines()
        .filter_map(|line| {
            let (marked, name) = line.split_once("\trefs/tags/")?;
            let number = name.strip_prefix(stem)?.strip_prefix('.')?.parse().ok()?;
            Some((number, name, marked == head.trim()))
        })
        .collect();
    // Of the tags at the head, the newest started the newest build.
    if let Some((_, name, _)) = tags.iter().filter(|(_, _, at)| *at).max() {
        let _ = fs::remove_dir_all(&clone);
        return Ok(name.to_string());
    }
    let newest = tags.iter().map(|(number, _, _)| *number).max().unwrap_or(0);
    let tag = format!("{stem}.{}", newest + 1);
    base::git_text(&clone, &["tag", "--no-sign", &tag])?;
    let marked = format!("refs/tags/{tag}");
    let pushed = [
        "push",
        "-q",
        "--atomic",
        "origin",
        "HEAD:refs/heads/main",
        &marked,
    ];
    base::git_text(&clone, &pushed)?;
    let _ = fs::remove_dir_all(&clone);
    Ok(tag)
}

/// The SHA-256 of `file` in the release that `tag` starts in `repository`,
/// once its build has passed. A look that GitHub fails is tried again, and
/// the merge's timeout ends a build that takes too long.
fn built(gh: &Gh, repository: &str, tag: &str, file: &str) -> Result<String, Problem> {
    let read = |args: &str| {
        let text = gh.api(&[args])?;
        json::parse(&text).map_err(|e| Problem(format!("couldn't read `gh api {args}`: {e}")))
    };
    let runs = format!("repos/{repository}/actions/runs?branch={tag}&event=push");
    loop {
        let listed = read(&runs).unwrap_or_else(|Problem(message)| {
            eprintln!("merge: {message}");
            Json::Null
        });
        let run = (listed.get("workflow_runs").and_then(Json::as_arr)).and_then(<[Json]>::first);
        let field = |name: &str| run.and_then(|run| run.get(name)).and_then(Json::as_str);
        if field("status") == Some("completed") {
            if field("conclusion") != Some("success") {
                return Err(Problem(format!(
                    "the build of the compositor's layer {tag} failed. Rerun it, and run this command again: {}",
                    field("html_url").unwrap_or(&runs)
                )));
            }
            break;
        }
        thread::sleep(LOOK_AGAIN);
    }
    let release = read(&format!("repos/{repository}/releases/tags/{tag}"))?;
    let assets = release.get("assets").and_then(Json::as_arr).unwrap_or(&[]);
    let named = |asset: &&Json| asset.get("name").and_then(Json::as_str) == Some(file);
    let digest = assets
        .iter()
        .find(named)
        .and_then(|asset| asset.get("digest"));
    let digest = digest
        .and_then(Json::as_str)
        .and_then(|d| d.strip_prefix("sha256:"));
    digest.map(str::to_string).ok_or_else(|| {
        Problem(format!(
            "the release {tag} in {repository} has no {file} with a SHA-256"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIN_TEXT: &str = "version = \"1\"\n\n[desktop]\nversion = \"2\"\n\n[compositor]\nversion = \"13-ap.3\"\n# a comment\nsources = \"aa\"\n\n[later]\nversion = \"4\"\n";

    #[test]
    fn the_compositors_table_runs_from_its_header_to_the_next_table() {
        let (before, table, after) = split(PIN_TEXT).unwrap();
        assert_eq!(before, "version = \"1\"\n\n[desktop]\nversion = \"2\"\n\n");
        assert_eq!(
            table,
            "[compositor]\nversion = \"13-ap.3\"\n# a comment\nsources = \"aa\"\n\n"
        );
        assert_eq!(after, "[later]\nversion = \"4\"\n");
        assert_eq!(
            split("[compositor]\nversion = \"1\"\n").unwrap().1,
            "[compositor]\nversion = \"1\"\n"
        );
        assert_eq!(split("[desktop]\nversion = \"1\"\n"), None);
    }

    #[test]
    fn a_conflict_only_in_the_compositors_table_takes_ours() {
        let ours = PIN_TEXT.replace("13-ap.3", "13-ap.5");
        let theirs = PIN_TEXT.replace("13-ap.3", "13-ap.4");
        assert_eq!(with_our_table(PIN_TEXT, &ours, &theirs), Some(ours.clone()));
        // A change outside the table on one side stays.
        let theirs = theirs.replace("version = \"2\"", "version = \"3\"");
        let merged = PIN_TEXT
            .replace("13-ap.3", "13-ap.5")
            .replace("version = \"2\"", "version = \"3\"");
        assert_eq!(with_our_table(PIN_TEXT, &ours, &theirs), Some(merged));
        // Changes outside it on both sides are for a person to merge.
        let ours = ours.replace("version = \"4\"", "version = \"5\"");
        assert_eq!(with_our_table(PIN_TEXT, &ours, &theirs), None);
    }

    #[test]
    fn the_sources_come_from_what_the_check_says() {
        let said = "---- the_pinned stdout ----\nthread panicked at x.rs:1:5:\nthe compositor differs. Pin it in guest/os/pin.toml, with `sources = \"0a9f\"`\n";
        assert_eq!(sources_in(said).as_deref(), Some("0a9f"));
        assert_eq!(sources_in("the compositor's pin has a sources"), None);
        assert_eq!(sources_in("sources = \"\""), None);
        assert_eq!(sources_in("sources = \"not hex\""), None);
    }

    /// The check says what `sources_in` reads, so the merge can pin it.
    #[test]
    fn the_check_of_the_pin_names_the_sources_it_wants() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let [package, program, test] = CHECK;
        let path = root.join(format!("crates/{package}/tests/{program}.rs"));
        let text = fs::read_to_string(&path).unwrap();
        let named = format!("fn {test}()");
        let (_, check) = text.split_once(&named).expect("the check is there");
        let check = check.split("\nfn ").next().unwrap();
        assert!(
            check.contains(r#"`sources = \"{here}\"`"#),
            "{}",
            path.display()
        );
    }

    #[test]
    fn a_new_pin_keeps_what_it_doesnt_replace() {
        let table = "[compositor]\nversion = \"1\"\n# about it\nversions = \"x\"\nsources = \"aa\"";
        let values = [("version", "2"), ("sources", "bb")];
        assert_eq!(
            with_values(table, &values),
            "[compositor]\nversion = \"2\"\n# about it\nversions = \"x\"\nsources = \"bb\""
        );
        assert_eq!(value(table, "sources"), Some("aa"));
        assert_eq!(value(table, "url"), None);
    }
}
