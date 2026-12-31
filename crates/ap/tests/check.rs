//! `ap check`, from SPEC.md's `ap check` section: format, lint, and contract
//! checks in one pass, without building or writing. Each test runs the real
//! `ap` with a home of its own, a `PATH` that holds nothing, and no VM.

mod common;
#[path = "../../git/tests/plant/mod.rs"]
#[allow(dead_code, reason = "the tests here plant only packs")]
mod plant;

use std::fs;
use std::io::{self, Write};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Stdio;
use std::str::FromStr;

use common::linted::{
    HIDDEN, MAX_FILE, Scratch, cached, lines, numbered, padded, paragraph, printed, skill_md,
    snapshot, unreadable_by_link, unreadable_in_hidden,
};
use common::{mkfifo, open_once_read, repo, stderr};

// spec(ap check): `ap check [--strict] [dir]` checks the agent in `dir` in one pass, without building it, and changes nothing.
// spec(ap check): **Format.** What `ap fmt --check` finds, printed as `ap fmt --check` prints it.
// spec(ap check): **Lint.** What `ap lint` finds.
// spec(ap check): `ap check` runs every part, whatever an earlier part found, unless the Agentfile is missing or past the size that `ap lint` reads, or `ap fmt` can't read it.
// spec(ap check): Except as this section says, `ap check` does as [ap lint](#ap-lint) does: what it reads and can't read, how it prints and orders what a part finds, when it exits 1, and what `dir`, `--strict`, and a missing or unreadable Agentfile do.
// spec(ap check): The format part's finding is an error.
#[test]
fn check_runs_format_lint_and_contract_in_order_and_sorts_within_each_part() {
    let scratch = Scratch::new("order");
    let twenty = paragraph("word", 20);
    // Line 1 is unformatted; line 2 has two contract warnings on one line;
    // line 3 has two lint warnings; line 4 has another contract warning.
    // Lint findings (line 3) must come before contract findings (lines 2, 4),
    // and line 2's two warnings must come in message order.
    scratch.write(&[
        (
            "Agentfile",
            "agent codex\nMCP ./servers\nSYSTEM ./system.md\nADD ./added /opt/added\n",
        ),
        (
            "servers/.mcp.json",
            "{\"mcpServers\": {\
                \"zeta\": {\"type\": \"sse\", \"url\": \"https://z.example.com/sse\"},\
                \"alpha\": {\"type\": \"sse\", \"url\": \"https://a.example.com/sse\"}\
             }}\n",
        ),
        (
            "system.md",
            &format!("{twenty}\n\n{}\n{twenty}\n", numbered("Line", 200)),
        ),
        ("added/data.txt", "data\n"),
    ]);
    mkfifo(&scratch.agent().join("added/pipe"));

    let fmt = scratch.ap_in(&scratch.root, &["fmt", "--check", "agent"]);
    let lint = scratch.ap_in(&scratch.root, &["lint", "agent"]);
    assert_eq!(fmt.status.code(), Some(1), "{fmt:?}");
    assert_eq!(lint.status.code(), Some(0), "{lint:?}");
    assert_eq!(lines(&lint).len(), 2, "{lint:?}");

    // Compare contract lines with what `ap build` prints before approval.
    let build = scratch.ap_in(&scratch.root, &["build", "agent"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    let built: Vec<String> = lines(&build)
        .into_iter()
        .filter(|line| line.starts_with("agent/Agentfile:"))
        .collect();
    assert_eq!(built.len(), 3, "{built:?}");
    let mut contract = built.clone();
    contract.sort();
    assert!(contract[0].contains("`alpha`"), "{contract:?}");
    assert!(contract[1].contains("`zeta`"), "{contract:?}");
    assert!(
        contract[2].starts_with("agent/Agentfile:4: warning: skipped "),
        "{contract:?}"
    );

    let first = scratch.ap_in(&scratch.root, &["check", "agent"]);
    let got = printed(&first, 1);
    let mut expected = lines(&fmt);
    expected.extend(lines(&lint));
    expected.extend(contract);
    assert_eq!(got, expected);

    // Deterministic output across runs.
    let second = scratch.ap_in(&scratch.root, &["check", "agent"]);
    assert_eq!(first.stderr, second.stderr);
}

// spec(ap check): Except as this section says, `ap check` does as [ap lint](#ap-lint) does: what it reads and can't read, how it prints and orders what a part finds, when it exits 1, and what `dir`, `--strict`, and a missing or unreadable Agentfile do.
#[test]
fn check_defaults_to_the_current_directory_and_prints_nothing_when_clean() {
    let scratch = Scratch::new("current");
    scratch.write(&[("Agentfile", "AGENT claude\nSYSTEM Be brief.\n")]);
    assert_eq!(printed(&scratch.ap(&["check"]), 0), Vec::<String>::new());
    assert_eq!(
        printed(&scratch.ap(&["check", "--strict"]), 0),
        Vec::<String>::new()
    );

    scratch.write(&[
        ("Agentfile", "AGENT claude\nSYSTEM ./system.md\n"),
        ("system.md", &numbered("Line", 201)),
    ]);
    assert_eq!(
        printed(&scratch.ap(&["check"]), 0),
        ["Agentfile:2: warning: system-size: SYSTEM has 201 lines, over 200"]
    );
}

// spec(ap check): **Contract.** Each error and warning that `ap build` gives for the Agentfile, its lockfile, and the files its lines name, in the same words, found without building, for what `ap check` can read.
#[test]
fn contract_part_matches_ap_build_errors_warnings_and_lockfile_errors() {
    let scratch = Scratch::new("contract");

    // 1. Contract warnings: `ap check` prints the exact warning lines `ap build`
    // prints before approval, escapes control characters and bidi overrides,
    // and exits 0 (or 1 with `--strict`).
    scratch.write(&[
        ("Agentfile", "AGENT codex\nMCP ./servers\n"),
        (
            "servers/.mcp.json",
            "{\"mcpServers\": {\"legacy\\u202e\": {\"type\": \"sse\", \"url\": \"https://mcp.example.com/sse\"}}}\n",
        ),
    ]);
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    let built: Vec<String> = lines(&build)
        .into_iter()
        .filter(|line| line.starts_with("Agentfile:"))
        .collect();
    assert_eq!(built.len(), 1, "{built:?}");
    assert!(built[0].starts_with("Agentfile:2: warning: "), "{built:?}");
    assert!(!built[0].contains('\u{202e}'), "{built:?}");
    assert_eq!(printed(&scratch.ap(&["check"]), 0), built);
    assert_eq!(printed(&scratch.ap(&["check", "--strict"]), 1), built);

    // 2. Contract errors: duplicate skill name, local `REPO`, and broken MCP manifest.
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\nSKILL ./one\nSKILL ./two\nMCP ./bad-mcp\nREPO ./code\n",
        ),
        ("one/review/SKILL.md", &skill_md("review", "Review.\n")),
        ("two/review/SKILL.md", &skill_md("review", "Review.\n")),
        ("bad-mcp/.mcp.json", "{not json\n"),
        ("code/README.md", "code\n"),
    ]);
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    let built = lines(&build);
    assert_eq!(built.len(), 3, "{built:?}");
    assert_eq!(printed(&scratch.ap(&["check"]), 1), built);

    // `SYSTEM` files that are over the build's limit only in all.
    let agentfile = format!("AGENT codex\n{}", "SYSTEM ./part.md\n".repeat(5));
    scratch.write(&[
        ("Agentfile", &*agentfile),
        ("part.md", &padded("Go.\n".to_string(), MAX_FILE)),
    ]);
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    let built = lines(&build);
    assert_eq!(built.len(), 1, "{built:?}");
    assert!(
        built[0].starts_with("Agentfile:6: with ./part.md, "),
        "{built:?}"
    );
    let checked = printed(&scratch.ap(&["check"]), 1);
    assert_eq!(checked.last(), built.last(), "{checked:?}");

    // 3. Corrupt lockfile: exact same error as `ap build`.
    scratch.write(&[
        ("Agentfile", "AGENT claude\n"),
        ("Agentfile.lock", "NOT_A_LINE\n"),
    ]);
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    assert_eq!(printed(&scratch.ap(&["check"]), 1), lines(&build));
}

// spec(ap check): None is about the store, a download, an approval, or a secret's value, which `ap build` reads for a `SEAL`.
#[test]
fn check_gives_no_finding_about_store_download_approval_or_secrets() {
    let scratch = Scratch::new("none-of-build-only");
    // A directory whose name isn't a valid agent name fails `ap build` on the
    // store's naming rule, while `ap check` ignores the store.
    let bad_dir = scratch.root.join("Bad_Agent_Name");
    fs::create_dir_all(bad_dir.join("shared")).unwrap();
    fs::write(bad_dir.join("shared/f.txt"), "hi\n").unwrap();
    fs::write(
        bad_dir.join("Agentfile"),
        "AGENT claude\n\
         OS minimal\n\
         AUTH key\n\
         ENV REGION $REGION\n\
         SECRET TOKEN visible\n\
         SECRET MISSING visible\n\
         SHARE ./shared rw\n\
         NETWORK +\n\
         POLICY +\n",
    )
    .unwrap();

    // `ap build` fails on the bad directory name first; with `-t ok` it fails
    // on approval (no terminal) before any download or secret read.
    let bad_name = scratch.ap_in(&bad_dir, &["build"]);
    assert_eq!(bad_name.status.code(), Some(1), "{bad_name:?}");
    assert!(stderr(&bad_name).contains("Bad_Agent_Name"), "{bad_name:?}");

    let needs_approval = scratch.ap_in(&bad_dir, &["build", "-t", "ok"]);
    assert_eq!(needs_approval.status.code(), Some(1), "{needs_approval:?}");
    assert!(
        stderr(&needs_approval).contains("approve"),
        "{needs_approval:?}"
    );

    // `ap check` reports nothing about store name, downloads, approvals, or
    // missing/present secrets.
    assert_eq!(
        printed(&scratch.ap_in(&bad_dir, &["check"]), 0),
        Vec::<String>::new()
    );
    assert_eq!(
        printed(&scratch.ap_in(&bad_dir, &["check", "--strict"]), 0),
        Vec::<String>::new()
    );
}

// spec(ap check): It prints each finding once, in the first part that finds it.
// spec(ap check): Except as this section says, `ap check` does as [ap lint](#ap-lint) does: what it reads and can't read, how it prints and orders what a part finds, when it exits 1, and what `dir`, `--strict`, and a missing or unreadable Agentfile do.
#[test]
fn each_finding_and_not_checked_warning_is_printed_once_in_its_first_part() {
    let scratch = Scratch::new("dedup");
    let outside = scratch.root.join("outside.md");
    fs::write(&outside, "Outside text.\n").unwrap();
    let o = outside.display();
    // - Line 2: outside file used by both `SYSTEM` (lint + contract) and `ADD` (contract)
    // - Line 3: broken `SKILL.md` found by both lint and contract
    // - Line 4 & 5: same unpinned remote source, needed by both lint and contract
    // - Line 6: `ADD` of the same outside file
    // - Line 7: contract-only error (`REPO ./code`)
    scratch.write(&[
        (
            "Agentfile",
            &format!(
                "agent codex:0.171.0\n\
                 SYSTEM {o}\n\
                 SKILL ./broken\n\
                 SKILL skillful/skills/alpha@main\n\
                 SKILL skillful/skills/beta@main\n\
                 ADD {o} /opt/outside.md\n\
                 REPO ./code\n"
            ),
        ),
        ("broken/SKILL.md", "# No front matter\n"),
        ("code/README.md", "code\n"),
    ]);

    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    let built = lines(&build);
    let broken_line = built
        .iter()
        .find(|line| line.starts_with("Agentfile:3: "))
        .unwrap()
        .clone();
    let repo_line = built
        .iter()
        .find(|line| line.starts_with("Agentfile:7: "))
        .unwrap()
        .clone();

    assert_eq!(
        printed(&scratch.ap(&["check"]), 1),
        [
            "ap: Agentfile isn't formatted".to_string(),
            format!(
                "Agentfile:2: warning: not checked: {o} is outside the build context, and the \
                 Agentfile's approval doesn't cover it. Run `ap build` to approve it"
            ),
            broken_line,
            "Agentfile:4: warning: not checked: Agentfile.lock doesn't pin \
             https://github.com/skillful/skills@main. Run `ap build` to fetch it"
                .to_string(),
            repo_line,
        ]
    );
}

// spec(ap check): Except as this section says, `ap check` does as [ap lint](#ap-lint) does: what it reads and can't read, how it prints and orders what a part finds, when it exits 1, and what `dir`, `--strict`, and a missing or unreadable Agentfile do.
// spec(ap check): `ap check` runs every part, whatever an earlier part found, unless the Agentfile is missing or past the size that `ap lint` reads, or `ap fmt` can't read it.
#[test]
fn missing_or_broken_agentfile_gets_what_fmt_prints_and_runs_nothing_else() {
    let scratch = Scratch::new("broken");
    // Missing Agentfile in current directory.
    let fmt = scratch.ap(&["fmt", "--check"]);
    assert_eq!(fmt.status.code(), Some(1), "{fmt:?}");
    assert_eq!(printed(&scratch.ap(&["check"]), 1), lines(&fmt));

    // Missing Agentfile in a named directory.
    let fmt_dir = scratch.ap_in(&scratch.root, &["fmt", "--check", "agent"]);
    assert_eq!(fmt_dir.status.code(), Some(1), "{fmt_dir:?}");
    assert_eq!(
        printed(&scratch.ap_in(&scratch.root, &["check", "agent"]), 1),
        lines(&fmt_dir)
    );

    // Non-directory path.
    let file = scratch.root.join("not-a-dir");
    fs::write(&file, "x").unwrap();
    let fmt_file = scratch.ap_in(&scratch.root, &["fmt", "--check", "not-a-dir"]);
    assert_eq!(fmt_file.status.code(), Some(1), "{fmt_file:?}");
    assert_eq!(
        printed(&scratch.ap_in(&scratch.root, &["check", "not-a-dir"]), 1),
        lines(&fmt_file)
    );

    // Agentfile with parse errors, plus a lint warning and a contract error
    // that must not run.
    scratch.write(&[
        (
            "Agentfile",
            "agent claude\nSYSTEM ./system.md\nBOGUS x\nREPO ./code\nMODEL a\nMODEL b\n",
        ),
        ("system.md", &numbered("Line", 201)),
        ("code/README.md", "code\n"),
    ]);
    let fmt = scratch.ap(&["fmt", "--check"]);
    assert_eq!(fmt.status.code(), Some(1), "{fmt:?}");
    let check = scratch.ap(&["check"]);
    assert_eq!(printed(&check, 1), lines(&fmt));
    assert!(!stderr(&check).contains("isn't formatted"), "{check:?}");
    assert!(!stderr(&check).contains("system-size"), "{check:?}");
    assert!(!stderr(&check).contains("REPO"), "{check:?}");

    // An error that only the harness's adapter finds.
    scratch.write(&[("Agentfile", "agent claude\nENV HOME /tmp\n")]);
    let fmt = scratch.ap(&["fmt", "--check"]);
    assert!(stderr(&fmt).starts_with("Agentfile:2: "), "{fmt:?}");
    assert_eq!(printed(&scratch.ap(&["check"]), 1), lines(&fmt));
}

// spec(ap check): Except as this section says, `ap check` does as [ap lint](#ap-lint) does: what it reads and can't read, how it prints and orders what a part finds, when it exits 1, and what `dir`, `--strict`, and a missing or unreadable Agentfile do.
#[test]
fn exit_status_and_strict_mode() {
    let scratch = Scratch::new("strict");
    // Lint warning alone: 0 plain, 1 strict.
    scratch.write(&[
        ("Agentfile", "AGENT claude\nSYSTEM ./system.md\n"),
        ("system.md", &numbered("Line", 201)),
    ]);
    let plain = scratch.ap(&["check"]);
    let strict = scratch.ap(&["check", "--strict"]);
    assert_eq!(printed(&plain, 0).len(), 1);
    assert_eq!(printed(&strict, 1), printed(&plain, 0));

    // `not checked` warning alone: 0 plain, 1 strict.
    scratch.write(&[(
        "Agentfile",
        "AGENT claude\nSKILL skillful/skills/alpha@main\n",
    )]);
    let plain = scratch.ap(&["check"]);
    let strict = scratch.ap(&["check", "--strict"]);
    assert_eq!(printed(&plain, 0).len(), 1);
    assert_eq!(printed(&strict, 1), printed(&plain, 0));

    // Format error alone: 1 plain, 1 strict.
    scratch.write(&[("Agentfile", "agent claude\n")]);
    let plain = scratch.ap(&["check"]);
    let strict = scratch.ap(&["check", "--strict"]);
    assert_eq!(printed(&plain, 1), ["ap: Agentfile isn't formatted"]);
    assert_eq!(printed(&strict, 1), ["ap: Agentfile isn't formatted"]);

    // Contract error alone: 1 plain, 1 strict.
    scratch.write(&[("Agentfile", "AGENT claude\nADD ./missing /opt/missing\n")]);
    let plain = scratch.ap(&["check"]);
    let strict = scratch.ap(&["check", "--strict"]);
    assert_eq!(printed(&plain, 1).len(), 1);
    assert_eq!(printed(&strict, 1), printed(&plain, 1));

    // Lint error alone (deduplicated out of contract): 1 plain, 1 strict.
    scratch.write(&[
        ("Agentfile", "AGENT codex:0.171.0\nSKILL ./broken\n"),
        ("broken/SKILL.md", "# No front matter\n"),
    ]);
    let plain = scratch.ap(&["check"]);
    let strict = scratch.ap(&["check", "--strict"]);
    assert_eq!(printed(&plain, 1).len(), 1);
    assert_eq!(printed(&strict, 1), printed(&plain, 1));
}

// spec(ap check): Except as this section says, `ap check` does as [ap lint](#ap-lint) does: what it reads and can't read, how it prints and orders what a part finds, when it exits 1, and what `dir`, `--strict`, and a missing or unreadable Agentfile do.
#[test]
fn check_reads_remote_sources_and_linked_agentfiles_as_lint_does() {
    let scratch = Scratch::new("reads-like-lint");
    let long = skill_md("report", &numbered("R", 497));
    let short = skill_md("report", "Report it.\n");
    let url = "https://github.com/skillful/skills";
    let commits = cached(
        &scratch,
        url,
        &[
            &[("report/SKILL.md", &long)],
            &[("report/SKILL.md", &short)],
        ],
        false,
    );
    let priv_url = "https://github.com/skillful/private";
    let priv_commits = cached(&scratch, priv_url, &[&[("report/SKILL.md", &long)]], true);
    scratch.write(&[
        (
            "real/Agentfile",
            "agent claude\n\
             SKILL skillful/skills/report@main\n\
             SKILL skillful/private/report@main\n",
        ),
        (
            "real/Agentfile.lock",
            &format!(
                "SOURCE {url} main refs/heads/main {}\n\
                 SOURCE {priv_url} main refs/heads/main {} credentials\n",
                commits[0], priv_commits[0]
            ),
        ),
    ]);
    symlink("real/Agentfile", scratch.agent().join("Agentfile")).unwrap();

    let output = scratch.ap_in(&scratch.root, &["check", "agent"]);
    assert_eq!(
        printed(&output, 1),
        [
            "ap: agent/Agentfile isn't formatted".to_string(),
            "agent/Agentfile:2: warning: skill-size: skill report has 501 lines, over 500"
                .to_string(),
            format!(
                "agent/Agentfile:3: warning: not checked: {priv_url} needs your git credentials, \
                 and the Agentfile's approval doesn't cover them. Run `ap build` to approve them"
            ),
        ]
    );
}

// spec(ap check): It also checks each `ADD` and `SHARE` path as `ap build` does.
// spec(ap check): One outside the build context that the stored approval doesn't cover gets a `not checked` warning in place of what `ap build` says about it.
#[test]
fn add_and_share_paths_are_checked_inside_context_and_when_approved() {
    let scratch = Scratch::new("add-share");

    // 1. Inside the build context: missing `ADD`, missing `SHARE`, and a
    // `PERMISSIONS` rule under a file share match `ap build`.
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\n\
             ADD ./missing-add /opt/add\n\
             SHARE ./missing-share /srv/missing\n\
             SHARE ./plain.txt /srv/plain.txt\n\
             PERMISSIONS -write:/srv/plain.txt/child\n",
        ),
        ("plain.txt", "hello\n"),
    ]);
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    let built = lines(&build);
    assert_eq!(built.len(), 3, "{built:?}");
    assert_eq!(printed(&scratch.ap(&["check"]), 1), built);

    // 2. Outside the build context: an `ADD` directory with a special file
    // (a build warning) and a `SHARE` file with a bad `PERMISSIONS` rule (a
    // build error). Without approval, both get `not checked` in place of what
    // `ap build` says.
    let outside = scratch.root.join("outside");
    fs::create_dir_all(outside.join("added")).unwrap();
    fs::write(outside.join("added/data.txt"), "data\n").unwrap();
    mkfifo(&outside.join("added/pipe"));
    fs::write(outside.join("shared.txt"), "shared\n").unwrap();
    let o = outside.display();
    scratch.write(&[(
        "Agentfile",
        &format!(
            "AGENT claude\n\
             ADD {o}/added /opt/added\n\
             SHARE {o}/shared.txt /srv/shared.txt\n\
             PERMISSIONS -write:/srv/shared.txt/child\n"
        ),
    )]);
    assert_eq!(
        printed(&scratch.ap(&["check"]), 0),
        [
            format!(
                "Agentfile:2: warning: not checked: {o}/added is outside the build context, and \
                 the Agentfile's approval doesn't cover it. Run `ap build` to approve it"
            ),
            format!(
                "Agentfile:3: warning: not checked: {o}/shared.txt is outside the build context, \
                 and the Agentfile's approval doesn't cover it. Run `ap build` to approve it"
            ),
        ]
    );

    // Once approved, `ap check` checks both paths and reports what `ap build`
    // reports. Keep `NETWORK -` in the approval so a later `ap build` with
    // `NETWORK +` stops at approval after printing its warnings, without
    // downloading anything.
    let grants = format!("PATH {o}/added\nPATH {o}/shared.txt\nNETWORK -\nPOLICY -\n");
    let grants = agentfile::Grants::from_str(&grants).unwrap();
    scratch
        .approvals()
        .put(&scratch.agent().join("Agentfile"), &grants)
        .unwrap();
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    assert_eq!(printed(&scratch.ap(&["check"]), 1), lines(&build));

    // Without the `PERMISSIONS` error, the approved outside `ADD` warning shows
    // up with the same line as `ap build`.
    scratch.write(&[(
        "Agentfile",
        &format!("AGENT claude\nADD {o}/added /opt/added\nNETWORK +\n"),
    )]);
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    let built: Vec<String> = lines(&build)
        .into_iter()
        .filter(|line| line.starts_with("Agentfile:"))
        .collect();
    assert_eq!(
        built,
        [format!(
            "Agentfile:2: warning: skipped {o}/added/pipe, which is a special file"
        )]
    );
    assert_eq!(printed(&scratch.ap(&["check"]), 0), built);
}

// spec(ap check): `ap check [--strict] [dir]` checks the agent in `dir` in one pass, without building it, and changes nothing.
#[test]
fn every_part_uses_one_reading_of_the_approval() {
    let scratch = Scratch::new("one-reading");
    let outside = scratch.root.join("system.md");
    fs::write(&outside, numbered("Line", 201)).unwrap();
    let agentfile = format!("AGENT claude\nSYSTEM {}\n", outside.display());
    // The Agentfile's path names its approval, so each run has a path of its
    // own. No file was ever where its FIFO goes, as `open_once_read` asks.
    let agent = scratch.root.join(format!("agent-{}", std::process::id()));
    fs::create_dir(&agent).unwrap();
    let path = agent.join("Agentfile");
    fs::write(&path, agentfile).unwrap();

    // The stored approval covers the file, and is read through a FIFO.
    let grants = |text: &str| agentfile::Grants::from_str(text).unwrap();
    let covers = grants(&format!(
        "PATH {}\nNETWORK -\nPOLICY -\n",
        outside.display()
    ));
    let elsewhere = scratch.root.join("elsewhere");
    store::Approvals::new(&elsewhere)
        .put(&path, &covers)
        .unwrap();
    let name = store::sha256(path.as_os_str().as_encoded_bytes());
    let approval = fs::read(elsewhere.join("approvals").join(&name)).unwrap();
    let approvals = scratch.home().join(".local/share/ap/approvals");
    fs::create_dir_all(&approvals).unwrap();
    let stored = approvals.join(name);
    mkfifo(&stored);

    let mut check = scratch
        .command(&agent, &["check"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let fifo = open_once_read("reading the approval", &stored, || {
        check.try_wait().unwrap().is_some()
    });
    // `ap check` reads the approval to its end only once the FIFO closes, and
    // an approval that covers nothing is in its place by then.
    if let Some(mut fifo) = fifo {
        fifo.write_all(&approval).unwrap();
        let nothing = grants("NETWORK -\nPOLICY -\n");
        scratch.approvals().put(&path, &nothing).unwrap();
    }

    assert_eq!(
        printed(&check.wait_with_output().unwrap(), 0),
        ["Agentfile:2: warning: system-size: SYSTEM has 201 lines, over 200"]
    );
    // The next `ap check` reads the approval that took its place.
    assert_eq!(
        printed(&scratch.ap_in(&agent, &["check"]), 0),
        [format!(
            "Agentfile:2: warning: not checked: {} is outside the build context, and the \
             Agentfile's approval doesn't cover it. Run `ap build` to approve it",
            outside.display()
        )]
    );
}

// spec(ap check): A file past the size that `ap lint` reads gets what `ap lint` gives it, and no contract finding, except `ap build`'s warning of a skill that the harness never loads because its `SKILL.md` is too long.
// spec(ap check): `ap check` runs every part, whatever an earlier part found, unless the Agentfile is missing or past the size that `ap lint` reads, or `ap fmt` can't read it.
#[test]
fn files_past_the_size_get_lint_findings_and_no_contract_finding() {
    let scratch = Scratch::new("past");

    // 1. An oversized Agentfile, in which each part would find something, gets
    // what `ap lint` gives it, and no part runs.
    scratch.write(&[
        (
            "Agentfile",
            &padded(
                "agent claude\nSYSTEM ./system.md\nREPO ./code\n".to_string(),
                MAX_FILE + 1,
            ),
        ),
        ("system.md", &numbered("Line", 201)),
        ("code/README.md", "code\n"),
    ]);
    let lint = scratch.ap(&["lint"]);
    let check = scratch.ap(&["check"]);
    assert_eq!(printed(&check, 0), printed(&lint, 0));
    assert_eq!(
        printed(&check, 0),
        [
            "Agentfile:1: warning: not checked: Agentfile is over 1 MiB, the most that `ap lint` reads"
        ]
    );
    assert_eq!(
        printed(&scratch.ap(&["check", "--strict"]), 1),
        printed(&lint, 0)
    );

    // 2. Oversized `Agentfile.lock`, `SYSTEM`, `SKILL.md`, `.mcp.json`, and
    // `plugin.json` files that would otherwise emit contract findings get only
    // what `ap lint` gives them, and no contract finding.
    let scratch = Scratch::new("past-files");
    let twenty = paragraph("word", 20);
    let repeated = format!("{twenty}\n\n{twenty}\n\n");
    let big = padded(repeated.clone(), MAX_FILE + 1);
    let big_skill = padded(skill_md("big", &repeated), MAX_FILE + 1);
    let big_bad_mcp = padded("{not json\n".to_string(), MAX_FILE + 1);
    let big_bad_plugin = padded("{not json\n".to_string(), MAX_FILE + 1);
    let big_bad_lock = padded("NOT_A_LINE\n".to_string(), MAX_FILE + 1);
    scratch.write(&[
        (
            "Agentfile",
            "AGENT codex\n\
             SYSTEM ./big.md\n\
             SKILL ./skills\n\
             MCP ./bad-mcp\n\
             PLUGIN ./bad-plugin\n",
        ),
        ("Agentfile.lock", &big_bad_lock),
        ("big.md", &big),
        ("skills/big/SKILL.md", &big_skill),
        ("bad-mcp/.mcp.json", &big_bad_mcp),
        ("bad-plugin/.claude-plugin/plugin.json", &big_bad_plugin),
    ]);
    let lint = scratch.ap(&["lint"]);
    let check = scratch.ap(&["check"]);
    let agent = scratch.agent();
    assert_eq!(printed(&check, 0), printed(&lint, 0));
    assert_eq!(
        printed(&check, 0),
        [
            "Agentfile:1: warning: not checked: Agentfile.lock is over 1 MiB, the most that `ap lint` reads, so nothing it pins was read".to_string(),
            "Agentfile:2: warning: system-size: ./big.md is over 1 MiB, the most that `ap lint` reads".to_string(),
            "Agentfile:3: warning: skill-size: the SKILL.md of skill big is over 1 MiB, the most that `ap lint` reads".to_string(),
            format!(
                "Agentfile:4: warning: not checked: {} is over 1 MiB, the most that `ap lint` reads",
                agent.join("bad-mcp/.mcp.json").display()
            ),
            format!(
                "Agentfile:5: warning: not checked: {} is over 1 MiB, the most that `ap lint` reads",
                agent.join("bad-plugin/.claude-plugin/plugin.json").display()
            ),
        ]
    );

    // 3. Under Codex, an oversized `.mcp.json` with an SSE server gets only
    // `not checked`, and no Codex SSE contract warning.
    let scratch = Scratch::new("past-codex");
    let big_sse = padded(
        "{\"mcpServers\": {\"legacy\": {\"type\": \"sse\", \"url\": \"https://mcp.example.com/sse\"}}}\n"
            .to_string(),
        MAX_FILE + 1,
    );
    scratch.write(&[
        ("Agentfile", "AGENT codex\nMCP ./servers\n"),
        ("servers/.mcp.json", &big_sse),
    ]);
    let lint = scratch.ap(&["lint"]);
    let check = scratch.ap(&["check"]);
    assert_eq!(printed(&check, 0), printed(&lint, 0));
    assert_eq!(
        printed(&check, 0),
        [format!(
            "Agentfile:2: warning: not checked: {} is over 1 MiB, the most that `ap lint` reads",
            scratch.agent().join("servers/.mcp.json").display()
        )]
    );

    // 4. Oversized `SKILL.md` files that would trigger contract findings
    // (`name: synced` under Claude Code, and duplicate skill names across
    // `SKILL` lines) get only what `ap lint` gives them, and no contract
    // finding, while `ap build` still reports those contract findings.
    let scratch = Scratch::new("past-skills");
    let big_dup = padded(skill_md("dup", "Oversized duplicate.\n"), MAX_FILE + 1);
    let big_synced = padded(skill_md("synced", "Oversized synced.\n"), MAX_FILE + 1);
    scratch.write(&[
        ("Agentfile", "AGENT codex\nSKILL ./first\nSKILL ./second\n"),
        ("first/dup/SKILL.md", &big_dup),
        (
            "second/dup/SKILL.md",
            &skill_md("dup", "Small duplicate.\n"),
        ),
        ("synced/synced/SKILL.md", &big_synced),
    ]);
    let lint = scratch.ap(&["lint"]);
    let check = scratch.ap(&["check"]);
    assert_eq!(printed(&check, 0), printed(&lint, 0));
    assert_eq!(
        printed(&check, 0),
        [
            "Agentfile:2: warning: skill-size: the SKILL.md of skill dup is over 1 MiB, the most that `ap lint` reads"
        ]
    );
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    assert!(
        stderr(&build).contains("Agentfile:3: a skill named `dup` comes from line 2 too"),
        "{build:?}"
    );

    // Alone, the oversized `synced` skill gets nothing from `ap lint` or
    // `ap check`, while `ap build --strict` reports Claude Code's warning.
    scratch.write(&[("Agentfile", "AGENT claude\nSKILL ./synced\n")]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());
    assert_eq!(printed(&scratch.ap(&["check"]), 0), Vec::<String>::new());
    assert_eq!(
        printed(&scratch.ap(&["check", "--strict"]), 0),
        Vec::<String>::new()
    );
    let strict = scratch.ap(&["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(1), "{strict:?}");
    assert!(
        stderr(&strict).contains("Agentfile:2: Claude Code keeps the skill name `synced`"),
        "{strict:?}"
    );
}

/// Claude Code loads a `SKILL.md` of up to 1,000,000 bytes from `SKILL`, and of
/// up to 1 MiB from a plugin. Each longer one also allows a tool of a server
/// that no line registers, and `loose` breaks the Agent Skills specification,
/// and neither gets a warning of its own.
// spec(ap check): A file past the size that `ap lint` reads gets what `ap lint` gives it, and no contract finding, except `ap build`'s warning of a skill that the harness never loads because its `SKILL.md` is too long.
#[test]
fn a_skill_past_the_size_that_claude_code_never_loads_gets_the_build_s_warning() {
    let scratch = Scratch::new("never-loaded");
    let of = |name: &str, len: usize| {
        let tool = "allowed-tools: mcp__gone__list";
        let text = format!("---\nname: {name}\ndescription: d\n{tool}\n---\n");
        padded(text, len)
    };
    let fits = |len| padded(skill_md("fits", ""), len);
    let files = [
        ("skills/fits/SKILL.md", fits(1_000_000)),
        ("skills/long/SKILL.md", of("long", 1_000_001)),
        ("skills/longer/SKILL.md", of("longer", MAX_FILE + 1)),
        ("skills/loose/SKILL.md", of("Moved Here", MAX_FILE + 1)),
        (
            "tools/.claude-plugin/plugin.json",
            "{\"name\":\"tools\"}\n".to_string(),
        ),
        ("tools/skills/fits/SKILL.md", fits(MAX_FILE)),
        ("tools/skills/longer/SKILL.md", of("longer", MAX_FILE + 1)),
        (
            "tools/skills/loose/SKILL.md",
            of("Moved Here", MAX_FILE + 1),
        ),
    ];
    let files = files.each_ref().map(|(path, text)| (*path, text.as_str()));
    scratch.write(&files);
    let url = "https://github.com/skillful/long";
    let commit = &cached(&scratch, url, &[&files], false)[0];
    let lock = format!("LOCK 1\nSOURCE {url} main refs/heads/main {commit}\n");
    scratch.write(&[("Agentfile.lock", &lock)]);

    let here = format!("{}/", scratch.agent().display());
    let (skill, plugin) = (["long", "longer", "loose"], ["longer", "loose"]);
    for (line, at, names, most, of) in [
        ("SKILL ./skills", &*here, &skill[..], 1_000_000, ""),
        ("SKILL skillful/long/skills@main", "", &skill, 1_000_000, ""),
        (
            "PLUGIN ./tools",
            &here,
            &plugin,
            MAX_FILE,
            " of the plugin `tools`",
        ),
        (
            "PLUGIN skillful/long/tools@main",
            "",
            &plugin,
            MAX_FILE,
            " of the plugin `tools`",
        ),
    ] {
        scratch.write(&[("Agentfile", &format!("AGENT claude\n\n{line}\n"))]);
        let skills = match of {
            "" => "skills",
            _ => "tools/skills",
        };
        let mut warnings: Vec<String> = (names.iter())
            .map(|name| {
                format!(
                    "{at}{skills}/{name}/SKILL.md: it is over {most} bytes, so Claude Code never \
                     loads the skill `{name}`{of}"
                )
            })
            .collect();
        warnings.sort();
        let shown = |level: &str| -> Vec<String> {
            let shown = |warning| format!("Agentfile:3: {level}{warning}");
            warnings.iter().map(shown).collect()
        };
        let lint = printed(&scratch.ap(&["lint"]), 0);
        assert_eq!(lint, Vec::<String>::new(), "{line}");
        let check = printed(&scratch.ap(&["check"]), 0);
        assert_eq!(check, shown("warning: "), "{line}");
        printed(&scratch.ap(&["check", "--strict"]), 1);
        let mut build = printed(&scratch.ap(&["build", "--strict"]), 1);
        build.sort();
        assert_eq!(build, shown(""), "{line}");
    }
}

/// Claude Code names a skill by its `name`, and not by its folder, when it is
/// the plugin itself, or in a folder that `plugin.json` names. Two skills of
/// `both` differ only in their names, so the pack holds one as a delta.
// spec(ap check): **Contract.** Each error and warning that `ap build` gives for the Agentfile, its lockfile, and the files its lines name, in the same words, found without building, for what `ap check` can read.
// spec(ap check): A file past the size that `ap lint` reads gets what `ap lint` gives it, and no contract finding, except `ap build`'s warning of a skill that the harness never loads because its `SKILL.md` is too long.
#[test]
fn a_plugin_s_own_skill_past_the_size_has_the_name_that_the_build_gives_it() {
    let scratch = Scratch::new("own-name");
    let of = |name: &str| padded(skill_md(name, ""), MAX_FILE + 1);
    // Its front matter takes all of the 64 KiB that it may, with `name` last.
    let deploy = "---\ndescription: d\n#\nname: deploy\n---\n";
    let deploy = deploy.replace('#', &"#".repeat((64 << 10) - deploy.len() + 1));
    let deploy = padded(deploy, MAX_FILE + 1);
    let (first, second) = (of("first"), of("second"));
    // The 64 KiB end after the hyphens of a line that starts with them, or a
    // byte before that, and never close the front matter.
    let unclosed = |end: usize| {
        let start = "---\nname: unclosed\n#";
        let text = format!("{start}{}\n---x\n", "#".repeat(end - start.len() - 4));
        assert_eq!(&text[end - 3..=end], "---x");
        padded(text, MAX_FILE + 1)
    };
    let (cut, cutter) = (unclosed(64 << 10), unclosed((64 << 10) - 1));
    let files = [
        (
            "folder/.claude-plugin/plugin.json",
            "{\"name\":\"tools\"}\n",
        ),
        ("folder/SKILL.md", &*deploy),
        (
            "both/.claude-plugin/plugin.json",
            "{\"name\":\"tools\",\"skills\":[\"./cut\",\"./cutter\",\"./one\",\"./two\"]}\n",
        ),
        ("both/cut/SKILL.md", &cut),
        ("both/cutter/SKILL.md", &cutter),
        ("both/one/SKILL.md", &first),
        ("both/two/SKILL.md", &second),
    ];
    scratch.write(&files);
    let url = "https://github.com/skillful/own";
    let commit = &cached(&scratch, url, &[&files], false)[0];
    let lock = format!("LOCK 1\nSOURCE {url} main refs/heads/main {commit}\n");
    scratch.write(&[("Agentfile.lock", &lock)]);
    let bare = scratch.home().join(".cache/ap/git").join(commit);
    let deltas = |path: &str| {
        let object = format!("{commit}:{path}");
        let format = "--batch-check=%(deltabase)";
        let base = repo::run_with(&bare, &["cat-file", format], object.as_bytes());
        base != "0".repeat(40)
    };
    assert!(deltas("both/one/SKILL.md") || deltas("both/two/SKILL.md"));

    let here = format!("{}/", scratch.agent().display());
    for (folder, skills) in [
        ("folder", &[("SKILL.md", "deploy")][..]),
        (
            "both",
            &[
                ("cut/SKILL.md", "cut"),
                ("cutter/SKILL.md", "cutter"),
                ("one/SKILL.md", "first"),
                ("two/SKILL.md", "second"),
            ],
        ),
    ] {
        for (line, at) in [
            (format!("PLUGIN ./{folder}"), &*here),
            (format!("PLUGIN skillful/own/{folder}@main"), ""),
        ] {
            scratch.write(&[("Agentfile", &format!("AGENT claude\n\n{line}\n"))]);
            let shown = |level: &str| -> Vec<String> {
                let shown = |(path, name): &(&str, &str)| {
                    format!(
                        "Agentfile:3: {level}{at}{folder}/{path}: it is over {MAX_FILE} bytes, so \
                         Claude Code never loads the skill `{name}` of the plugin `tools`"
                    )
                };
                skills.iter().map(shown).collect()
            };
            let build = printed(&scratch.ap(&["build", "--strict"]), 1);
            assert_eq!(build, shown(""), "{line}");
            let check = printed(&scratch.ap(&["check"]), 0);
            assert_eq!(check, shown("warning: "), "{line}");
        }
    }
    // Codex takes no name but the folder's, which is an error of the build
    // alone, because the file is past the size.
    let line = "PLUGIN skillful/own/folder@main";
    scratch.write(&[("Agentfile", &format!("AGENT codex\n\n{line}\n"))]);
    let build = printed(&scratch.ap(&["build"]), 1);
    assert!(build[0].contains("`name` is `deploy`"), "{build:?}");
    let check = printed(&scratch.ap(&["check"]), 0);
    assert_eq!(check, printed(&scratch.ap(&["lint"]), 0));
    assert_eq!(check.len(), 1, "{check:?}");
    assert!(check[0].contains("skill-size: "), "{check:?}");
}

/// Each skill here breaks a rule about its front matter or its name, which
/// `ap build` reports, and its file is past the size.
// spec(ap lint): | A `SKILL.md` | One finding of `skill-size`, which says that the file is past the size, and no other rule reads that skill |
// spec(ap lint): A skill that the harness never loads because its `SKILL.md` is too long gets no finding, even past that size, because `ap build` reports it.
// spec(ap check): A file past the size that `ap lint` reads gets what `ap lint` gives it, and no contract finding, except `ap build`'s warning of a skill that the harness never loads because its `SKILL.md` is too long.
#[test]
fn a_broken_skill_past_the_size_gets_no_error_from_any_source() {
    let scratch = Scratch::new("broken-past");
    let of = |name: &str| padded(skill_md(name, ""), MAX_FILE + 1);
    let (moved, folder, long) = (of("Moved Here"), of("Bad_Folder"), of(&"n".repeat(300)));
    let outer = of("outer");
    let ignored = "---\nname: ignored\ndescription: d\nmodel: opus\n---\n";
    let ignored = padded(ignored.to_string(), MAX_FILE + 1);
    let manifest = "{\"name\":\"tools\"}\n";
    // Codex lists the skills inside a skill of a plugin that has hooks.
    let hooks =
        "{\"hooks\":{\"Stop\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"true\"}]}]}}\n";
    let files = [
        ("moved/moved/SKILL.md", &*moved),
        ("folder/Bad_Folder/SKILL.md", &folder),
        ("nested/outer/SKILL.md", &outer),
        ("nested/outer/inner/SKILL.md", &moved),
        ("tools/.claude-plugin/plugin.json", manifest),
        ("tools/skills/moved/SKILL.md", &moved),
        ("inside/.claude-plugin/plugin.json", manifest),
        ("inside/hooks/hooks.json", hooks),
        ("inside/skills/outer/SKILL.md", &outer),
        ("inside/skills/outer/inner/SKILL.md", &moved),
        ("own/.claude-plugin/plugin.json", manifest),
        ("own/SKILL.md", &long),
        ("ignored/.claude-plugin/plugin.json", manifest),
        ("ignored/skills/ignored/SKILL.md", &ignored),
    ];
    scratch.write(&files);
    let url = "https://github.com/skillful/broken";
    let commit = &cached(&scratch, url, &[&files], false)[0];
    let lock = format!("LOCK 1\nSOURCE {url} main refs/heads/main {commit}\n");
    scratch.write(&[("Agentfile.lock", &lock)]);

    let here = format!("{}/", scratch.agent().display());
    // The skills that `ap lint` says are past the size.
    let sizes = |skills: &[&str]| -> Vec<String> {
        let shown = |skill| {
            format!(
                "Agentfile:3: warning: skill-size: the SKILL.md of skill {skill} is over 1 MiB, \
                 the most that `ap lint` reads"
            )
        };
        skills.iter().map(shown).collect()
    };
    // The skills of a plugin that Claude Code never loads for their size.
    let never = |at: &str, source: &str, skills: &[(&str, &str)]| -> Vec<String> {
        let shown = |(path, skill): &(&str, &str)| {
            format!(
                "Agentfile:3: warning: {at}{source}/{path}: it is over {MAX_FILE} bytes, so \
                 Claude Code never loads the skill `{skill}` of the plugin `tools`"
            )
        };
        skills.iter().map(shown).collect()
    };
    let named = "but a name is 1 to 64 of the letters a to z";
    for (agent, line, source, large, unloaded, build) in [
        ("codex", "SKILL", "moved", &["moved"][..], &[][..], named),
        ("codex", "SKILL", "folder", &["Bad_Folder"], &[], named),
        ("codex", "SKILL", "nested", &["inner", "outer"], &[], named),
        ("codex", "PLUGIN", "tools", &["tools:moved"], &[], named),
        (
            "codex",
            "PLUGIN",
            "inside",
            &["tools:inner", "tools:outer"],
            &[],
            named,
        ),
        (
            "opencode",
            "PLUGIN",
            "ignored",
            &["ignored"],
            &[],
            "ignores `model`",
        ),
        (
            "claude",
            "PLUGIN",
            "own",
            &[],
            &[("SKILL.md", "own")],
            named,
        ),
    ] {
        for (from, at) in [
            (format!("./{source}"), &*here),
            (format!("skillful/broken/{source}@main"), ""),
        ] {
            let text = format!("AGENT {agent}\n\n{line} {from}\n");
            scratch.write(&[("Agentfile", &text)]);
            let large = sizes(large);
            assert_eq!(printed(&scratch.ap(&["lint"]), 0), large, "{text}");
            let expected = [large, never(at, source, unloaded)].concat();
            assert_eq!(printed(&scratch.ap(&["check"]), 0), expected, "{text}");
            let built = printed(&scratch.ap(&["build", "--strict"]), 1);
            let has = |one: &String| one.contains(build);
            assert!(built.iter().any(has), "{text}{built:?}");
        }
    }
}

/// Two components of each source here have one name, which `ap build` reports,
/// and one or both are a skill whose file is past the size.
// spec(ap lint): | A `SKILL.md` | One finding of `skill-size`, which says that the file is past the size, and no other rule reads that skill |
// spec(ap lint): A skill that the harness never loads because its `SKILL.md` is too long gets no finding, even past that size, because `ap build` reports it.
// spec(ap lint): A part with a file past the size that `ap lint` reads has a row that says so, with `-` for its counts.
// spec(ap check): A file past the size that `ap lint` reads gets what `ap lint` gives it, and no contract finding, except `ap build`'s warning of a skill that the harness never loads because its `SKILL.md` is too long.
#[test]
fn a_skill_past_the_size_takes_no_name_from_another_component() {
    let scratch = Scratch::new("same-name-past");
    let large = |name: &str| padded(skill_md(name, ""), MAX_FILE + 1);
    // `ap lint` counts the lines of each of these that it reads.
    let small = |name: &str| skill_md(name, &numbered(name, 600));
    let (large, small, inner) = (large("dup"), small("dup"), small("inner"));
    let pairs = [
        ("both", &large, &large),
        ("first", &large, &small),
        ("last", &small, &large),
    ];
    let hooks =
        "{\"hooks\":{\"Stop\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"true\"}]}]}}\n";
    let mut files = Vec::new();
    let mut add = |path: String, text: &str| files.push((path, text.to_string()));
    for (pair, first, second) in pairs {
        // Codex loads hooks only from a plugin that it lists nested skills of.
        for kind in [
            "skills", "plugin", "outer-a", "outer-b", "linked-a", "linked-b",
        ] {
            let at = format!("{kind}-{pair}");
            add(format!("{at}/a/dup/SKILL.md"), first);
            add(format!("{at}/b/dup/SKILL.md"), second);
            if kind != "skills" {
                let manifest = "{\"name\":\"tools\",\"skills\":[\"./a\",\"./b\"]}\n";
                add(format!("{at}/.claude-plugin/plugin.json"), manifest);
            }
            if let Some((_, holder)) = kind.split_once('-') {
                add(format!("{at}/hooks/hooks.json"), hooks);
                add(format!("{at}/{holder}/dup/inner/SKILL.md"), &inner);
            }
        }
    }
    add(
        "command/.claude-plugin/plugin.json".into(),
        "{\"name\":\"tools\"}\n",
    );
    add("command/commands/dup.md".into(), "Run it.\n");
    add("command/skills/dup/SKILL.md".into(), &large);
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, text)| (&**path, &**text))
        .collect();
    scratch.write(&files);
    let url = "https://github.com/skillful/same";
    let commit = &cached(&scratch, url, &[&files], false)[0];
    let lock = format!("LOCK 1\nSOURCE {url} main refs/heads/main {commit}\n");
    scratch.write(&[("Agentfile.lock", &lock)]);
    // The skill inside one is a symlink inside the other, in the agent's
    // directory alone.
    for (pair, ..) in pairs {
        for (holder, other) in [("a", "b"), ("b", "a")] {
            let at = scratch.agent().join(format!("linked-{holder}-{pair}"));
            let link = at.join(other).join("dup/inner/SKILL.md");
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink("../SKILL.md", link).unwrap();
        }
    }

    let past = |line: usize, skill: &str| {
        format!(
            "Agentfile:{line}: warning: skill-size: the SKILL.md of skill {skill} is over 1 MiB, \
             the most that `ap lint` reads"
        )
    };
    let read = |line: usize, skill: &str| {
        format!("Agentfile:{line}: warning: skill-size: skill {skill} has 604 lines, over 500")
    };
    let checks = |text: &str, lint: &[String], check: &[String], build: &str| {
        scratch.write(&[("Agentfile", text)]);
        assert_eq!(printed(&scratch.ap(&["lint"]), 0), lint, "{text}");
        let expected = [lint, check].concat();
        assert_eq!(printed(&scratch.ap(&["check"]), 0), expected, "{text}");
        let built = printed(&scratch.ap(&["build"]), 1);
        assert!(
            built.iter().any(|one| one.contains(build)),
            "{text}{built:?}"
        );
    };
    let twice = "two components are named `dup`: the skill in ";
    let here = format!("{}/", scratch.agent().display());
    let from = |source: &str| {
        [
            (format!("./{source}"), here.as_str()),
            (format!("skillful/same/{source}@main"), ""),
        ]
    };

    for (pair, first, second) in pairs {
        let dup = |skill: &str| match first == second {
            true => vec![past(3, skill), past(3, skill)],
            false => vec![read(3, skill), past(3, skill)],
        };
        for (source, _) in from(&format!("skills-{pair}")) {
            let text = format!("AGENT codex\n\nSKILL {source}\n");
            checks(&text, &dup("dup"), &[], "two skills are named `dup`");
        }
        for (source, at) in from(&format!("plugin-{pair}")) {
            let text = format!("AGENT codex\n\nPLUGIN {source}\n");
            checks(&text, &dup("tools:dup"), &[], twice);
            // Claude Code never loads one past the size.
            let lint: Vec<String> = (first != second)
                .then(|| read(3, "tools:dup"))
                .into_iter()
                .collect();
            let never: Vec<String> = [("a", first), ("b", second)]
                .iter()
                .filter(|(_, text)| text.len() > MAX_FILE)
                .map(|(folder, _)| {
                    format!(
                        "Agentfile:3: warning: {at}plugin-{pair}/{folder}/dup/SKILL.md: it is \
                         over {MAX_FILE} bytes, so Claude Code never loads the skill `dup` of the \
                         plugin `tools`"
                    )
                })
                .collect();
            let text = format!("AGENT claude\n\nPLUGIN {source}\n");
            checks(&text, &lint, &never, twice);
        }
        let mut nested = dup("tools:dup");
        nested.push(read(3, "tools:inner"));
        nested.sort();
        for holder in ["a", "b"] {
            let [local, remote] = from(&format!("outer-{holder}-{pair}"));
            let [linked, _] = from(&format!("linked-{holder}-{pair}"));
            for (source, _) in [local, remote, linked] {
                let text = format!("AGENT codex\n\nPLUGIN {source}\n");
                checks(&text, &nested, &[], twice);
            }
        }
        // From a line each.
        let of = |line, text: &String| match text.len() > MAX_FILE {
            true => past(line, "dup"),
            false => read(line, "dup"),
        };
        let text = format!("AGENT codex\nSKILL ./skills-{pair}/a\nSKILL ./skills-{pair}/b\n");
        let build = "a skill named `dup` comes from line 2 too";
        checks(&text, &[of(2, first), of(3, second)], &[], build);
    }

    for (source, at) in from("command") {
        let text = format!("AGENT opencode\n\nPLUGIN {source}\n");
        checks(&text, &[past(3, "dup")], &[], twice);
        let never = format!(
            "Agentfile:3: warning: {at}command/skills/dup/SKILL.md: it is over {MAX_FILE} bytes, \
             so Claude Code never loads the skill `dup` of the plugin `tools`"
        );
        let text = format!("AGENT claude\n\nPLUGIN {source}\n");
        checks(&text, &[], &[never], twice);
    }

    // Each of the two has a row of its own.
    scratch.write(&[("Agentfile", "AGENT codex\n\nPLUGIN ./plugin-last\n")]);
    let cost = scratch.ap(&["lint", "--cost"]);
    assert_eq!(cost.status.code(), Some(0), "{cost:?}");
    assert!(cost.stderr.is_empty(), "{cost:?}");
    let table = String::from_utf8(cost.stdout).unwrap();
    // Whether each skill's row counts its tokens, and what names it.
    let rows: Vec<(bool, &str)> = (table.lines())
        .filter_map(|row| {
            let (counts, name) = row.split_once("skill ")?;
            let counts: Vec<&str> = counts.split_whitespace().collect();
            Some((counts != ["-", "-", "3"], name))
        })
        .collect();
    let expected = [(true, "tools:dup"), (false, "tools:dup, over 1 MiB")];
    assert_eq!(rows, expected, "{table}");
}

/// The start of the `SKILL.md` is one byte copied 65,537 times, by a delta at the
/// end of 100 more that each copy that byte, so a small pack could take
/// minutes to read.
// spec(ap lint): What `ap lint` can't read as above gets a warning whose message starts with `not checked:` and says why.
#[test]
fn a_skill_in_a_chain_of_too_many_parts_is_not_checked() {
    const PARTS: usize = (64 << 10) + 1;
    let scratch = Scratch::new("parts");
    let url = "https://github.com/skillful/parts";
    let manifest = ("plugin.json", "{\"name\":\"tools\"}\n");
    let commit = &cached(&scratch, url, &[&[manifest]], false)[0];
    let git = scratch.home().join(".cache/ap/git");
    let bare = git.join(commit);
    let id = |n: u8| git::Id([n; 20]);
    let one = [plant::delta_header(1, 1), vec![0x90, 1]].concat();
    let skill = [
        plant::delta_header(1, MAX_FILE + 1),
        [0x90, 1].repeat(PARTS),
    ]
    .concat();
    let mut entries = vec![(id(0), plant::whole(3, b"a"))];
    for n in 1..=100 {
        entries.push((id(n), plant::ref_delta(&id(n - 1), &one)));
    }
    entries.push((id(101), plant::ref_delta(&id(100), &skill)));
    let planted = scratch.root.join("planted");
    plant::plant_pack(&planted, &entries);
    for name in ["pack-planted.pack", "pack-planted.idx"] {
        let pack = Path::new("objects/pack").join(name);
        fs::rename(planted.join(".git").join(&pack), bare.join(&pack)).unwrap();
    }
    let blob = repo::run(&bare, &["rev-parse", "HEAD:plugin.json"]);
    let hold =
        |mode: &str, kind: &str, id: &str, name: &str| format!("{mode} {kind} {id}\t{name}\n");
    let manifests = hold("100644", "blob", &blob, "plugin.json");
    let manifests = repo::run_with(&bare, &["mktree"], manifests.as_bytes());
    let top = [
        hold("040000", "tree", &manifests, ".claude-plugin"),
        hold("100644", "blob", &id(101).to_string(), "SKILL.md"),
    ]
    .concat();
    let top = repo::run_with(&bare, &["mktree"], top.as_bytes());
    let commit = repo::run(&bare, &["commit-tree", &top, "-m", "parts"]);
    fs::rename(&bare, git.join(&commit)).unwrap();
    let lock = format!("LOCK 1\nSOURCE {url} main refs/heads/main {commit}\n");
    let agentfile = "AGENT claude\n\nPLUGIN skillful/parts@main\n";
    scratch.write(&[("Agentfile", agentfile), ("Agentfile.lock", &lock)]);
    for command in ["lint", "check"] {
        let expected = format!(
            "Agentfile:3: warning: not checked: an object in {url} is over 1 MiB, the most that \
             `ap lint` reads"
        );
        assert_eq!(printed(&scratch.ap(&[command]), 0), [expected], "{command}");
    }
}

// spec(ap check): It never does what `ap lint` never does, and never reads what `ap lint` never reads, such as a secret's value.
// spec(ap check): `ap check [--strict] [dir]` checks the agent in `dir` in one pass, without building it, and changes nothing.
#[test]
fn check_starts_nothing_connects_nowhere_reads_no_secret_and_writes_nothing() {
    let scratch = Scratch::new("nothing");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();

    // The secret's command leaves a mark if anything runs it.
    let marker = scratch.root.join("secret-read");
    let command = scratch.root.join("secret.sh");
    let script = format!("#!/bin/sh\n: > '{}'\necho value\n", marker.display());
    fs::write(&command, script).unwrap();
    fs::set_permissions(&command, fs::Permissions::from_mode(0o755)).unwrap();
    let set = scratch.ap(&[
        "secret",
        "set",
        "TOKEN",
        "--command",
        command.to_str().unwrap(),
    ]);
    assert_eq!(set.status.code(), Some(0), "{set:?}");

    let url = "https://github.com/skillful/skills";
    let long = skill_md("report", &numbered("R", 497));
    let commits = cached(&scratch, url, &[&[("report/SKILL.md", &long)]], false);
    let agentfile = format!(
        "agent claude\n\
         AUTH key\n\
         SECRET TOKEN visible\n\
         ENV REGION $REGION\n\
         SYSTEM ./system.md\n\
         SKILL skillful/skills/report@main\n\
         SKILL https://127.0.0.1:{port}/skills.git\n\
         SKILL ./kept\n"
    );
    scratch.write(&[
        ("Agentfile", &agentfile),
        ("system.md", &numbered("Line", 201)),
        ("kept/synced/SKILL.md", &skill_md("synced", "Synced.\n")),
        (
            "Agentfile.lock",
            &format!("SOURCE {url} main refs/heads/main {}\n", commits[0]),
        ),
    ]);
    let grants = agentfile::Grants::from_str("NETWORK +\nPOLICY +\n").unwrap();
    let path = scratch.agent().join("Agentfile");
    scratch.approvals().put(&path, &grants).unwrap();
    fs::remove_dir_all(scratch.root.join("work")).unwrap();
    let before = snapshot(&scratch.root);

    let proxy = format!("http://127.0.0.1:{port}");
    let output = scratch
        .command(&scratch.agent(), &["check"])
        .env("HTTPS_PROXY", &proxy)
        .env("https_proxy", &proxy)
        .env("REGION", "eu")
        .output()
        .unwrap();
    assert_eq!(
        printed(&output, 1),
        [
            "ap: Agentfile isn't formatted".to_string(),
            "Agentfile:5: warning: system-size: SYSTEM has 201 lines, over 200".to_string(),
            "Agentfile:6: warning: skill-size: skill report has 501 lines, over 500".to_string(),
            format!(
                "Agentfile:7: warning: not checked: Agentfile.lock doesn't pin \
                 https://127.0.0.1:{port}/skills.git. Run `ap build` to fetch it"
            ),
            "Agentfile:8: warning: Claude Code keeps the skill name `synced` for skills it \
             downloads from claude.ai, so it skips this one"
                .to_string(),
        ]
    );
    assert_eq!(snapshot(&scratch.root), before);
    assert!(!marker.exists());
    let accepted = listener.accept().map(|_| ());
    assert_eq!(
        accepted.map_err(|error| error.kind()),
        Err(io::ErrorKind::WouldBlock)
    );
}

#[test]
fn bad_usage_and_non_absolute_home() {
    let scratch = Scratch::new("usage");
    scratch.write(&[("Agentfile", "AGENT claude\n")]);
    for args in [
        &["check", "--bogus"][..],
        &["check", "--strict", "--strict"][..],
        &["check", "a", "b"][..],
    ] {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert!(stderr(&output).contains("ap check"), "{args:?}: {output:?}");
    }

    // `dir` and `--strict` work in either order.
    scratch.write(&[
        ("Agentfile", "AGENT claude\nSYSTEM ./system.md\n"),
        ("system.md", &numbered("Line", 201)),
    ]);
    let dir_first = scratch.ap_in(&scratch.root, &["check", "agent", "--strict"]);
    let flag_first = scratch.ap_in(&scratch.root, &["check", "--strict", "agent"]);
    assert_eq!(printed(&dir_first, 1), printed(&flag_first, 1));

    let output = scratch
        .command(&scratch.agent(), &["check"])
        .env("HOME", "home")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        lines(&output),
        ["ap: HOME isn't an absolute path, so there's no place for the store"]
    );
}

#[test]
fn check_warns_on_denied_remote_mcp_and_hidden_secret_headers_like_build() {
    let scratch = Scratch::new("mcp-warnings");

    // 1. Breaking tree: denied MCP URLs (from `MCP` line and `PLUGIN`) and
    // hidden secret headers (unbound host and disallowed header).
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\n\
             NETWORK +https://scoped.example.com/v1\n\
             SECRET API_TOKEN @scoped.example.com\n\
             MCP denied https://scoped.example.com/v2/mcp\n\
             MCP ./servers\n\
             PLUGIN ./tools\n",
        ),
        (
            "servers/.mcp.json",
            r#"{"mcpServers": {
              "bad_header": {
                "type": "http",
                "url": "https://scoped.example.com/v1/mcp",
                "headers": {"X-Custom": "${API_TOKEN}"}
              },
              "bad_host": {
                "type": "http",
                "url": "https://other.example.com/mcp",
                "headers": {"Authorization": "Bearer ${API_TOKEN}"}
              }
            }}
"#,
        ),
        (
            "tools/.claude-plugin/plugin.json",
            "{\"name\": \"tools\"}\n",
        ),
        (
            "tools/.mcp.json",
            r#"{"mcpServers": {
              "plug_bad": {
                "type": "http",
                "url": "https://plug.example.com/mcp",
                "headers": {"X-Plug": "${API_TOKEN}"}
              }
            }}
"#,
        ),
    ]);

    // Compare `ap check` contract warnings directly with `ap build` warnings on
    // the exact same tree (build stops at approval after printing warnings).
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    let mut built: Vec<String> = lines(&build)
        .into_iter()
        .filter(|line| line.starts_with("Agentfile:"))
        .collect();
    built.sort();
    assert!(
        built.len() >= 5,
        "expected network and secret warnings from ap build: {built:?}"
    );
    assert!(
        built.iter().any(|l| l.starts_with("Agentfile:4: warning: ")
            && l.contains("`denied`")
            && l.contains("the default")),
        "{built:?}"
    );
    assert!(
        built.iter().any(|l| l.starts_with("Agentfile:5: warning: ")
            && l.contains("`bad_header`")
            && l.contains("`X-Custom`")
            && l.contains("`API_TOKEN`")),
        "{built:?}"
    );
    assert!(
        built.iter().any(|l| l.starts_with("Agentfile:5: warning: ")
            && l.contains("`bad_host`")
            && l.contains("`Authorization`")
            && l.contains("`API_TOKEN`")),
        "{built:?}"
    );
    assert!(
        built.iter().any(|l| l.starts_with("Agentfile:6: warning: ")
            && l.contains("`plug_bad`")
            && l.contains("`X-Plug`")
            && l.contains("`API_TOKEN`")),
        "{built:?}"
    );

    let checked = printed(&scratch.ap(&["check"]), 0);
    assert_eq!(checked, built);
    assert_eq!(printed(&scratch.ap(&["check", "--strict"]), 1), built);

    // 2. Clean tree: allowed URLs, bound host + allowlisted header, guest
    // loopback, variable host, visible secret -> no warnings at all.
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\n\
             NETWORK +https://scoped.example.com/v1\n\
             SECRET API_TOKEN @scoped.example.com\n\
             SECRET VIS visible\n\
             ENV MCP_HOST scoped.example.com\n\
             MCP ok https://scoped.example.com/v1/mcp\n\
             MCP local http://127.0.0.1:8080/mcp\n\
             MCP ./servers\n\
             PLUGIN ./tools\n",
        ),
        (
            "servers/.mcp.json",
            r#"{"mcpServers": {
              "good": {
                "type": "http",
                "url": "https://scoped.example.com/v1/mcp",
                "headers": {"Authorization": "Bearer ${API_TOKEN}"}
              },
              "vis": {
                "type": "http",
                "url": "https://scoped.example.com/v1/mcp",
                "headers": {"X-Custom": "${VIS}"}
              },
              "var_host": {
                "type": "http",
                "url": "https://${MCP_HOST}/mcp",
                "headers": {"Authorization": "Bearer ${API_TOKEN}"}
              }
            }}
"#,
        ),
        (
            "tools/.mcp.json",
            r#"{"mcpServers": {
              "plug_ok": {
                "type": "http",
                "url": "https://scoped.example.com/v1/plug",
                "headers": {"x-api-key": "${API_TOKEN}"}
              }
            }}
"#,
        ),
    ]);
    assert_eq!(printed(&scratch.ap(&["check"]), 0), Vec::<String>::new());
    assert_eq!(
        printed(&scratch.ap(&["check", "--strict"]), 0),
        Vec::<String>::new()
    );
}

#[test]
fn check_warns_on_unbound_mcp_variables_and_read_only_write_rules() {
    let scratch = Scratch::new("unbound-and-perm");

    // 1. Breaking tree: unbound `${VAR}` in `MCP` local, `MCP` remote, and `PLUGIN`,
    // plus `PERMISSIONS +write` on an `ro` share and on `rw` protected paths.
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\n\
             OS minimal\n\
             NETWORK +\n\
             MCP remote https://${UNSET_HOST}/mcp\n\
             MCP ./servers\n\
             PLUGIN ./tools\n\
             SHARE ./docs ro\n\
             SHARE ./work rw\n\
             WORKDIR ~/work\n\
             PERMISSIONS +write:~/docs/readme.md\n\
             PERMISSIONS +write:Agentfile\n\
             PERMISSIONS +write:.git/config\n\
             PERMISSIONS +write:.git/hooks/pre-commit\n",
        ),
        (
            "servers/.mcp.json",
            r#"{"mcpServers": {
              "notes": {
                "command": "server",
                "args": ["--root", "${UNSET_ROOT}"],
                "env": {"DISP": "${DISPLAY}"}
              }
            }}
"#,
        ),
        (
            "tools/.claude-plugin/plugin.json",
            "{\"name\": \"tools\"}\n",
        ),
        (
            "tools/.mcp.json",
            r#"{"mcpServers": {
              "plug": {
                "type": "http",
                "url": "https://plug.example.com/mcp",
                "headers": {"Authorization": "Bearer ${UNSET_PLUG}"}
              }
            }}
"#,
        ),
        ("docs/readme.md", "hi\n"),
        ("work/lib.rs", "// ok\n"),
    ]);

    // Compare `ap check` output directly with `ap build` warnings on the same tree.
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    let mut built: Vec<String> = lines(&build)
        .into_iter()
        .filter(|line| line.starts_with("Agentfile:"))
        .collect();
    // `ap check` sorts findings by line then message.
    built.sort_by(|a, b| {
        let key = |s: &str| {
            let rest = s.strip_prefix("Agentfile:").unwrap();
            let (line, msg) = rest.split_once(": ").unwrap();
            (line.parse::<usize>().unwrap(), msg.to_owned())
        };
        key(a).cmp(&key(b))
    });
    assert_eq!(built.len(), 8, "{built:?}");
    for (line, needle) in [
        (4, "UNSET_HOST"),
        (5, "UNSET_ROOT"),
        (5, "DISPLAY"),
        (6, "UNSET_PLUG"),
        (10, "+write:~/docs/readme.md"),
        (11, "+write:Agentfile"),
        (12, "+write:.git/config"),
        (13, "+write:.git/hooks/pre-commit"),
    ] {
        assert!(
            built
                .iter()
                .any(|l| l.starts_with(&format!("Agentfile:{line}: warning: "))
                    && l.contains(needle)),
            "missing line {line} ({needle}) in {built:?}"
        );
    }

    let checked = printed(&scratch.ap(&["check"]), 0);
    assert_eq!(checked, built);
    assert_eq!(printed(&scratch.ap(&["check", "--strict"]), 1), built);

    // 2. Clean tree: bound variables, guest environment, plugin variables,
    // defaults, writable `rw` paths, and `cow` `Agentfile` produce no warnings.
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\n\
             OS desktop\n\
             NETWORK +\n\
             ENV BOUND_HOST mcp.example.com\n\
             SECRET API_TOKEN @plug.example.com\n\
             MCP remote https://${BOUND_HOST}/mcp\n\
             MCP ./servers\n\
             PLUGIN ./tools\n\
             SHARE ./docs ro\n\
             SHARE ./work rw\n\
             SHARE ./cow\n\
             WORKDIR ~/work\n\
             PERMISSIONS +read:~/docs/readme.md\n\
             PERMISSIONS +write:src/lib.rs\n\
             PERMISSIONS +write:.git/index\n\
             PERMISSIONS +write:~/cow/Agentfile\n",
        ),
        (
            "servers/.mcp.json",
            r#"{"mcpServers": {
              "notes": {
                "command": "${CLAUDE_PLUGIN_ROOT}/server",
                "args": ["--root", "${UNSET:-default}", "${HOME}", "${DISPLAY}"],
                "env": {"DATA": "${PLUGIN_DATA}"}
              }
            }}
"#,
        ),
        (
            "tools/.mcp.json",
            r#"{"mcpServers": {
              "plug": {
                "type": "http",
                "url": "https://plug.example.com/mcp",
                "headers": {"Authorization": "Bearer ${API_TOKEN}"}
              }
            }}
"#,
        ),
        ("cow/keep.txt", "ok\n"),
    ]);
    assert_eq!(printed(&scratch.ap(&["check"]), 0), Vec::<String>::new());
    assert_eq!(
        printed(&scratch.ap(&["check", "--strict"]), 0),
        Vec::<String>::new()
    );
}

#[test]
fn check_warns_on_unregistered_and_unoffered_mcp_tools_like_build() {
    let scratch = Scratch::new("mcp-tools");
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\n\
             OS minimal\n\
             NETWORK +\n\
             MCP known https://mcp.example.com/mcp\n\
             SKILL ./skills\n\
             PLUGIN ./tools\n",
        ),
        (
            "skills/deploy/SKILL.md",
            "---\nname: deploy\ndescription: Deploys.\nallowed-tools: mcp__known__ok mcp__github__create_issue mcp__ap__list_agents\n---\nDeploy.\n",
        ),
        (
            "tools/.claude-plugin/plugin.json",
            "{\"name\": \"tools\"}\n",
        ),
        (
            "tools/commands/ship.md",
            "---\ndescription: Ships.\nallowed-tools: mcp__ghost__run\n---\nShip.\n",
        ),
        (
            "tools/agents/helper.md",
            "---\nname: helper\ndescription: Helps.\ntools: mcp__ap__screenshot\n---\nHelp.\n",
        ),
    ]);

    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    let mut built: Vec<String> = lines(&build)
        .into_iter()
        .filter(|line| line.starts_with("Agentfile:"))
        .collect();
    built.sort();
    assert_eq!(built.len(), 4, "{built:?}");

    let checked = printed(&scratch.ap(&["check"]), 0);
    assert_eq!(checked, built);
    assert_eq!(printed(&scratch.ap(&["check", "--strict"]), 1), built);

    // Clean tree: every named server is registered and `ap` offers both
    // agent and desktop tools -> no warnings at all.
    scratch.write(&[(
        "Agentfile",
        "AGENT claude\n\
             OS desktop\n\
             NETWORK +\n\
             POLICY +helper\n\
             MCP known https://mcp.example.com/mcp\n\
             MCP github https://github.example.com/mcp\n\
             MCP ghost https://ghost.example.com/mcp\n\
             SKILL ./skills\n\
             PLUGIN ./tools\n",
    )]);
    assert_eq!(printed(&scratch.ap(&["check"]), 0), Vec::<String>::new());
    assert_eq!(
        printed(&scratch.ap(&["check", "--strict"]), 0),
        Vec::<String>::new()
    );

    // Remote cached `SKILL` reports exact repository-relative `SKILL.md` paths
    // for nested directories and direct single-skill subdirectories.
    let remote_url = "https://github.com/example/remote-skills";
    let commits = cached(
        &scratch,
        remote_url,
        &[&[
            (
                "skills/deploy/SKILL.md",
                "---\nname: deploy\ndescription: Remote deploy.\nallowed-tools: mcp__remote_missing__ship\n---\nShip.\n",
            ),
            (
                "skills/solo/SKILL.md",
                "---\nname: solo\ndescription: Single skill dir.\nallowed-tools: mcp__solo_missing__run\n---\nRun.\n",
            ),
        ]],
        false,
    );
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\n\
             OS minimal\n\
             SKILL example/remote-skills@main deploy\n\
             SKILL https://github.com/example/remote-skills/tree/main/skills/solo\n",
        ),
        (
            "Agentfile.lock",
            &format!(
                "LOCK 1\nSOURCE {remote_url} main refs/heads/main {}\n",
                commits[0]
            ),
        ),
    ]);
    let remote_checked = printed(&scratch.ap(&["check"]), 0);
    assert_eq!(remote_checked.len(), 2, "{remote_checked:?}");
    assert!(
        remote_checked[0].starts_with("Agentfile:3: warning: ")
            && remote_checked[0].contains("skills/deploy/SKILL.md")
            && remote_checked[0].contains("mcp__remote_missing__ship")
            && remote_checked[0].contains("remote_missing"),
        "{remote_checked:?}"
    );
    assert!(
        remote_checked[1].starts_with("Agentfile:4: warning: ")
            && remote_checked[1].contains("skills/solo/SKILL.md")
            && !remote_checked[1].contains("skills/solo/solo/SKILL.md")
            && remote_checked[1].contains("mcp__solo_missing__run")
            && remote_checked[1].contains("solo_missing"),
        "{remote_checked:?}"
    );

    // So does a remote cached `PLUGIN`, whose own server has no warning. One
    // that isn't read may have any server.
    let plugin_url = "https://github.com/example/remote-tools";
    let commits = cached(
        &scratch,
        plugin_url,
        &[&[
            (
                "skills/deploy/SKILL.md",
                "---\nname: deploy\ndescription: Deploys.\nallowed-tools: mcp__plugin_remote-tools_ship__go mcp__gone__go\n---\nShip.\n",
            ),
            (
                ".mcp.json",
                "{\"mcpServers\": {\"ship\": {\"command\": \"ship\"}}}\n",
            ),
        ]],
        false,
    );
    let lock = format!(
        "LOCK 1\nSOURCE {plugin_url} main refs/heads/main {}\n",
        commits[0]
    );
    let agentfile = "AGENT claude\nOS minimal\nPLUGIN example/remote-tools@main\n";
    scratch.write(&[("Agentfile", agentfile), ("Agentfile.lock", &lock)]);
    let checked = printed(&scratch.ap(&["check"]), 0);
    assert_eq!(checked.len(), 1, "{checked:?}");
    assert!(
        checked[0].starts_with("Agentfile:3: warning: ")
            && checked[0].contains("skills/deploy/SKILL.md")
            && checked[0].contains("mcp__gone__go"),
        "{checked:?}"
    );
    let unread = format!("{agentfile}PLUGIN example/unpinned@main\n");
    scratch.write(&[("Agentfile", &unread)]);
    let checked = printed(&scratch.ap(&["check"]), 0);
    assert_eq!(checked.len(), 1, "{checked:?}");
    assert!(
        checked[0].starts_with("Agentfile:4: warning: not checked: "),
        "{checked:?}"
    );

    // An unread `MCP` source outside the build context suppresses
    // unregistered-server warnings (its servers aren't known), while `ap`'s
    // own unoffered tools still warn.
    let outside = scratch.root.join("outside-mcp");
    fs::create_dir_all(&outside).unwrap();
    fs::write(
        outside.join(".mcp.json"),
        "{\"mcpServers\": {\"outside_srv\": {\"url\": \"https://mcp.example.com/mcp\"}}}\n",
    )
    .unwrap();
    scratch.write(&[
        (
            "Agentfile",
            &format!(
                "AGENT claude\n\
                 OS minimal\n\
                 MCP {}\n\
                 SKILL ./skills\n",
                outside.join(".mcp.json").display()
            ),
        ),
        (
            "skills/deploy/SKILL.md",
            "---\nname: deploy\ndescription: Deploys.\nallowed-tools: mcp__outside_srv__ok mcp__ap__list_agents\n---\nDeploy.\n",
        ),
    ]);
    let unread_checked = printed(&scratch.ap(&["check"]), 0);
    assert_eq!(unread_checked.len(), 2, "{unread_checked:?}");
    assert!(
        unread_checked[0].contains("not checked:"),
        "{unread_checked:?}"
    );
    assert!(
        unread_checked[1].contains("mcp__ap__list_agents"),
        "{unread_checked:?}"
    );
    assert!(
        !unread_checked
            .iter()
            .any(|line| line.contains("outside_srv")),
        "{unread_checked:?}"
    );
}

/// A local OpenCode plugin whose skills give 30,000 build warnings and 200,000
/// lint findings, all on one line of the Agentfile. The CPU limit is far above
/// what `ap check` takes, and far below what comparing each warning with each
/// lint finding takes.
// spec(ap check): It prints each finding once, in the first part that finds it.
#[test]
fn check_leaves_out_what_lint_found_among_thousands_of_findings_within_a_bound() {
    const SKILLS: usize = 2000;
    const PARAGRAPHS: usize = 100;
    let ignored = [
        "agent",
        "allowed-tools",
        "argument-hint",
        "arguments",
        "background",
        "context",
        "disallowed-tools",
        "disallowedTools",
        "effort",
        "hooks",
        "model",
        "paths",
        "shell",
        "user-invocable",
        "when_to_use",
    ];
    let scratch = Scratch::new("thousands");
    scratch.write(&[
        ("Agentfile", "AGENT opencode\nPLUGIN ./ops\n"),
        ("ops/.claude-plugin/plugin.json", "{\"name\":\"ops\"}\n"),
    ]);
    let fields: String = ignored.iter().map(|key| format!("{key}: x\n")).collect();
    let body = format!("{}\n\n", ["a"; 20].join(" ")).repeat(PARAGRAPHS);
    let mut warnings = Vec::new();
    for index in 0..SKILLS {
        let name = format!("s{index:04}");
        let text = format!("---\nname: {name}\ndescription: Does {name}.\n{fields}---\n{body}");
        scratch.write(&[(&format!("ops/skills/{name}/SKILL.md"), &text)]);
        warnings.extend(ignored.iter().map(|key| {
            format!(
                "Agentfile:2: warning: OpenCode ignores `{key}` in the plugin `ops`'s `skills/{name}/SKILL.md`"
            )
        }));
    }
    warnings.sort_unstable();

    let mut command = scratch.command(&scratch.agent(), &["check"]);
    common::repo::limit_cpu(&mut command, 20);
    let output = command.output().unwrap();
    // `printed` would show every finding when the limit stops `ap`.
    assert!(output.status.success(), "{}", output.status);
    let found = printed(&output, 0);
    fs::remove_dir_all(&scratch.root).unwrap();
    // Each paragraph but the first repeats it, and `trigger-overlap` says once
    // that it doesn't compare every skill.
    let (lint, contract) = found.split_at(SKILLS * PARAGRAPHS);
    let repeats = (lint.iter())
        .filter(|line| line.starts_with("Agentfile:2: warning: duplicate-text: line "))
        .count();
    assert_eq!(repeats, SKILLS * PARAGRAPHS - 1);
    assert!(lint[repeats].starts_with("Agentfile:2: warning: trigger-overlap: compares only "));
    assert_eq!(contract, warnings);
}

// spec(ap fmt): `ap fmt`, `ap lint`, and `ap check` escape the same characters in the Agentfile's path, and in the directory that you name.
#[test]
fn check_escapes_the_path_that_an_agentfile_links_to() {
    let scratch = Scratch::new("escape-link");
    unreadable_by_link(&scratch.root, |dir| scratch.ap_in(dir, &["check"]));
}

// spec(ap fmt): `ap fmt`, `ap lint`, and `ap check` escape the same characters in the Agentfile's path, and in the directory that you name.
#[test]
fn check_escapes_the_path_of_the_agentfile() {
    let scratch = Scratch::new("escape-path");
    let (name, shown) = HIDDEN;
    let dir = unreadable_in_hidden(&scratch, &["check"]);
    fs::write(dir.join("Agentfile"), "agent claude\nSYSTEM ./system.md\n").unwrap();
    fs::write(dir.join("system.md"), numbered("Line", 201)).unwrap();
    let output = scratch.ap_in(&scratch.root, &["check", name]);
    assert_eq!(
        printed(&output, 1),
        [
            format!("ap: {shown}/Agentfile isn't formatted"),
            format!("{shown}/Agentfile:2: warning: system-size: SYSTEM has 201 lines, over 200"),
        ]
    );
}
