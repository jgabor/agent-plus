//! A merge whose rebase finds that `main` pinned another layer of the
//! compositor while the PR waited.

use super::*;
use std::os::unix::fs::PermissionsExt;

/// A check like the one in `crates/erofs/tests/round_trip.rs`. The pin holds
/// the compositor built here when its `sources` is what `compositor.txt`
/// holds, its lines joined, and then what `guest/os/compositor.sh` names, as
/// `script` writes it. Otherwise it names the `sources` that the pin needs, as
/// that check does. With a home outside the tree's target directory,
/// it fails and names none, so the merge doesn't publish the layer.
const PIN_CHECK: &str = include_str!("../fixtures/merge/pin_check.rs");

/// A pin of the desktop layer, and of the compositor's layer `version`.
fn pin(version: &str, sha256: &str, sources: &str) -> String {
    format!(
        "# The layers.\n[desktop]\nversion = \"13-ap.1\"\n\n[compositor]\nversion = \"{version}\"\nurl = \"https://github.com/o/r-guest/releases/download/os-compositor-{version}/compositor.erofs\"\nsha256 = \"{sha256}\"\n# What the compositor is built from.\nsources = \"{sources}\"\n"
    )
}

/// `pin`, with the compositor's layer for an arm64 guest too.
fn both(version: &str, sha256: &str, sources: &str) -> String {
    let pin = pin(version, sha256, sources);
    let sha256 = match sha256 {
        LAYER_DIGEST => ARM64_DIGEST.to_string(),
        other => format!("{other}64"),
    };
    format!(
        "{pin}\n[compositor_arm64]\nversion = \"{version}\"\nurl = \"https://github.com/o/r-guest/releases/download/os-compositor-arm64-{version}/compositor.erofs\"\nsha256 = \"{sha256}\"\nsources = \"{sources}\"\n"
    )
}

/// A script that builds a layer, and differs from one with another `text`.
fn script(text: &str) -> String {
    format!("#!/bin/sh\n: {text}\n")
}

/// What writes a pin: `pin` or `both`.
type Pin = fn(&str, &str, &str) -> String;

/// The guest's repository, as GitHub would hold it: `os/source.txt` on
/// `main`, and there each of `scripts`, by its name and `text`, and the tag of
/// each release that a pin from `pin` names, of each of `versions`. Gives the
/// settings that send git there in place of GitHub.
fn guest(
    repo: &Repo,
    pin: Pin,
    versions: &[&str],
    scripts: &[(&str, &str)],
) -> [(String, String); 3] {
    let parent = repo.root.parent().unwrap();
    let work = parent.join("guest-work");
    let git = |directory: &Path, args: &[&str]| {
        let output = repo
            .command("git")
            .current_dir(directory)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
    };
    common::write(
        &work,
        "os/source.txt",
        "repository = https://github.com/o/r\ncommit = 0\n",
    );
    for (name, text) in scripts {
        common::write_tool(&work.join("os").join(name), &script(text));
    }
    git(&work, &["init", "-q", "-b", "main"]);
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "Build"]);
    for version in versions {
        for url in pin(version, "", "")
            .lines()
            .filter(|l| l.starts_with("url"))
        {
            git(&work, &["tag", url.split('/').nth(7).unwrap()]);
        }
    }
    let bare = parent.join("guest/r-guest.git");
    let (work, bare) = (work.display().to_string(), bare.display().to_string());
    git(parent, &["clone", "-q", "--bare", &work, &bare]);
    [
        ("GIT_CONFIG_COUNT".to_string(), "1".to_string()),
        (
            "GIT_CONFIG_KEY_0".to_string(),
            format!("url.{}/guest/.insteadOf", parent.display()),
        ),
        (
            "GIT_CONFIG_VALUE_0".to_string(),
            "https://github.com/o/".to_string(),
        ),
    ]
}

/// What git prints for `args` in the guest's repository.
fn in_guest(repo: &Repo, args: &[&str]) -> String {
    let bare = repo.root.parent().unwrap().join("guest/r-guest.git");
    let output = repo
        .command(real("git"))
        .arg("--git-dir")
        .arg(bare)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {}", stderr(&output));
    stdout(&output).trim().to_string()
}

/// The scripts that `os` holds at a commit, each by its mode, blob, and name,
/// from what `git ls-tree` prints for it.
fn scripts_in(listed: &str) -> Vec<&str> {
    let lines = listed.lines();
    lines.filter(|line| line.ends_with(".sh")).collect()
}

/// `main` holds a compositor, the scripts that build its layer, and that layer,
/// `13-ap.1`, as `pin` writes it, and the PR's branch adds `on_branch`.
fn pinned(name: &str, pin: Pin, on_branch: &[(&str, &str)]) -> Repo {
    let erofs = common::manifest("erofs");
    let first = pin("13-ap.1", "a1", "aa00ff");
    let [build, debian, rust, compositor] = ["b1", "d1", "e1", "ff"].map(script);
    changing(
        name,
        &[
            ("crates/erofs/Cargo.toml", erofs.as_str()),
            ("crates/erofs/src/lib.rs", "pub fn f() {}\n"),
            ("crates/erofs/tests/round_trip.rs", PIN_CHECK),
            ("compositor.txt", "aa\n00\n"),
            ("guest/os/build.sh", build.as_str()),
            ("guest/os/debian.sh", debian.as_str()),
            ("guest/os/rust.sh", rust.as_str()),
            ("guest/os/compositor.sh", compositor.as_str()),
            ("guest/os/pin.toml", first.as_str()),
        ],
        on_branch,
    )
}

/// Another PR that changed the compositor merges, with its own layer,
/// `13-ap.4`, which the scripts on `main` built, now executable. The guest's
/// repository has every layer up to it, and `scripts`. Gives the settings that
/// send git there.
fn replace_the_layer(repo: &Repo, pin: Pin, scripts: &[(&str, &str)]) -> [(String, String); 3] {
    repo.git(&["checkout", "-q", "main"]);
    repo.write("compositor.txt", "bb\n00\n");
    for name in ["build.sh", "debian.sh", "rust.sh", "compositor.sh"] {
        let script = repo.root.join("guest/os").join(name);
        fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    repo.write("guest/os/pin.toml", &pin("13-ap.4", "a4", "bb00ff"));
    repo.commit();
    repo.git(&["push", "-q", "origin", "main"]);
    repo.git(&["checkout", "-q", BRANCH]);
    repo.forget_calls();
    let versions = ["13-ap.1", "13-ap.2", "13-ap.3", "13-ap.4"];
    guest(repo, pin, &versions, scripts)
}

/// A branch that changes the compositor's script and pins its own layer,
/// `13-ap.2`, and then pins `13-ap.3` in a commit of its own, as a worker does
/// once `main` has moved. Meanwhile `main` gained another change to the
/// compositor, and its layer, `13-ap.4`. Each is pinned for both architectures.
/// The guest's repository has them all, but its scripts aren't the branch's:
/// two differ, and one isn't there. Gives the settings that send git there.
fn racing(name: &str) -> (Repo, [(String, String); 3]) {
    let ours = both("13-ap.2", "a2", "aa00cc");
    let again = both("13-ap.3", "a3", "aa00cc");
    let changed = script("cc");
    let repo = pinned(
        name,
        both,
        &[
            ("guest/os/compositor.sh", changed.as_str()),
            ("guest/os/pin.toml", ours.as_str()),
        ],
    );
    repo.change_branch("guest/os/pin.toml", &again);
    let theirs = [
        ("build.sh", "b0"),
        ("debian.sh", "d1"),
        ("compositor.sh", "ff"),
    ];
    let settings = replace_the_layer(&repo, both, &theirs);
    (repo, settings)
}

#[cfg(target_os = "linux")]
#[test]
fn a_compositor_layer_that_main_replaced_is_published_again_from_the_rebased_branch() {
    let (repo, settings) = racing("layer");
    // The rebase goes on without an editor.
    let output = repo.output(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .args(["merge", "9"])
            .envs(settings)
            .env("GIT_EDITOR", "false"),
    );
    assert_merged(&repo, &output);

    // The layer is built from the branch rebased onto `main`, which the merge
    // pushed first, and the commit above it pins the layer. The branch's own
    // pins went in the rebase, with the commit that held only a pin.
    let merged = fs::read_to_string(repo.bin.join("merged")).unwrap();
    let built = repo.origin(&["rev-parse", &format!("{}~2", merged.trim())]);
    let main = repo.origin(&["rev-parse", "refs/heads/main~1"]);
    assert_eq!(repo.origin(&["rev-parse", &format!("{built}~1")]), main);
    let source = in_guest(&repo, &["show", "refs/heads/main:os/source.txt"]);
    assert_eq!(
        source,
        format!("repository = https://github.com/o/r\ncommit = {built}")
    );
    // The scripts there are the tree's, in place of the ones that differed.
    let there = in_guest(&repo, &["ls-tree", "os-compositor-13-ap.5:os"]);
    let here = repo.origin(&["ls-tree", &format!("{built}:guest/os")]);
    assert_eq!(scripts_in(&there), scripts_in(&here));
    assert_eq!(here.matches("100755 blob").count(), 4, "{here}");
    let published = in_guest(&repo, &["tag", "--points-at", "refs/heads/main"]);
    let tags = ["os-compositor-13-ap.5", "os-compositor-arm64-13-ap.5"];
    assert_eq!(published.lines().collect::<Vec<_>>(), tags);
    // One push starts both builds, and the merge waits for each.
    let calls = repo.calls();
    let [x86_64, arm64] = tags;
    let push = format!("HEAD:refs/heads/main refs/tags/{x86_64} refs/tags/{arm64}\n");
    assert_eq!(calls.matches("refs/tags/os-").count(), 2, "{calls}");
    assert!(calls.contains(&push), "{calls}");
    for tag in tags {
        assert!(calls.contains(&format!("runs?branch={tag}&")), "{calls}");
    }
    let pinned = repo.origin(&["show", &format!("{}~1:guest/os/pin.toml", merged.trim())]);
    assert_eq!(pinned, both("13-ap.5", LAYER_DIGEST, "bb00cc").trim_end());
    let changed = repo.origin(&[
        "diff",
        "--name-only",
        &built,
        &format!("{}~1", merged.trim()),
    ]);
    assert_eq!(changed, "guest/os/pin.toml");

    // The PR showed the rebased branch while the layer was built.
    assert!(
        posts(&repo).contains(&(
            built.clone(),
            "pending Waiting: the compositor's layer".to_string()
        )),
        "{:?}",
        posts(&repo)
    );
}

/// A merge that stopped while the layer built leaves what the next merge
/// goes on from: it waits for the same build. Once that merge has pinned the
/// layer, a merge after it publishes nothing.
#[cfg(target_os = "linux")]
#[test]
fn a_merge_that_stopped_after_it_published_goes_on_from_there() {
    let (repo, settings) = racing("layer-again");
    let merge = |killed_on: Option<&str>| {
        let _ = fs::remove_file(repo.bin.join("killed"));
        repo.forget_calls();
        let mut command = repo.command(env!("CARGO_BIN_EXE_xtask"));
        command.args(["merge", "9"]).envs(settings.clone());
        if let Some(on) = killed_on {
            command.env("KILL_ON", on).env("KILL_WHEN", "before");
        }
        repo.output(&mut command)
    };
    let tags = || in_guest(&repo, &["tag", "--list"]);
    let guest_main = || in_guest(&repo, &["rev-parse", "refs/heads/main"]);

    // It stops while it waits for the layer's build.
    let output = merge(Some("actions/runs"));
    assert_eq!(output.status.code(), None, "{}", stderr(&output));
    let built = repo.head();
    let (tagged, building) = (tags(), guest_main());
    assert_eq!(tagged.matches("13-ap.5").count(), 2, "{tagged}");

    // The next merge waits for that build, and pins its layer. It stops
    // after that.
    let output = merge(Some("Proving: lint"));
    assert_eq!(output.status.code(), None, "{}", stderr(&output));
    assert_eq!((tags(), guest_main()), (tagged.clone(), building.clone()));
    let pinned = repo.head();
    assert_eq!(repo.origin(&["rev-parse", &format!("{pinned}~1")]), built);
    let pin_file = repo.origin(&["show", &format!("{pinned}:guest/os/pin.toml")]);
    assert_eq!(pin_file, both("13-ap.5", LAYER_DIGEST, "bb00cc").trim_end());

    // The last merge finds the layer pinned.
    let output = merge(None);
    assert_merged(&repo, &output);
    let calls = repo.calls();
    assert!(!calls.contains("ls-remote --tags"), "{calls}");
    assert_eq!((tags(), guest_main()), (tagged, building));
    let merged = fs::read_to_string(repo.bin.join("merged")).unwrap();
    let below = repo.origin(&["rev-parse", &format!("{}~1", merged.trim())]);
    assert_eq!(below, pinned);
}

/// The checks before the slot read the tree that merging the branch makes,
/// even when its pin conflicts, so a PR that would fail them publishes no
/// layer.
#[test]
fn a_pin_that_conflicts_still_fails_early_and_publishes_nothing() {
    let (repo, settings) = racing("layer-early");
    repo.set_pr(&Pr {
        body: "Closes #7.\n\nHill: none\n",
        ..Pr::default()
    });
    let before = repo.head();
    let output = repo.output(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .args(["merge", "9"])
            .envs(settings),
    );
    assert_refused(&repo, &output, "Hill: none");
    assert_eq!(last_post(&repo), "failure Failed: hill-line");
    assert_eq!(repo.head(), before);
    assert!(!repo.calls().contains("ls-remote"), "{}", repo.calls());
    let tags = in_guest(&repo, &["tag", "--list"]);
    assert!(!tags.contains("13-ap.5"), "{tags}");
}

/// A merge waits for the slot behind another, and its PR changes the
/// compositor, whose layer `main` replaced meanwhile. So the top of their batch
/// pins a layer that needs a new build, and the batch splits before its proof.
/// The merge in the slot proves its own PR alone, and publishes nothing. The
/// other's own run then publishes the layer, from its PR rebased onto the
/// first one's squash, and proves that PR alone. The pin has the layer for one
/// architecture, so the run publishes no other. The guest's repository already
/// has the PR's scripts, so the run changes only `os/source.txt` there.
#[cfg(target_os = "linux")]
#[test]
fn a_batch_whose_layer_needs_a_new_build_splits_and_the_prs_own_run_publishes_it() {
    let repo = pinned("layer-batch", pin, &[(JOURNEY_READS, "x\n")]);
    let ours = pin("13-ap.2", "a2", "aa00cc");
    let changed = script("cc");
    repo.other_pr_with(
        10,
        "8-y",
        &Pr {
            closes: &[10],
            ..Pr::default()
        },
        &[
            ("guest/os/compositor.sh", &changed),
            ("guest/os/pin.toml", &ours),
        ],
    );
    repo.set_issue_of(10, &["auto:merge"], None);
    let same = [
        ("build.sh", "b1"),
        ("debian.sh", "d1"),
        ("rust.sh", "e1"),
        ("compositor.sh", "cc"),
    ];
    let settings = replace_the_layer(&repo, pin, &same);
    let before = repo.origin(&["rev-parse", "refs/heads/main"]);
    let xtask = || {
        let mut command = standing_in(&repo);
        command.envs(settings.clone());
        command
    };
    let (first, then) = during_with(&repo, &xtask, &["merge", "9"], &[&["merge", "10"]], || {});
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    let split = "merge: PR 9's batch splits, because the compositor's layer needs a new build";
    assert!(stderr(&first).contains(split), "{}", stderr(&first));
    assert_eq!(then[0].status.code(), Some(0), "{}", stderr(&then[0]));

    // Each PR's own proof, and none of the batch.
    assert_eq!(proofs(&repo), 2, "{}", repo.calls());
    assert_eq!(squashed(&repo, &before), ["Squash PR 9", "Squash PR 10"]);
    for (branch, issue) in [(BRANCH, 7), ("8-y", 10)] {
        let record = record_on(&repo, branch, issue);
        assert!(!record.contains("batch ="), "{record}");
    }

    // One layer was published, from a commit on top of PR 9's squash, so PR
    // 10's own run published it, and pinned it above that commit.
    let tags = in_guest(&repo, &["tag", "--list", "--sort=version:refname"]);
    let published: Vec<&str> = tags.lines().skip(4).collect();
    assert_eq!(published, ["os-compositor-13-ap.5"], "{tags}");
    let source = in_guest(&repo, &["show", "os-compositor-13-ap.5:os/source.txt"]);
    let (_, built) = source.split_once("commit = ").unwrap();
    let commit = [
        "diff",
        "--name-only",
        "refs/heads/main~1",
        "refs/heads/main",
    ];
    assert_eq!(in_guest(&repo, &commit), "os/source.txt");
    let below = repo.origin(&["rev-parse", &format!("{built}~1")]);
    assert_eq!(below, repo.origin(&["rev-parse", "refs/heads/main~1"]));
    let head = repo.head_of("8-y");
    assert_eq!(repo.origin(&["rev-parse", &format!("{head}~2")]), built);
    let pinned = repo.origin(&["show", &format!("{head}:guest/os/pin.toml")]);
    assert_eq!(pinned, pin("13-ap.5", LAYER_DIGEST, "bb00cc").trim_end());
}
