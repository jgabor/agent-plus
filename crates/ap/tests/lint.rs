//! `ap lint`, from SPEC.md's `ap lint` section: how it prints what it
//! finds, what it reads and what it can't, and the rules `system-size`,
//! `system-unread`, `skill-size`, `duplicate-text`, `rule-conflict`, and
//! `trigger-overlap`. The rules' own checks are the `lint` crate's. Each test
//! runs the real `ap` with a home of its own, a `PATH` that holds nothing, and
//! no VM.

mod common;
#[path = "common/outputs.rs"]
mod outputs;

use std::fs;
use std::io;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::process::Output;
use std::str::FromStr;

use common::linted::{
    HIDDEN, MAX_FILE, Scratch, cached, lines, numbered, padded, paragraph, printed, skill_md,
    snapshot, unreadable_by_link, unreadable_in_hidden,
};
use common::{stderr, stdout};
#[cfg(target_os = "linux")]
use outputs::full;
use outputs::unread;

// spec(ap lint): A finding is an error or a warning, on one line of standard error.
// spec(ap lint): `<file>` is the Agentfile, as `ap fmt` shows its path.
// spec(ap lint): | `system-size` | The `SYSTEM` text, as the adapter writes it, has more than 200 lines | [Claude Code's page on memory](https://code.claude.com/docs/en/memory): "target under 200 lines per CLAUDE.md file" |
#[test]
fn system_size_flags_a_system_text_of_more_than_200_lines_as_the_adapter_writes_it() {
    let scratch = Scratch::new("system-size");
    // The adapter joins the values with a blank line between each two, so
    // 100, 1, and 99 lines make 202.
    scratch.write(&[
        (
            "Agentfile",
            "agent claude\nSYSTEM ./a.md\nSYSTEM Be brief.\nSYSTEM ./b.md\n",
        ),
        ("a.md", &numbered("A", 100)),
        ("b.md", &numbered("B", 99)),
    ]);
    let output = scratch.ap_in(&scratch.root, &["lint", "agent"]);
    assert_eq!(
        printed(&output, 0),
        ["agent/Agentfile:2: warning: system-size: SYSTEM has 202 lines, over 200"]
    );
    // `ap fmt` shows the Agentfile by the same path.
    let fmt = scratch.ap_in(&scratch.root, &["fmt", "--check", "agent"]);
    assert_eq!(lines(&fmt), ["ap: agent/Agentfile isn't formatted"]);

    // 200 lines are not too many.
    scratch.write(&[("b.md", &numbered("B", 97))]);
    let output = scratch.ap_in(&scratch.root, &["lint", "agent"]);
    assert_eq!(printed(&output, 0), Vec::<String>::new());
}

// spec(ap lint): `<file>` is the Agentfile, as `ap fmt` shows its path.
#[test]
fn a_linked_agentfile_is_shown_by_the_path_that_fmt_shows() {
    let scratch = Scratch::new("linked");
    scratch.write(&[
        ("real/Agentfile", "agent claude\nSYSTEM ./system.md\n"),
        ("real/system.md", &numbered("Line", 201)),
    ]);
    std::os::unix::fs::symlink("real/Agentfile", scratch.agent().join("Agentfile")).unwrap();
    let output = scratch.ap_in(&scratch.root, &["lint", "agent"]);
    assert_eq!(
        printed(&output, 0),
        ["agent/Agentfile:2: warning: system-size: SYSTEM has 201 lines, over 200"]
    );
    let fmt = scratch.ap_in(&scratch.root, &["fmt", "--check", "agent"]);
    assert_eq!(lines(&fmt), ["ap: agent/Agentfile isn't formatted"]);
}

/// With no place for the store, which holds the Agentfile's approval, it
/// stops as `ap build` does.
#[test]
fn a_home_that_isnt_absolute_stops_lint_as_it_stops_build() {
    let scratch = Scratch::new("relative-home");
    scratch.write(&[("Agentfile", "AGENT claude\nSYSTEM Be brief.\n")]);
    for command in ["lint", "build"] {
        let output = scratch
            .command(&scratch.agent(), &[command])
            .env("HOME", "home")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(
            lines(&output),
            ["ap: HOME isn't an absolute path, so there's no place for the store"]
        );
    }
}

// spec(Commands): Where a command takes `[dir]`, it defaults to the current directory.
#[test]
fn lint_defaults_to_the_current_directory() {
    let scratch = Scratch::new("current");
    scratch.write(&[
        ("Agentfile", "AGENT claude\nSYSTEM ./system.md\n"),
        ("system.md", &numbered("Line", 201)),
    ]);
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        ["Agentfile:2: warning: system-size: SYSTEM has 201 lines, over 200"]
    );
}

// spec(ap lint): | `skill-size` | A skill's `SKILL.md` has more than 500 lines | [The Agent Skills specification](https://agentskills.io/specification): "Keep your main `SKILL.md` under 500 lines" |
// spec(ap lint): `<line>` is the line of the instruction that brought in what the finding is about.
// spec(ap lint): `ap lint` reads the Agentfile and `Agentfile.lock`, each `SYSTEM` and `PROMPT` value and the file that a bare path names, and each `SKILL`, `PLUGIN`, and `MCP` source, as `ap build` reads them.
#[test]
fn skill_size_flags_a_skill_md_of_more_than_500_lines() {
    let scratch = Scratch::new("skill-size");
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\nSYSTEM Be brief.\nSKILL ./skills\nPLUGIN ./tools\n",
        ),
        (
            "skills/report/SKILL.md",
            &skill_md("report", &numbered("R", 497)),
        ),
        (
            "skills/notes/SKILL.md",
            &skill_md("notes", &numbered("N", 496)),
        ),
        (
            "tools/.claude-plugin/plugin.json",
            "{\"name\": \"tools\"}\n",
        ),
        (
            "tools/skills/deploy/SKILL.md",
            &skill_md("deploy", &numbered("D", 497)),
        ),
    ]);
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [
            "Agentfile:3: warning: skill-size: skill report has 501 lines, over 500",
            "Agentfile:4: warning: skill-size: skill tools:deploy has 501 lines, over 500",
        ]
    );
}

// spec(ap lint): | `duplicate-text` | A paragraph of 20 words or more is twice in the `SYSTEM` text and the skills' bodies | Ours |
// spec(ap lint): A finding about two things has the line of the later one, and its message names the other.
// spec(ap lint): `duplicate-text` and `rule-conflict` read the `SYSTEM` text and the body of each skill that the harness takes, because those can be in one context together.
// spec(ap lint): A message holds names, line numbers, and counts, and never quotes a file's text.
// spec(ap lint): For `duplicate-text`, a paragraph is a run of lines that aren't blank, and a word is a run of characters between whitespace.
// spec(ap lint): Two paragraphs are the same when they have the same words in the same order, however their lines wrap.
#[test]
fn duplicate_text_flags_a_paragraph_of_20_words_twice() {
    let scratch = Scratch::new("duplicate-text");
    let twenty = paragraph("word", 20);
    let wrapped = twenty.replacen(' ', "\n", 1).replacen(' ', "\u{a0}", 1);
    let nineteen = paragraph("short", 19);
    let changed = twenty.replace("word7", "other7");
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\nSYSTEM ./system.md\nSKILL ./skills\n",
        ),
        (
            "system.md",
            &format!("# Rules\n\n{wrapped}\n\n{nineteen}\n"),
        ),
        (
            "skills/review/SKILL.md",
            &skill_md("review", &format!("# Review\n\n{twenty}\n")),
        ),
        (
            "skills/notes/SKILL.md",
            &skill_md("notes", &format!("{nineteen}\n\n{changed}\n")),
        ),
    ]);
    let output = scratch.ap(&["lint"]);
    assert_eq!(
        printed(&output, 0),
        [
            "Agentfile:3: warning: duplicate-text: line 7 of skill review repeats lines 3 to 4 of ./system.md"
        ]
    );
    for seed in ["word", "short", "other"] {
        assert!(!stderr(&output).contains(seed), "{output:?}");
    }
}

// spec(ap lint): A rule's message names what its finding is about: the `SYSTEM` text, a skill, or lines of a file, such as a `SYSTEM` file.
// spec(ap lint): Every finding of a rule is a warning, and its message starts with the rule's name and a colon.
// spec(ap lint): Findings come in the order of their lines, then of their messages, so two runs print the same bytes.
// spec(ap lint): Without `--cost`, `ap lint` prints only its findings.
// spec(ap lint): `ap lint` exits 0 when it found no error, and 1 when it found one, so warnings alone leave it at 0.
#[test]
fn findings_come_by_line_then_message_and_warnings_alone_exit_0() {
    let scratch = Scratch::new("order");
    let twenty = paragraph("word", 20);
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\nSKILL ./skills\nSYSTEM ./system.md\n",
        ),
        (
            "system.md",
            &format!("{twenty}\n\n{}\n{twenty}\n", numbered("Line", 200)),
        ),
        (
            "skills/zeta/SKILL.md",
            &skill_md("zeta", &numbered("Z", 497)),
        ),
        (
            "skills/alpha/SKILL.md",
            &skill_md("alpha", &numbered("A", 497)),
        ),
    ]);
    let first = scratch.ap(&["lint"]);
    assert_eq!(
        printed(&first, 0),
        [
            "Agentfile:2: warning: skill-size: skill alpha has 501 lines, over 500",
            "Agentfile:2: warning: skill-size: skill zeta has 501 lines, over 500",
            "Agentfile:3: warning: duplicate-text: line 204 of ./system.md repeats line 1",
            "Agentfile:3: warning: system-size: SYSTEM has 204 lines, over 200",
        ]
    );
    let second = scratch.ap(&["lint"]);
    assert_eq!(first.stderr, second.stderr);
}

// spec(ap lint): `ap lint --strict` prints the same lines, and exits 1 when it printed any.
// spec(ap lint): Without `--cost`, `ap lint` prints only its findings.
#[test]
fn strict_prints_the_same_lines_and_exits_1_when_it_printed_any() {
    let scratch = Scratch::new("strict");
    scratch.write(&[
        ("Agentfile", "AGENT claude\nSYSTEM ./system.md\n"),
        ("system.md", &numbered("Line", 201)),
    ]);
    let plain = scratch.ap(&["lint"]);
    let strict = scratch.ap(&["lint", "--strict"]);
    assert_eq!(printed(&plain, 0).len(), 1);
    assert_eq!(printed(&strict, 1), printed(&plain, 0));

    // A `not checked` warning alone fails it too.
    scratch.write(&[(
        "Agentfile",
        "AGENT claude\nSKILL skillful/skills/alpha@main\n",
    )]);
    let unread = [
        "Agentfile:2: warning: not checked: Agentfile.lock doesn't pin \
         https://github.com/skillful/skills@main. Run `ap build` to fetch it",
    ];
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), unread);
    assert_eq!(printed(&scratch.ap(&["lint", "--strict"]), 1), unread);

    // With nothing to find, neither prints anything.
    scratch.write(&[("Agentfile", "AGENT claude\nSYSTEM ./system.md\n")]);
    scratch.write(&[("system.md", &numbered("Line", 200))]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());
    assert_eq!(
        printed(&scratch.ap(&["lint", "--strict"]), 0),
        Vec::<String>::new()
    );
}

// spec(ap lint): A missing Agentfile, or one that `ap fmt` can't read because of an error in it, gets what `ap fmt` prints for it, and `ap lint` exits 1 without running a rule.
#[test]
fn a_missing_or_broken_agentfile_gets_what_fmt_prints_and_no_rule_runs() {
    let scratch = Scratch::new("broken");
    for args in [["lint"], ["fmt"]] {
        let output = scratch.ap(&args);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(
            lines(&output),
            ["ap: no Agentfile in the current directory"]
        );
    }
    scratch.write(&[
        ("Agentfile", "AGENT claude\nSYSTEM ./system.md\nBOGUS x\n"),
        ("system.md", &numbered("Line", 201)),
    ]);
    let lint = scratch.ap(&["lint"]);
    let fmt = scratch.ap(&["fmt", "--check"]);
    assert_eq!(fmt.status.code(), Some(1), "{fmt:?}");
    assert_eq!(printed(&lint, 1), lines(&fmt));
    assert!(!stderr(&lint).contains("system-size"), "{lint:?}");

    // An error that only the harness's adapter finds. `ap lint` prints it
    // without looking for the store, which `HOME` gives no place here.
    scratch.write(&[("Agentfile", "AGENT claude\nENV HOME /tmp\n")]);
    let fmt = scratch.ap(&["fmt", "--check"]);
    assert!(stderr(&fmt).starts_with("Agentfile:2: "), "{fmt:?}");
    let lint = scratch
        .command(&scratch.agent(), &["lint"])
        .env("HOME", "home")
        .output()
        .unwrap();
    assert_eq!(printed(&lint, 1), lines(&fmt));
}

// spec(ap lint): A warning reads `<file>:<line>: warning: <message>`, and an error about a line reads `<file>:<line>: <message>`, as `ap build` prints them.
// spec(ap lint): It prints an error in the Agentfile as `ap fmt` prints it, and one in an extension's file, such as a `SKILL.md` that breaks its format, as `ap build` words it.
// spec(ap lint): `ap lint` prints an error only when the error stops it from reading what a rule needs.
// spec(ap lint): `ap lint` exits 0 when it found no error, and 1 when it found one, so warnings alone leave it at 0.
#[test]
fn an_error_that_stops_a_rule_is_printed_as_fmt_and_build_print_it() {
    let scratch = Scratch::new("errors");
    // A `REPO` with a local source fails `ap build`, but no rule reads it.
    scratch.write(&[
        (
            "Agentfile",
            "AGENT codex:0.171.0\nSYSTEM ./system.md\nSKILL ./broken\nREPO ./code\n",
        ),
        ("system.md", &numbered("Line", 201)),
        ("broken/SKILL.md", "# No front matter\n"),
        ("code/README.md", "code\n"),
    ]);
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    let built = lines(&build);
    assert_eq!(built.len(), 2, "{built:?}");
    assert!(built[0].starts_with("Agentfile:3: "), "{built:?}");
    assert!(built[1].starts_with("Agentfile:4: "), "{built:?}");
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 1),
        [
            "Agentfile:2: warning: system-size: SYSTEM has 201 lines, over 200",
            built[0].as_str(),
        ]
    );

    // An error in the Agentfile is as `ap fmt` prints it.
    scratch.write(&[("Agentfile", "AGENT claude\nSYSTEM\n")]);
    let fmt = scratch.ap(&["fmt", "--check"]);
    assert_eq!(fmt.status.code(), Some(1), "{fmt:?}");
    assert!(stderr(&fmt).starts_with("Agentfile:2: "), "{fmt:?}");
    assert_eq!(printed(&scratch.ap(&["lint"]), 1), lines(&fmt));

    // Two `REPO`s that clone into one directory have one error, as in `ap
    // build`.
    scratch.write(&[(
        "Agentfile",
        "AGENT claude\nREPO https://localhost:1/a/tools\nREPO https://localhost:1/b/tools\n",
    )]);
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    assert_eq!(lines(&build).len(), 1, "{build:?}");
    assert_eq!(printed(&scratch.ap(&["lint"]), 1), lines(&build));

    // An Agentfile with an error gets each of its errors, whatever a rule
    // reads, here the name of `ap`'s own server too.
    scratch.write(&[(
        "Agentfile",
        "AGENT claude\nADD ./a /etc\nMCP ap https://localhost:1/mcp\n",
    )]);
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    let built = lines(&build);
    assert_eq!(built.len(), 2, "{built:?}");
    assert_eq!(printed(&scratch.ap(&["lint"]), 1), built);
}

// spec(ap lint): `ap lint` prints none of `ap build`'s warnings, and no rule flags what `ap build` reports, such as a name used twice, or a component that the harness doesn't take.
#[test]
fn lint_prints_none_of_what_build_reports() {
    let scratch = Scratch::new("build-reports");
    // Claude Code doesn't take a skill named `synced`, and two lines bring
    // in the skill `review`, whose body would otherwise repeat.
    let body = format!("{}\n", paragraph("review", 20));
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\nSKILL ./kept\nSKILL ./one\nSKILL ./two\n",
        ),
        (
            "kept/synced/SKILL.md",
            &skill_md("synced", &numbered("S", 600)),
        ),
        ("one/review/SKILL.md", &skill_md("review", &body)),
        ("two/review/SKILL.md", &skill_md("review", &body)),
    ]);
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    assert!(
        stderr(&build).contains("Agentfile:4: a skill named `review` comes from line 3 too"),
        "{build:?}"
    );
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());

    // Alone, the skill that Claude Code doesn't take is a warning of `ap
    // build`'s, and not a rule's finding.
    scratch.write(&[("Agentfile", "AGENT claude\nSKILL ./kept\n")]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());

    // So is a subagent's tool that Antigravity doesn't have.
    scratch.write(&[
        ("Agentfile", "AGENT antigravity\nPLUGIN ./tools\n"),
        ("tools/.claude-plugin/plugin.json", "{\"name\":\"tools\"}\n"),
        (
            "tools/agents/plan.md",
            "---\ndescription: Plans.\ntools: TodoWrite\n---\nPlan.\n",
        ),
    ]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());
}

// spec(ap lint): It reads a remote source at the commit that `Agentfile.lock` records, from the download cache, where `ap build` keeps what it fetched.
// spec(ap lint): What `ap lint` can't read as above gets a warning whose message starts with `not checked:` and says why.
// spec(ap lint): A `not checked` warning names `ap build` when a build would supply what is missing.
#[test]
fn a_remote_source_is_read_from_the_download_cache_at_the_locked_commit() {
    let scratch = Scratch::new("remote");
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
    let gone = "5f0c6e1b2a3d4c5b6a7f8e9d0c1b2a3f4e5d6c7b";
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\nSKILL skillful/skills/report@main\nSKILL skillful/other/x@main\n\
             SKILL skillful/gone/y@main\n",
        ),
        (
            "Agentfile.lock",
            &format!(
                "SOURCE {url} main refs/heads/main {}\n\
                 SOURCE https://github.com/skillful/gone main refs/heads/main {gone}\n",
                commits[0]
            ),
        ),
    ]);
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [
            "Agentfile:2: warning: skill-size: skill report has 501 lines, over 500".to_string(),
            "Agentfile:3: warning: not checked: Agentfile.lock doesn't pin \
             https://github.com/skillful/other@main. Run `ap build` to fetch it"
                .to_string(),
            format!(
                "Agentfile:4: warning: not checked: the download cache doesn't hold \
                 https://github.com/skillful/gone at {gone}. Run `ap build` to fetch it"
            ),
        ]
    );
}

/// A remote `PLUGIN` is read as a remote `SKILL` is. One of its files that is
/// past the size is named by its path in the repository.
// spec(ap lint): It reads a remote source at the commit that `Agentfile.lock` records, from the download cache, where `ap build` keeps what it fetched.
// spec(ap lint): What `ap lint` can't read as above gets a warning whose message starts with `not checked:` and says why.
// spec(ap lint): | A `SKILL.md` | One finding of `skill-size`, which says that the file is past the size, and no other rule reads that skill |
// spec(ap lint): | Any other file | A `not checked` warning |
#[test]
fn a_remote_plugin_is_read_from_the_download_cache_at_the_locked_commit() {
    let scratch = Scratch::new("remote-plugin");
    let long = skill_md("report", &numbered("R", 497));
    let short = skill_md("report", "Report it.\n");
    let huge = padded(skill_md("huge", "Too big.\n"), MAX_FILE + 1);
    let url = "https://github.com/plugged/tools";
    let report = "tools/skills/report/SKILL.md";
    let commits = cached(
        &scratch,
        url,
        &[
            &[(report, &long), ("tools/skills/huge/SKILL.md", &huge)],
            &[(report, &short)],
        ],
        false,
    );
    let big_url = "https://github.com/plugged/big";
    let big = padded("Say hello.\n".to_string(), MAX_FILE + 1);
    let big = cached(&scratch, big_url, &[&[("x/commands/big.md", &big)]], false);
    let private_url = "https://github.com/plugged/private";
    let private = cached(&scratch, private_url, &[&[(report, &long)]], true);
    let gone = "5f0c6e1b2a3d4c5b6a7f8e9d0c1b2a3f4e5d6c7b";
    scratch.write(&[
        (
            "Agentfile",
            "AGENT opencode\nPLUGIN plugged/tools/tools@main\nPLUGIN plugged/big/x@main\n\
             PLUGIN plugged/private/tools@main\nPLUGIN plugged/other/x@main\n\
             PLUGIN plugged/gone/y@main\n",
        ),
        (
            "Agentfile.lock",
            &format!(
                "SOURCE {url} main refs/heads/main {}\n\
                 SOURCE {big_url} main refs/heads/main {}\n\
                 SOURCE {private_url} main refs/heads/main {} credentials\n\
                 SOURCE https://github.com/plugged/gone main refs/heads/main {gone}\n",
                commits[0], big[0], private[0]
            ),
        ),
    ]);
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [
            "Agentfile:2: warning: skill-size: skill report has 501 lines, over 500".to_string(),
            "Agentfile:2: warning: skill-size: the SKILL.md of skill huge is over 1 MiB, the \
             most that `ap lint` reads"
                .to_string(),
            format!(
                "Agentfile:3: warning: not checked: x/commands/big.md in {big_url} is over 1 MiB, \
                 the most that `ap lint` reads"
            ),
            format!(
                "Agentfile:4: warning: not checked: {private_url} needs your git credentials, and \
                 the Agentfile's approval doesn't cover them. Run `ap build` to approve them"
            ),
            "Agentfile:5: warning: not checked: Agentfile.lock doesn't pin \
             https://github.com/plugged/other@main. Run `ap build` to fetch it"
                .to_string(),
            format!(
                "Agentfile:6: warning: not checked: the download cache doesn't hold \
                 https://github.com/plugged/gone at {gone}. Run `ap build` to fetch it"
            ),
        ]
    );
}

/// The servers of a remote `MCP` are read as its commit in the lockfile has
/// them, for `ap lint --cost` and for what `ap check` says a build would.
// spec(ap lint): It reads a remote source at the commit that `Agentfile.lock` records, from the download cache, where `ap build` keeps what it fetched.
// spec(ap lint): What `ap lint` can't read as above gets a warning whose message starts with `not checked:` and says why.
// spec(ap lint): | Any other file | A `not checked` warning |
// spec(ap lint): A source that is not checked has a row that says so, beside its `not checked` warning.
// spec(ap check): Except as this section says, `ap check` does as [ap lint](#ap-lint) does: what it reads and can't read, how it prints and orders what a part finds, when it exits 1, and what `dir`, `--strict`, and a missing or unreadable Agentfile do.
#[test]
fn a_remote_mcp_source_is_read_from_the_download_cache_at_the_locked_commit() {
    let scratch = Scratch::new("remote-mcp");
    let file = "servers/.mcp.json";
    let url = "https://github.com/served/tools";
    let locked = r#"{"mcpServers":{"locked":{"type":"sse","url":"https://a.example.com"}}}"#;
    let later = r#"{"mcpServers":{"later":{"command":"later"}}}"#;
    let commits = cached(&scratch, url, &[&[(file, locked)], &[(file, later)]], false);
    let big_url = "https://github.com/served/big";
    let big = padded("{".to_string(), MAX_FILE + 1);
    let big = cached(&scratch, big_url, &[&[("x/.mcp.json", &big)]], false);
    let private_url = "https://github.com/served/private";
    let private = cached(&scratch, private_url, &[&[(file, later)]], true);
    let gone = "5f0c6e1b2a3d4c5b6a7f8e9d0c1b2a3f4e5d6c7b";
    let lines_of = |agent: &str| {
        format!(
            "AGENT {agent}\nMCP served/tools/servers@main\nMCP served/big/x@main\n\
             MCP served/private/servers@main\nMCP served/other/x@main\nMCP served/gone/y@main\n"
        )
    };
    let lock = format!(
        "LOCK 1\n\
         SOURCE {url} main refs/heads/main {}\n\
         SOURCE {big_url} main refs/heads/main {}\n\
         SOURCE {private_url} main refs/heads/main {} credentials\n\
         SOURCE https://github.com/served/gone main refs/heads/main {gone}\n",
        commits[0], big[0], private[0]
    );
    scratch.write(&[
        ("Agentfile", &lines_of("claude")),
        ("Agentfile.lock", &lock),
    ]);
    let unread = [
        format!(
            "Agentfile:3: warning: not checked: x/.mcp.json in {big_url} is over 1 MiB, the most \
             that `ap lint` reads"
        ),
        format!(
            "Agentfile:4: warning: not checked: {private_url} needs your git credentials, and the \
             Agentfile's approval doesn't cover them. Run `ap build` to approve them"
        ),
        "Agentfile:5: warning: not checked: Agentfile.lock doesn't pin \
         https://github.com/served/other@main. Run `ap build` to fetch it"
            .to_string(),
        format!(
            "Agentfile:6: warning: not checked: the download cache doesn't hold \
             https://github.com/served/gone at {gone}. Run `ap build` to fetch it"
        ),
    ];
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), unread);

    let output = scratch.ap(&["lint", "--cost"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(lines(&output), unread);
    let rows = stdout_lines(&output);
    let what: Vec<&str> = (rows.iter().map(|row| parse_cost_row(row).3))
        .filter(|what| what.starts_with("MCP "))
        .collect();
    assert_eq!(
        what,
        [
            "MCP locked, tools not counted",
            "MCP https://github.com/served/big/x@main, not checked",
            "MCP https://github.com/served/private/servers@main, not checked",
            "MCP https://github.com/served/other/x@main, not checked",
            "MCP https://github.com/served/gone/y@main, not checked",
        ]
    );

    // Codex has no `sse`, which only the locked commit's server uses.
    scratch.write(&[("Agentfile", &lines_of("codex"))]);
    let checked = printed(&scratch.ap(&["check"]), 0);
    let (found, rest): (Vec<_>, Vec<_>) =
        (checked.into_iter()).partition(|line| line.starts_with("Agentfile:2: "));
    assert_eq!(rest, unread);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("`locked`"), "{found:?}");
}

/// Another repository that a marketplace's entry names is read as one that a
/// `PLUGIN` names, whether the marketplace is remote or local.
// spec(ap lint): What `ap lint` can't read as above gets a warning whose message starts with `not checked:` and says why.
#[test]
fn another_repository_that_a_marketplace_names_is_read_from_the_download_cache() {
    let scratch = Scratch::new("elsewhere");
    let long = skill_md("report", &numbered("R", 497));
    let report = "tools/skills/report/SKILL.md";
    let tools_url = "https://github.com/plugged/tools";
    let tools = cached(&scratch, tools_url, &[&[(report, &long)]], false);
    let private_url = "https://github.com/plugged/private";
    let private = cached(&scratch, private_url, &[&[(report, &long)]], true);
    let entry = |name: &str| {
        format!(
            r#"{{"name":"{name}","source":{{"source":"git-subdir","url":"plugged/{name}","path":"tools"}}}}"#
        )
    };
    let entries = ["tools", "private", "other"].map(entry).join(",");
    let marketplace = format!(r#"{{"name":"m","plugins":[{entries}]}}"#);
    let file = ".claude-plugin/marketplace.json";
    let url = "https://github.com/plugged/market";
    let market = cached(&scratch, url, &[&[(file, &marketplace)]], false);
    scratch.write(&[
        (&format!("market/{file}"), &marketplace),
        (
            "Agentfile",
            "AGENT claude\nPLUGIN plugged/market tools\nPLUGIN ./market private\n\
             PLUGIN ./market other\n",
        ),
        (
            "Agentfile.lock",
            &format!(
                "SOURCE {url} HEAD refs/heads/main {}\n\
                 SOURCE {tools_url} HEAD refs/heads/main {}\n\
                 SOURCE {private_url} HEAD refs/heads/main {} credentials\n",
                market[0], tools[0], private[0]
            ),
        ),
    ]);
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [
            "Agentfile:2: warning: skill-size: skill tools:report has 501 lines, over 500"
                .to_string(),
            format!(
                "Agentfile:3: warning: not checked: {private_url} needs your git credentials, and \
                 the Agentfile's approval doesn't cover them. Run `ap build` to approve them"
            ),
            "Agentfile:4: warning: not checked: Agentfile.lock doesn't pin \
             https://github.com/plugged/other. Run `ap build` to fetch it"
                .to_string(),
        ]
    );
}

// spec(ap lint): One thing gets one `not checked` warning, however many rules needed it.
#[test]
fn one_source_gets_one_not_checked_warning() {
    let scratch = Scratch::new("once");
    scratch.write(&[(
        "Agentfile",
        "AGENT claude\nSKILL skillful/skills/alpha@main\nSKILL skillful/skills/beta@main\n",
    )]);
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [
            "Agentfile:2: warning: not checked: Agentfile.lock doesn't pin \
             https://github.com/skillful/skills@main. Run `ap build` to fetch it"
        ]
    );
}

// spec(ap lint): It reads a host path outside the build context only when the Agentfile's stored approval covers it, and a source that needs your git credentials only when that approval covers them.
// spec(ap lint): What `ap lint` can't read as above gets a warning whose message starts with `not checked:` and says why.
#[test]
fn outside_the_build_context_lint_reads_only_what_you_approved() {
    let scratch = Scratch::new("approved");
    let outside = scratch.root.join("outside.md");
    fs::write(&outside, numbered("Line", 201)).unwrap();
    let url = "https://github.com/skillful/private";
    let long = skill_md("report", &numbered("R", 497));
    let commits = cached(&scratch, url, &[&[("report/SKILL.md", &long)]], true);
    let o = outside.display();
    scratch.write(&[
        (
            "Agentfile",
            &format!("AGENT claude\nSYSTEM {o}\nSKILL skillful/private/report@main\n"),
        ),
        (
            "Agentfile.lock",
            &format!(
                "SOURCE {url} main refs/heads/main {} credentials\n",
                commits[0]
            ),
        ),
    ]);
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [
            format!(
                "Agentfile:2: warning: not checked: {o} is outside the build context, and the \
                 Agentfile's approval doesn't cover it. Run `ap build` to approve it"
            ),
            format!(
                "Agentfile:3: warning: not checked: {url} needs your git credentials, and the \
                 Agentfile's approval doesn't cover them. Run `ap build` to approve them"
            ),
        ]
    );

    let grants = format!("PATH {o}\nCREDENTIALS {url}\nNETWORK +\nPOLICY +\n");
    let grants = agentfile::Grants::from_str(&grants).unwrap();
    let agentfile = scratch.agent().join("Agentfile");
    scratch.approvals().put(&agentfile, &grants).unwrap();
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [
            "Agentfile:2: warning: system-size: SYSTEM has 201 lines, over 200",
            "Agentfile:3: warning: skill-size: skill report has 501 lines, over 500",
        ]
    );
}

// spec(ap lint): | A `SYSTEM` file | One finding of `system-size`, which says that the file is past the size, and no other rule reads the `SYSTEM` text |
// spec(ap lint): | A `SKILL.md` | One finding of `skill-size`, which says that the file is past the size, and no other rule reads that skill |
// spec(ap lint): It reads each file only up to 1 MiB.
#[test]
fn a_file_past_the_size_gets_its_size_finding_and_no_other() {
    let scratch = Scratch::new("past");
    let twenty = paragraph("word", 20);
    let repeated = format!("{twenty}\n\n{twenty}\n\n");
    // Each of these repeats its paragraph, and is one byte past the size.
    let big = padded(repeated.clone(), MAX_FILE + 1);
    let big_skill = padded(skill_md("big", &repeated), MAX_FILE + 1);
    // A `SKILL.md` at the size is read.
    let at = padded(skill_md("at", &repeated), MAX_FILE);
    scratch.write(&[
        (
            "Agentfile",
            "AGENT codex\nSYSTEM ./big.md\nSYSTEM ./small.md\nSKILL ./skills\nSKILL ./read\n",
        ),
        ("big.md", &big),
        ("small.md", &format!("{twenty}\n")),
        ("skills/big/SKILL.md", &big_skill),
        (
            "skills/other/SKILL.md",
            &skill_md("other", &format!("{twenty}\n")),
        ),
        ("read/at/SKILL.md", &at),
    ]);
    // Neither `./small.md` nor skill `big` is the first place of the
    // paragraph, because no rule reads them.
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [
            "Agentfile:2: warning: system-size: ./big.md is over 1 MiB, the most that `ap lint` reads",
            "Agentfile:4: warning: skill-size: the SKILL.md of skill big is over 1 MiB, the most that `ap lint` reads",
            "Agentfile:5: warning: duplicate-text: line 5 of skill at repeats line 5 of skill other",
            "Agentfile:5: warning: duplicate-text: line 7 of skill at repeats line 5 of skill other",
        ]
    );
}

/// A command's or a subagent's file can be a `SKILL.md` too. The `huge` ones name
/// a tool of no server and share the name of a small one, and `ap check` says
/// nothing of either, as of any other file past the size.
// spec(ap lint): | A `SKILL.md` | One finding of `skill-size`, which says that the file is past the size, and no other rule reads that skill |
// spec(ap lint): A command or a subagent that the harness takes gets the `skill-size` finding for a `SKILL.md` past that size too, which names it, even when the harness never loads it.
// spec(ap lint): A part with a file past the size that `ap lint` reads has a row that says so, with `-` for its counts.
// spec(ap check): A file past the size that `ap lint` reads gets what `ap lint` gives it, and no contract finding, except `ap build`'s warning of a skill that the harness never loads because its `SKILL.md` is too long.
#[test]
fn a_command_or_subagent_in_a_skill_md_past_the_size_gets_its_size_finding_and_no_other() {
    let scratch = Scratch::new("past-parts");
    let of = |field: &str, name: &str, len: usize| {
        let front = format!("---\nname: {name}\ndescription: d\n{field}: mcp__gone__{name}\n---\n");
        padded(front, len)
    };
    let command = |name: &str, len: usize| of("allowed-tools", name, len);
    // Filled out with another character, so that git doesn't pack it as a delta
    // of a larger file, which #2390 is about.
    let fits = command("fits", MAX_FILE).replace('#', "=");
    let files = [
        (".claude-plugin/plugin.json", "{\"name\":\"tools\"}\n"),
        ("commands/fits/SKILL.md", &fits),
        ("commands/huge/SKILL.md", &command("huge", MAX_FILE + 1)),
        ("skills/huge/SKILL.md", &skill_md("huge", "Small.\n")),
        ("agents/SKILL.md", &of("tools", "giant", MAX_FILE + 1)),
        (
            "agents/small.md",
            "---\nname: giant\ndescription: d\n---\nSmall.\n",
        ),
    ];
    for (path, text) in files {
        scratch.write(&[(&format!("tools/{path}"), text)]);
    }
    let url = "https://github.com/plugged/tools";
    let commits = cached(&scratch, url, &[&files], false);
    let lock = format!("LOCK 1\nSOURCE {url} main refs/heads/main {}\n", commits[0]);
    scratch.write(&[("Agentfile.lock", &lock)]);
    let past = |what: &str| {
        format!(
            "Agentfile:3: warning: skill-size: the SKILL.md of {what} is over 1 MiB, the most \
             that `ap lint` reads"
        )
    };
    // Antigravity takes only the subagent, and Codex neither.
    for (harness, parts) in [
        (
            "claude",
            &["command tools:huge", "subagent tools:giant"][..],
        ),
        ("opencode", &["command tools/huge", "subagent tools/giant"]),
        ("antigravity", &["subagent giant"]),
        ("codex", &[]),
    ] {
        let found: Vec<String> = parts.iter().map(|what| past(what)).collect();
        for source in ["./tools", "plugged/tools@main"] {
            let agentfile = format!("AGENT {harness}\nOS minimal\nPLUGIN {source}\n");
            scratch.write(&[("Agentfile", &agentfile)]);
            assert_eq!(printed(&scratch.ap(&["lint"]), 0), found, "{agentfile}");
            let strict = i32::from(!found.is_empty());
            let output = scratch.ap(&["lint", "--strict"]);
            assert_eq!(printed(&output, strict), found, "{agentfile}");

            let check = printed(&scratch.ap(&["check"]), 0);
            assert!(check.starts_with(&found), "{agentfile}{check:?}");
            let contract = check[found.len()..].join("\n");
            // It still checks the command at the size.
            let takes_commands = matches!(harness, "claude" | "opencode");
            let fits = contract.contains("commands/fits/SKILL.md");
            assert_eq!(fits, takes_commands, "{agentfile}{contract}");
            for what in ["/huge/", "agents/SKILL.md", "two components"] {
                assert!(!contract.contains(what), "{agentfile}{contract}");
            }

            // `giant` keeps its row beside that of the one past the size.
            if harness == "claude" {
                let output = scratch.ap(&["lint", "--cost"]);
                assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
                let table = stdout_lines(&output);
                let rows = table[1..table.len() - 1].iter();
                let giants: Vec<&str> = rows
                    .map(|row| parse_cost_row(row).3)
                    .filter(|what| what.contains("giant"))
                    .collect();
                let past = "subagent tools:giant, over 1 MiB";
                assert_eq!(giants, ["subagent tools:giant", past], "{agentfile}");
            }
        }
    }
}

/// Claude Code loads a `SKILL.md` of up to 1,000,000 bytes from `SKILL`, and of
/// up to 1 MiB from a plugin. The skills at each limit show that the rules read
/// what the harness loads, and each longer one breaks the same rules.
// spec(ap lint): A skill that the harness never loads because its `SKILL.md` is too long gets no finding, even past that size, because `ap build` reports it.
// spec(ap lint): The table has a row for each part that the harness takes, in the order of their lines, then of their names: the `SYSTEM` text, a `PROMPT`, each skill, command, and subagent, and each MCP server.
#[test]
fn a_skill_too_long_for_claude_code_gets_no_finding() {
    let scratch = Scratch::new("never-loaded");
    let body = format!("Use tabs.\nNever use tabs.\n{}", numbered("L", 497));
    let of = |name: &str, len: usize| padded(skill_md(name, &body), len);
    let skills = [
        ("fits", of("fits", 1_000_000)),
        ("long", of("long", 1_000_001)),
        ("longer", of("longer", MAX_FILE + 1)),
    ];
    let in_plugin = [
        ("fits", of("fits", MAX_FILE)),
        ("long", of("long", MAX_FILE + 1)),
    ];
    let mut files = vec![(
        "tools/.claude-plugin/plugin.json".to_string(),
        "{\"name\":\"tools\"}\n",
    )];
    for (name, text) in &skills {
        files.push((format!("skills/{name}/SKILL.md"), text));
    }
    for (name, text) in &in_plugin {
        files.push((format!("tools/skills/{name}/SKILL.md"), text));
    }
    let files: Vec<(&str, &str)> = (files.iter())
        .map(|(path, text)| (path.as_str(), *text))
        .collect();
    scratch.write(&files);
    let url = "https://github.com/skillful/long";
    let commit = &cached(&scratch, url, &[&files[..]], false)[0];
    let lock = format!("LOCK 1\nSOURCE {url} main refs/heads/main {commit}\n");
    scratch.write(&[("Agentfile.lock", &lock)]);

    for (line, name) in [
        ("SKILL ./skills", "fits"),
        ("SKILL skillful/long/skills@main", "fits"),
        ("PLUGIN ./tools", "tools:fits"),
        ("PLUGIN skillful/long/tools@main", "tools:fits"),
    ] {
        scratch.write(&[("Agentfile", &format!("AGENT claude\nOS minimal\n{line}\n"))]);
        let found = printed(&scratch.ap(&["lint"]), 0);
        assert!(!found.is_empty(), "{line}");
        for finding in &found {
            assert!(
                finding.contains(&format!("skill {name} ")),
                "{line}: {found:?}"
            );
        }
        let output = scratch.ap(&["lint", "--cost"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert!(output.stderr.is_empty(), "{}", stderr(&output));
        let cost = stdout_lines(&output);
        let rows: Vec<&str> = (cost[1..cost.len() - 1].iter())
            .map(|row| parse_cost_row(row).3)
            .collect();
        assert_eq!(rows, [format!("skill {name}")], "{line}");
    }
}

// spec(ap lint): It writes nothing, so the directory, `Agentfile.lock`, the store, and the download cache stay as they were.
// spec(ap lint): It never asks for approval, fetches, resolves a ref, starts `git` or a VM, or connects to a host.
#[test]
fn lint_starts_nothing_connects_nowhere_reads_no_secret_and_writes_nothing() {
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
        "AGENT claude\nAUTH key\nSECRET TOKEN visible\nENV REGION $REGION\nSYSTEM ./system.md\n\
         SKILL skillful/skills/report@main\nSKILL https://127.0.0.1:{port}/skills.git\n"
    );
    scratch.write(&[
        ("Agentfile", &agentfile),
        ("system.md", &numbered("Line", 201)),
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
        .command(&scratch.agent(), &["lint"])
        .env("HTTPS_PROXY", &proxy)
        .env("https_proxy", &proxy)
        .env("REGION", "eu")
        .output()
        .unwrap();
    assert_eq!(
        printed(&output, 0),
        [
            "Agentfile:5: warning: system-size: SYSTEM has 201 lines, over 200".to_string(),
            "Agentfile:6: warning: skill-size: skill report has 501 lines, over 500".to_string(),
            format!(
                "Agentfile:7: warning: not checked: Agentfile.lock doesn't pin \
                 https://127.0.0.1:{port}/skills.git. Run `ap build` to fetch it"
            ),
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

// spec(ap lint): | Any other file | A `not checked` warning |
#[test]
fn other_files_past_the_size_get_a_not_checked_warning() {
    // An Agentfile past 1 MiB gets a `not checked` warning and no rule runs.
    let scratch = Scratch::new("past-other");
    let agentfile = "AGENT claude\nSYSTEM ./system.md\n";
    scratch.write(&[
        ("Agentfile", &padded(agentfile.to_string(), MAX_FILE + 1)),
        ("system.md", &numbered("Line", 201)),
    ]);
    let expected = [
        "Agentfile:1: warning: not checked: Agentfile is over 1 MiB, the most that `ap lint` reads",
    ];
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), expected);
    assert_eq!(printed(&scratch.ap(&["lint", "--strict"]), 1), expected);

    // An Agentfile at 1 MiB is read.
    scratch.write(&[("Agentfile", &padded(agentfile.to_string(), MAX_FILE))]);
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        ["Agentfile:2: warning: system-size: SYSTEM has 201 lines, over 200"]
    );

    // `Agentfile.lock`, `PROMPT`, `.mcp.json`, `plugin.json`, and `.gitignore`
    // past 1 MiB each get one `not checked` warning, and no rule reads them.
    let url = "https://github.com/skillful/skills";
    let commits = cached(
        &scratch,
        url,
        &[&[("report/SKILL.md", &skill_md("report", &numbered("R", 497)))]],
        false,
    );
    let lock = format!("SOURCE {url} main refs/heads/main {}\n", commits[0]);
    let agentfile = "\
AGENT claude
PROMPT ./prompt.md
SKILL skillful/skills/report@main
SKILL ./ignored
MCP ./mcp
PLUGIN ./tools
";
    scratch.write(&[
        ("Agentfile", agentfile),
        ("Agentfile.lock", &padded(lock.clone(), MAX_FILE + 1)),
        (
            "prompt.md",
            &padded("Do the work.\n".to_string(), MAX_FILE + 1),
        ),
        (
            "ignored/.gitignore",
            &padded("*.tmp\n".to_string(), MAX_FILE + 1),
        ),
        (
            "ignored/demo/SKILL.md",
            &skill_md("demo", &numbered("D", 497)),
        ),
        (
            "mcp/.mcp.json",
            &padded("{\"mcpServers\":{}}\n".to_string(), MAX_FILE + 1),
        ),
        (
            "tools/.claude-plugin/plugin.json",
            &padded("{\"name\":\"tools\"}\n".to_string(), MAX_FILE + 1),
        ),
        (
            "tools/skills/deploy/SKILL.md",
            &skill_md("deploy", &numbered("P", 497)),
        ),
    ]);
    let agent = scratch.agent();
    let expected = [
        "Agentfile:1: warning: not checked: Agentfile.lock is over 1 MiB, the most that `ap lint` reads, so nothing it pins was read".to_string(),
        "Agentfile:2: warning: not checked: ./prompt.md is over 1 MiB, the most that `ap lint` reads".to_string(),
        format!(
            "Agentfile:4: warning: not checked: {} is over 1 MiB, the most that `ap lint` reads",
            agent.join("ignored/.gitignore").display()
        ),
        format!(
            "Agentfile:5: warning: not checked: {} is over 1 MiB, the most that `ap lint` reads",
            agent.join("mcp/.mcp.json").display()
        ),
        format!(
            "Agentfile:6: warning: not checked: {} is over 1 MiB, the most that `ap lint` reads",
            agent.join("tools/.claude-plugin/plugin.json").display()
        ),
    ];
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), expected);
    assert_eq!(printed(&scratch.ap(&["lint", "--strict"]), 1), expected);

    // At 1 MiB, `Agentfile.lock` and `PROMPT` are read.
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\nPROMPT ./prompt.md\nSKILL skillful/skills/report@main\n",
        ),
        ("Agentfile.lock", &padded(lock, MAX_FILE)),
        ("prompt.md", &padded("Do the work.\n".to_string(), MAX_FILE)),
    ]);
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        ["Agentfile:3: warning: skill-size: skill report has 501 lines, over 500"]
    );
}

// spec(ap lint): It reads each file only up to 1 MiB.
#[cfg(target_os = "linux")]
#[test]
fn lint_stops_at_the_fixed_size_for_local_and_cached_sources() {
    let mem = 256 << 20;
    // No layer holds a file this large, and `ap lint` makes no layer.
    let huge = 4 << 30;
    let run = |scratch: &Scratch| {
        let mut command = scratch.command(&scratch.agent(), &["lint"]);
        common::repo::limit_memory(&mut command, mem);
        command.output().unwrap()
    };

    // A 4 GiB sparse Agentfile stops at 1 MiB.
    let scratch = Scratch::new("sparse-agentfile");
    common::sparse(&scratch.agent().join("Agentfile"), b"AGENT claude\n", huge);
    assert_eq!(
        printed(&run(&scratch), 0),
        [
            "Agentfile:1: warning: not checked: Agentfile is over 1 MiB, the most that `ap lint` reads"
        ]
    );

    // Local sources with 4 GiB sparse files (SYSTEM, PROMPT, SKILL.md,
    // .gitignore, .mcp.json, plugin.json, non-checked assets, and ADD) all
    // stay well within 256 MiB.
    let scratch = Scratch::new("sparse-local");
    let agentfile = "\
AGENT codex
SYSTEM ./big.md
PROMPT ./prompt.md
ADD ./added /opt/added
SKILL ./skills
SKILL ./ignored
MCP ./mcp-big
MCP ./mcp-ok
PLUGIN ./plugin-big
PLUGIN ./plugin-ok
";
    scratch.write(&[
        ("Agentfile", agentfile),
        (
            "skills/good/SKILL.md",
            &skill_md("good", &numbered("G", 497)),
        ),
        (
            "ignored/demo/SKILL.md",
            &skill_md("demo", &numbered("D", 497)),
        ),
        ("mcp-ok/.mcp.json", "{\"mcpServers\":{}}\n"),
        (
            "plugin-ok/.claude-plugin/plugin.json",
            "{\"name\":\"plugin-ok\"}\n",
        ),
        (
            "plugin-ok/skills/deploy/SKILL.md",
            &skill_md("deploy", &numbered("P", 497)),
        ),
    ]);
    let agent = scratch.agent();
    common::sparse(&agent.join("Agentfile.lock"), b"# lock\n", huge);
    common::sparse(&agent.join("big.md"), b"Be brief.\n", huge);
    common::sparse(&agent.join("prompt.md"), b"Go.\n", huge);
    common::sparse(&agent.join("added/huge.bin"), b"", huge - 1);
    common::sparse(
        &agent.join("skills/big/SKILL.md"),
        skill_md("big", "Big skill.\n").as_bytes(),
        huge,
    );
    common::sparse(&agent.join("skills/good/assets/huge.bin"), b"", huge);
    common::sparse(&agent.join("ignored/.gitignore"), b"*.tmp\n", huge);
    common::sparse(&agent.join("mcp-big/.mcp.json"), b"{", huge);
    common::sparse(&agent.join("mcp-ok/server.bin"), b"", huge);
    common::sparse(
        &agent.join("plugin-big/.claude-plugin/plugin.json"),
        b"{",
        huge,
    );
    common::sparse(&agent.join("plugin-ok/assets/huge.bin"), b"", huge);

    assert_eq!(
        printed(&run(&scratch), 0),
        [
            "Agentfile:1: warning: not checked: Agentfile.lock is over 1 MiB, the most that `ap lint` reads, so nothing it pins was read".to_string(),
            "Agentfile:2: warning: system-size: ./big.md is over 1 MiB, the most that `ap lint` reads".to_string(),
            "Agentfile:3: warning: not checked: ./prompt.md is over 1 MiB, the most that `ap lint` reads".to_string(),
            "Agentfile:5: warning: skill-size: skill good has 501 lines, over 500".to_string(),
            "Agentfile:5: warning: skill-size: the SKILL.md of skill big is over 1 MiB, the most that `ap lint` reads".to_string(),
            format!(
                "Agentfile:6: warning: not checked: {} is over 1 MiB, the most that `ap lint` reads",
                agent.join("ignored/.gitignore").display()
            ),
            format!(
                "Agentfile:7: warning: not checked: {} is over 1 MiB, the most that `ap lint` reads",
                agent.join("mcp-big/.mcp.json").display()
            ),
            format!(
                "Agentfile:9: warning: not checked: {} is over 1 MiB, the most that `ap lint` reads",
                agent.join("plugin-big/.claude-plugin/plugin.json").display()
            ),
            "Agentfile:10: warning: skill-size: skill plugin-ok:deploy has 501 lines, over 500".to_string(),
        ]
    );

    // Sources in the download cache: a 300 MiB SKILL.md blob (far larger than
    // the 256 MiB memory limit, yet below `source::MAX_OBJECT`), and a 4 GiB
    // sparse pack index.
    let scratch = Scratch::new("sparse-cache");
    let big_url = "https://github.com/skillful/big";
    let work_big = scratch.root.join("work/big");
    fs::create_dir_all(&work_big).unwrap();
    common::repo::run(&work_big, &["init", "-q"]);
    common::sparse(
        &work_big.join("big/SKILL.md"),
        skill_md("big", "Big remote skill.\n").as_bytes(),
        300 << 20,
    );
    fs::create_dir_all(work_big.join("ok")).unwrap();
    fs::write(
        work_big.join("ok/SKILL.md"),
        padded(skill_md("ok", &numbered("O", 497)), MAX_FILE),
    )
    .unwrap();
    common::repo::run(&work_big, &["-c", "core.bigFileThreshold=1", "add", "."]);
    common::repo::run(&work_big, &["commit", "-q", "-m", "big"]);
    let big_commit = common::repo::run(&work_big, &["rev-parse", "HEAD"]);
    let cache = scratch.home().join(".cache/ap/git");
    fs::create_dir_all(&cache).unwrap();
    common::repo::run(
        &cache,
        &[
            "clone",
            "-q",
            "--bare",
            "--no-local",
            work_big.to_str().unwrap(),
            &big_commit,
        ],
    );

    let idx_url = "https://github.com/skillful/big-idx";
    let idx_commits = cached(
        &scratch,
        idx_url,
        &[&[("report/SKILL.md", &skill_md("report", &numbered("R", 497)))]],
        false,
    );
    let pack_dir = cache.join(&idx_commits[0]).join("objects/pack");
    let idx_path = fs::read_dir(&pack_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "idx"))
        .unwrap();
    fs::set_permissions(&idx_path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&idx_path)
        .unwrap()
        .set_len(huge)
        .unwrap();

    scratch.write(&[
        (
            "Agentfile",
            "AGENT codex\nSKILL skillful/big@main\nSKILL skillful/big-idx/a@main\nSKILL skillful/big-idx/b@main\n",
        ),
        (
            "Agentfile.lock",
            &format!(
                "SOURCE {big_url} main refs/heads/main {big_commit}\n\
                 SOURCE {idx_url} main refs/heads/main {}\n",
                idx_commits[0]
            ),
        ),
    ]);
    assert_eq!(
        printed(&run(&scratch), 0),
        [
            "Agentfile:2: warning: skill-size: skill ok has 502 lines, over 500".to_string(),
            "Agentfile:2: warning: skill-size: the SKILL.md of skill big is over 1 MiB, the most that `ap lint` reads".to_string(),
            format!(
                "Agentfile:3: warning: not checked: {} is over 1 MiB, the most that `ap lint` reads",
                idx_path.display()
            ),
        ]
    );
}

#[test]
fn oversized_skills_emit_no_contract_finding_in_lint_while_build_reports_them() {
    let scratch = Scratch::new("oversized-contract");
    let big = |name: &str| padded(skill_md(name, "Oversized body.\n"), MAX_FILE + 1);
    let small = |name: &str| skill_md(name, "Small body.\n");

    let url = "https://github.com/skillful/dup-remote";
    let commits = cached(
        &scratch,
        url,
        &[&[
            ("a/rdup/SKILL.md", &big("rdup")),
            ("b/rdup/SKILL.md", &small("rdup")),
        ]],
        false,
    );
    let agentfile = "\
AGENT codex
SKILL ./both
SKILL skillful/dup-remote@main
SKILL ./tools
SKILL ./deploy
";
    scratch.write(&[
        ("Agentfile", agentfile),
        (
            "Agentfile.lock",
            &format!("SOURCE {url} main refs/heads/main {}\n", commits[0]),
        ),
        ("both/a/dup/SKILL.md", &big("dup")),
        ("both/b/dup/SKILL.md", &small("dup")),
        ("tools/deploy/SKILL.md", &big("deploy")),
        ("deploy/deploy/SKILL.md", &small("deploy")),
        ("synced/synced/SKILL.md", &big("synced")),
    ]);

    // `ap lint` reports only `skill-size` for each oversized skill, with no
    // duplicate-name error.
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [
            "Agentfile:2: warning: skill-size: the SKILL.md of skill dup is over 1 MiB, the most that `ap lint` reads",
            "Agentfile:3: warning: skill-size: the SKILL.md of skill rdup is over 1 MiB, the most that `ap lint` reads",
            "Agentfile:4: warning: skill-size: the SKILL.md of skill deploy is over 1 MiB, the most that `ap lint` reads",
        ]
    );

    // `ap build` still reports the duplicate-name contract errors.
    let build = scratch.ap(&["build"]);
    assert_eq!(build.status.code(), Some(1), "{build:?}");
    let out = stderr(&build);
    assert!(out.contains("two skills are named `dup`"), "{out}");
    assert!(out.contains("two skills are named `rdup`"), "{out}");
    assert!(
        out.contains("Agentfile:5: a skill named `deploy` comes from line 4 too"),
        "{out}"
    );

    // Alone, an oversized `synced` skill under `AGENT claude` still fails
    // `ap build --strict` with its `unloaded` warning.
    scratch.write(&[("Agentfile", "AGENT claude\nSKILL ./synced\n")]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());
    let strict = scratch.ap(&["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(1), "{strict:?}");
    assert!(
        stderr(&strict).contains("Agentfile:2: Claude Code keeps the skill name `synced`"),
        "{strict:?}"
    );
}

// spec(ap lint): A message names a plugin's skill as the harness shows it, such as `tools:deploy`.
#[test]
fn each_rule_reads_every_plugin_skill_of_one_bare_name() {
    let scratch = Scratch::new("shared-name");
    let shared = paragraph("word", 20);
    let short = skill_md("review", &format!("{shared}\n\nUse tabs.\n"));
    let long = format!("{shared}\n\nNever use tabs.\n{}", numbered("R", 494));
    let long = skill_md("review", &long);
    let synced = skill_md("synced", &numbered("S", 497));
    let manifest = |name: &str| format!("{{\"name\": \"{name}\"}}\n");
    scratch.write(&[
        ("a/.claude-plugin/plugin.json", &manifest("a")),
        ("a/skills/review/SKILL.md", &short),
        ("b/.claude-plugin/plugin.json", &manifest("b")),
        ("b/skills/review/SKILL.md", &long),
        ("c/.claude-plugin/plugin.json", &manifest("c")),
        ("c/skills/synced/SKILL.md", &synced),
        ("one/review/SKILL.md", &short),
        ("two/review/SKILL.md", &long),
    ]);
    for harness in ["claude", "codex", "antigravity"] {
        let agentfile = format!("AGENT {harness}\nPLUGIN ./a\nPLUGIN ./b\nPLUGIN ./c\n");
        scratch.write(&[("Agentfile", &agentfile)]);
        assert_eq!(
            printed(&scratch.ap(&["lint"]), 0),
            [
                "Agentfile:3: warning: duplicate-text: line 5 of skill b:review repeats line 5 of skill a:review",
                "Agentfile:3: warning: rule-conflict: line 7 of skill b:review contradicts line 7 of skill a:review",
                "Agentfile:3: warning: skill-size: skill b:review has 501 lines, over 500",
                "Agentfile:3: warning: trigger-overlap: skills a:review and b:review share 3 of 3 words",
                "Agentfile:4: warning: skill-size: skill c:synced has 501 lines, over 500",
            ],
            "{harness}"
        );
    }

    // OpenCode shows a plugin's skill by its bare name, so `ap build` reports
    // the second `review`, and no rule flags it. It doesn't take a skill named
    // `venv`, so no rule reads that one.
    let agentfile = "AGENT opencode\nPLUGIN ./a\nPLUGIN ./b\nPLUGIN ./c\n";
    let venv = skill_md("venv", &numbered("V", 497));
    scratch.write(&[("Agentfile", agentfile), ("c/skills/venv/SKILL.md", &venv)]);
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        ["Agentfile:4: warning: skill-size: skill synced has 501 lines, over 500"]
    );

    // The harness shows two skills of `SKILL` by one name, which `ap build`
    // reports, so no rule flags the later one.
    scratch.write(&[("Agentfile", "AGENT claude\nSKILL ./one\nSKILL ./two\n")]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());
}

// spec(ap lint): | `rule-conflict` | Two lines contradict each other | No limit |
// spec(ap lint): `duplicate-text` and `rule-conflict` read the `SYSTEM` text and the body of each skill that the harness takes, because those can be in one context together.
// spec(ap lint): A line is negative when its first words are `never`, `do not`, `don't`, or `must not`.
// spec(ap lint): A negative line contradicts another line when the rest of it is that line, or that line without a leading `always`, `must`, or `do`.
// spec(ap lint): `rule-conflict` compares lines in lowercase, without list markers and end punctuation, and outside code fences, so `Never use tabs.` contradicts `Always use tabs.` and `- Use tabs`.
#[test]
fn rule_conflict_flags_contradicting_lines_across_system_and_skills() {
    let scratch = Scratch::new("rule-conflict");
    let mut system = numbered("Note", 13);
    // Line 14 is contradicted by skill `style` on line 31.
    system.push_str("Always use tabs.\n");
    // Contradiction inside SYSTEM alone (lines 15 and 16).
    system.push_str("- Commit secrets!\n");
    system.push_str("Do not commit secrets.\n");
    // Code fence hides a contradiction, and near misses do not fire.
    system.push_str("```\nNever use tabs.\n```\n");
    system.push_str("Always use spaces.\n");
    system.push_str("Never use commas.\n");
    system.push_str("Never use C++.\n");
    system.push_str("Always use C.\n");

    // 4 lines of front matter + 26 lines of filler -> line 31 is `Never use tabs.`.
    let mut style_body = numbered("Style", 26);
    style_body.push_str("Never use tabs.\n");
    style_body.push_str("Must run tests.\n");
    style_body.push_str("1. Do write docs;\n");
    let style = skill_md("style", &style_body);

    // Front matter contradicts nothing; body contradicts skill `style`.
    let review = "---\nname: review\ndescription: Never use spaces.\n---\n\
                  Don't run tests?\n\
                  * Must not write docs.\n";

    // Claude Code does not take a skill named `synced`, so its body is ignored.
    let synced = skill_md("synced", "Never use spaces.\n");

    let twenty = paragraph("word", 20);
    let mut dup_body = format!("{twenty}\n\n{twenty}\n\n");
    dup_body.push_str("Use tabs.\n");
    let plugin_skill = skill_md("checks", &dup_body);

    scratch.write(&[
        (
            "Agentfile",
            "\
AGENT claude
SYSTEM ./system.md
SKILL ./skills
SKILL ./ignored
PLUGIN ./tools
",
        ),
        ("system.md", &system),
        ("skills/style/SKILL.md", &style),
        ("skills/review/SKILL.md", review),
        ("ignored/synced/SKILL.md", &synced),
        ("tools/.claude-plugin/plugin.json", "{\"name\":\"tools\"}\n"),
        ("tools/skills/checks/SKILL.md", &plugin_skill),
    ]);

    let expected = [
        "Agentfile:2: warning: rule-conflict: line 16 of ./system.md contradicts line 15",
        "Agentfile:3: warning: rule-conflict: line 31 of skill style contradicts line 14 of ./system.md",
        "Agentfile:3: warning: rule-conflict: line 32 of skill style contradicts line 5 of skill review",
        "Agentfile:3: warning: rule-conflict: line 33 of skill style contradicts line 6 of skill review",
        "Agentfile:5: warning: duplicate-text: line 7 of skill tools:checks repeats line 5",
        "Agentfile:5: warning: rule-conflict: line 9 of skill tools:checks contradicts line 31 of skill style",
    ];
    let plain = scratch.ap(&["lint"]);
    assert_eq!(printed(&plain, 0), expected);
    assert_eq!(printed(&scratch.ap(&["lint", "--strict"]), 1), expected);
    // Findings never quote file text.
    let out = stderr(&plain);
    for phrase in ["tabs", "secrets", "tests", "docs", "spaces", "word"] {
        assert!(!out.contains(phrase), "{out}");
    }
}

#[test]
fn rule_conflict_skips_files_past_the_size() {
    let scratch = Scratch::new("rule-conflict-past");
    let conflict = "Always use tabs.\nNever use tabs.\n";
    let big_sys = padded(conflict.to_string(), MAX_FILE + 1);
    let big_skill = padded(skill_md("big", conflict), MAX_FILE + 1);
    let at_skill = padded(skill_md("at", conflict), MAX_FILE);

    scratch.write(&[
        (
            "Agentfile",
            "AGENT codex\nSYSTEM ./big.md\nSYSTEM ./small.md\nSKILL ./skills\n",
        ),
        ("big.md", &big_sys),
        ("small.md", "Use tabs.\n"),
        ("skills/big/SKILL.md", &big_skill),
        ("skills/at/SKILL.md", &at_skill),
    ]);

    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [
            "Agentfile:2: warning: system-size: ./big.md is over 1 MiB, the most that `ap lint` reads",
            "Agentfile:4: warning: rule-conflict: line 6 of skill at contradicts line 5",
            "Agentfile:4: warning: skill-size: the SKILL.md of skill big is over 1 MiB, the most that `ap lint` reads",
        ]
    );
}

/// A `SKILL.md` for `name` with `description` in its front matter.
fn described_skill(name: &str, description: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\nBody of {name}.\n")
}

// spec(ap lint): | `trigger-overlap` | Two skills' descriptions share two thirds or more of their words | Ours |
// spec(ap lint): `trigger-overlap` compares the descriptions of every two skills that the harness takes, because a harness picks a skill by its description.
// spec(ap lint): For `trigger-overlap`, a word is a run of letters and digits, in lowercase, and each word counts once.
// spec(ap lint): The share is the number of words that both descriptions have, divided by the number that either has.
#[test]
fn trigger_overlap_flags_overlapping_descriptions_among_loaded_skills() {
    let scratch = Scratch::new("trigger-overlap");
    // Same Agentfile line: 14 of 17 unique words shared (case, punctuation,
    // and repeated words fold as specified).
    let pdf = described_skill(
        "pdf",
        "Read, extract, merge, split, rotate, watermark, sign, fill, inspect, \
         convert, validate, compress, print PDF files. PDF!",
    );
    let pdf_forms = described_skill(
        "pdf-forms",
        "READ/extract merge-split rotate watermark sign fill inspect convert \
         validate compress print pdf interactive forms!",
    );
    // Across lines (line 3 and line 6): exact 2/3 boundary (4 of 6 words).
    let deploy_v1 = described_skill("deploy-v1", "Deploy web services to cloud2.");
    let deploy_v2 = described_skill("deploy-v2", "Deploy web services to prod2.");
    // Near miss just below 2/3: 13 of 20 words shared (0.65 < 2/3) -> no finding.
    let near_a = described_skill(
        "near-a",
        "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi",
    );
    let near_b = described_skill(
        "near-b",
        "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu rho sigma tau upsilon",
    );
    // Unloaded skill under Claude Code (`synced`) is skipped even with an
    // identical description.
    let synced = described_skill(
        "synced",
        "Read, extract, merge, split, rotate, watermark, sign, fill, inspect, \
         convert, validate, compress, print PDF files.",
    );
    // So is one that is too long for Claude Code to load.
    let huge = padded(
        described_skill("huge", "Deploy web services to cloud2."),
        MAX_FILE + 1,
    );

    scratch.write(&[
        (
            "Agentfile",
            "\
AGENT claude
SKILL ./docs
SKILL ./deploy
SKILL ./near
SKILL ./ignored
PLUGIN ./ops
",
        ),
        ("docs/pdf/SKILL.md", &pdf),
        ("docs/pdf-forms/SKILL.md", &pdf_forms),
        ("deploy/deploy-v1/SKILL.md", &deploy_v1),
        ("deploy/huge/SKILL.md", &huge),
        ("near/near-a/SKILL.md", &near_a),
        ("near/near-b/SKILL.md", &near_b),
        ("ignored/synced/SKILL.md", &synced),
        ("ops/.claude-plugin/plugin.json", "{\"name\":\"ops\"}\n"),
        ("ops/skills/deploy-v2/SKILL.md", &deploy_v2),
    ]);

    let expected = [
        "Agentfile:2: warning: trigger-overlap: skills pdf and pdf-forms share 14 of 17 words",
        "Agentfile:6: warning: trigger-overlap: skills deploy-v1 and ops:deploy-v2 share 4 of 6 words",
    ];
    let plain = scratch.ap(&["lint"]);
    assert_eq!(printed(&plain, 0), expected);
    assert_eq!(printed(&scratch.ap(&["lint", "--strict"]), 1), expected);
    // `ap check` reports the same `trigger-overlap` findings too.
    let checked = scratch.ap(&["check"]);
    assert_eq!(checked.status.code(), Some(0), "{}", stderr(&checked));
    for line in expected {
        assert!(stderr(&checked).contains(line), "{}", stderr(&checked));
    }
    // Findings never quote description text.
    let out = stderr(&plain);
    for phrase in ["watermark", "interactive", "cloud2", "prod2", "alpha"] {
        assert!(!out.contains(phrase), "{out}");
    }
}

/// What `ap lint` finds in a local plugin of 4,096 skills, as many as a remote
/// one can hold, each with what `description` gives for its index. The CPU and
/// memory limits are far above what comparing the first 1,000 takes, and below
/// what comparing every two skills, or keeping a finding for each pair, takes.
#[cfg(target_os = "linux")]
fn lint_thousands_of_skills(name: &str, description: impl Fn(usize) -> String) -> Vec<String> {
    let scratch = Scratch::new(name);
    scratch.write(&[
        ("Agentfile", "AGENT claude\nPLUGIN ./ops\n"),
        ("ops/.claude-plugin/plugin.json", "{\"name\":\"ops\"}\n"),
    ]);
    for index in 0..4096 {
        let name = format!("s{index:04}");
        let text = described_skill(&name, &description(index));
        scratch.write(&[(&format!("ops/skills/{name}/SKILL.md"), &text)]);
    }
    let mut command = scratch.command(&scratch.agent(), &["lint"]);
    common::repo::limit_cpu(&mut command, 20);
    common::repo::limit_memory(&mut command, 512 << 20);
    let found = printed(&command.output().unwrap(), 0);
    fs::remove_dir_all(&scratch.root).unwrap();
    found
}

/// What [`lint_thousands_of_skills`] finds about the skills past the first
/// 1,000.
#[cfg(target_os = "linux")]
const LEFT_OUT: &str = "Agentfile:2: warning: trigger-overlap: compares only the first 1000 of \
                        4096 skills, and none from ops:s1000 on";

// spec(ap lint): `trigger-overlap` flags a skill at most once, and names the first skill before it, by line and then by name, that it overlaps.
// spec(ap lint): Past 1,000 skills, it compares only the first 1,000, by line and then by name, and one more finding names the first skill that it leaves out.
#[cfg(target_os = "linux")]
#[test]
fn thousands_of_skills_with_one_description_get_a_finding_each_at_most() {
    let found = lint_thousands_of_skills("overlap-same", |_| "Deploy web services.".to_string());
    let overlaps = (1..1000).map(|index| {
        format!(
            "Agentfile:2: warning: trigger-overlap: skills ops:s0000 and ops:s{index:04} share 3 of 3 words"
        )
    });
    let expected: Vec<String> = [LEFT_OUT.to_string()].into_iter().chain(overlaps).collect();
    assert_eq!(found, expected);
}

/// Each description has 170 words that no other one has.
#[cfg(target_os = "linux")]
#[test]
fn thousands_of_skills_with_long_descriptions_that_differ_are_compared_within_a_bound() {
    let found = lint_thousands_of_skills("overlap-own", |index| {
        let words = (0..170).map(|word| format!("{:05x}", index * 170 + word));
        words.collect::<Vec<_>>().join(" ")
    });
    assert_eq!(found, [LEFT_OUT]);
}

// spec(ap lint): It escapes control characters and bidirectional overrides in a name that a source chose, as approval prompts do.
#[test]
fn lint_escapes_control_characters_and_bidi_overrides_in_source_names() {
    let scratch = Scratch::new("escape-names");
    let system_name = "sys\x1b[31m\u{202e}tem.md";
    let twenty = paragraph("word", 20);
    scratch.write(&[
        (
            "Agentfile",
            &format!("AGENT claude\nSYSTEM ./{system_name}\n"),
        ),
        (system_name, &format!("{twenty}\n\n{twenty}\n")),
    ]);
    let output = scratch.ap(&["lint"]);
    let out = stderr(&output);
    assert!(
        !out.contains('\x1b') && !out.contains('\u{202e}'),
        "{out:?}"
    );
    assert_eq!(
        printed(&output, 0),
        [
            r"Agentfile:2: warning: duplicate-text: line 3 of ./sys\u{1b}[31m\u{202e}tem.md repeats line 1"
        ]
    );
}

// spec(ap fmt): `ap fmt`, `ap lint`, and `ap check` escape the same characters in the Agentfile's path, and in the directory that you name.
#[test]
fn lint_escapes_the_path_that_an_agentfile_links_to() {
    let scratch = Scratch::new("escape-link");
    unreadable_by_link(&scratch.root, |dir| scratch.ap_in(dir, &["lint"]));
}

// spec(ap fmt): `ap fmt`, `ap lint`, and `ap check` escape the same characters in the Agentfile's path, and in the directory that you name.
#[test]
fn lint_escapes_the_path_of_the_agentfile() {
    let scratch = Scratch::new("escape-path");
    let (name, shown) = HIDDEN;
    let dir = unreadable_in_hidden(&scratch, &["lint"]);
    fs::write(dir.join("Agentfile"), "AGENT claude\nSYSTEM ./system.md\n").unwrap();
    fs::write(dir.join("system.md"), numbered("Line", 201)).unwrap();
    let lint = || scratch.ap_in(&scratch.root, &["lint", name]);
    assert_eq!(
        printed(&lint(), 0),
        [format!(
            "{shown}/Agentfile:2: warning: system-size: SYSTEM has 201 lines, over 200"
        )]
    );

    // An approval that can't be read names the Agentfile by its whole path.
    let agentfile = dir.join("Agentfile");
    let grants = agentfile::Grants::from_str("NETWORK -\nPOLICY -\n").unwrap();
    scratch.approvals().put(&agentfile, &grants).unwrap();
    for approval in fs::read_dir(scratch.home().join(".local/share/ap/approvals")).unwrap() {
        fs::write(approval.unwrap().path(), "NOPE\n").unwrap();
    }
    let root = scratch.root.display();
    assert_eq!(
        printed(&lint(), 1),
        [format!(
            "ap: the approval for {root}/{shown}/Agentfile: line 1 isn't its `AGENTFILE` line"
        )]
    );
}

// spec(ap lint): | `system-unread` | The `SYSTEM` text, as the adapter writes it, is longer than the harness reads | The harness's publisher |
// spec(ap lint): `system-size` and `system-unread` have the line of the first `SYSTEM`.
// spec(ap lint across harnesses): | `antigravity` | 24,000 bytes | [Antigravity](https://github.com/google-antigravity/antigravity-cli/releases/tag/1.5.30) truncates each rule file, including `~/.gemini/AGENTS.md`, at 24,000 bytes |
// spec(ap lint across harnesses): | `codex` | None | [Codex](https://github.com/openai/codex/blob/rust-v0.171.0/codex-rs/codex-home/src/instructions/mod.rs) reads `~/.codex/AGENTS.md` whole; the 32 KiB `project_doc_max_bytes` cap in [Codex's `AGENTS.md` guide](https://developers.openai.com/codex/guides/agents-md) applies only to project files |
// spec(ap lint across harnesses): | `claude` | 4 MiB (4,194,304 bytes) | [Claude Code](https://code.claude.com/docs/en/memory) skips `~/.claude/CLAUDE.md` past 4 MiB |
#[test]
fn system_unread_flags_system_text_past_the_harness_limit() {
    let scratch = Scratch::new("system-unread");

    // Antigravity truncates at 24,000 bytes. The adapter joins two `SYSTEM`
    // values with `\n\n` and ends with `\n`, so 12,000 + 1 + 11,999 + 1 = 24,001
    // bytes flags on the first `SYSTEM` line (line 2).
    let a = format!("{}\n", "a".repeat(11_999));
    let b = format!("{}\n", "b".repeat(11_999));
    scratch.write(&[
        (
            "Agentfile",
            "AGENT antigravity\nSYSTEM ./a.md\nSYSTEM ./b.md\n",
        ),
        ("a.md", &a),
        ("b.md", &b),
    ]);
    let expected = ["Agentfile:2: warning: system-unread: SYSTEM has 24001 bytes, over 24000"];
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), expected);
    assert_eq!(printed(&scratch.ap(&["lint", "--strict"]), 1), expected);

    // Near miss: at exactly 24,000 bytes, no finding.
    let b_fit = format!("{}\n", "b".repeat(11_998));
    scratch.write(&[("b.md", &b_fit)]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());
    assert_eq!(
        printed(&scratch.ap(&["lint", "--strict"]), 0),
        Vec::<String>::new()
    );

    // When both `system-size` (> 200 lines) and `system-unread` (> 24,000 bytes)
    // fire across multiple `SYSTEM` lines, both have the line of the first `SYSTEM`.
    let many_lines = format!("{}{}\n", numbered("Rule", 201), "c".repeat(23_000));
    scratch.write(&[
        (
            "Agentfile",
            "AGENT antigravity\nSYSTEM ./a.md\nSYSTEM ./b.md\n",
        ),
        ("a.md", "Intro.\n"),
        ("b.md", &many_lines),
    ]);
    let total_bytes = "Intro.\n\n".len() + many_lines.len();
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [
            "Agentfile:2: warning: system-size: SYSTEM has 204 lines, over 200".to_string(),
            format!(
                "Agentfile:2: warning: system-unread: SYSTEM has {total_bytes} bytes, over 24000"
            ),
        ]
    );

    // A `SYSTEM` file past 1 MiB gets only `system-size`, not `system-unread`.
    scratch.write(&[
        ("Agentfile", "AGENT antigravity\nSYSTEM ./huge.md\n"),
        ("huge.md", &padded("Intro.\n".to_string(), MAX_FILE + 1)),
    ]);
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [
            "Agentfile:2: warning: system-size: ./huge.md is over 1 MiB, the most that `ap lint` reads"
        ]
    );

    // Codex has no truncation limit on `~/.codex/AGENTS.md`, so 40,000 bytes
    // produces no finding.
    let forty_k = format!("{}\n", "d".repeat(39_999));
    scratch.write(&[
        ("Agentfile", "AGENT codex\nSYSTEM ./codex.md\n"),
        ("codex.md", &forty_k),
    ]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());
    assert_eq!(
        printed(&scratch.ap(&["lint", "--strict"]), 0),
        Vec::<String>::new()
    );

    // Claude Code reads `~/.claude/CLAUDE.md` up to 4 MiB (4,194,304 bytes).
    // Five 900,000-byte files are each under 1 MiB, so `ap lint` reads them
    // all and flags the combined 4.5 MB text on the first `SYSTEM` line.
    scratch.write(&[
        ("Agentfile", "AGENT claude\nSYSTEM ./small.md\n"),
        ("small.md", &forty_k),
    ]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());

    let chunk = format!("{}\n", "e".repeat(899_999));
    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\nSYSTEM ./p1.md\nSYSTEM ./p2.md\nSYSTEM ./p3.md\nSYSTEM ./p4.md\nSYSTEM ./p5.md\n",
        ),
        ("p1.md", &chunk),
        ("p2.md", &chunk),
        ("p3.md", &chunk),
        ("p4.md", &chunk),
        ("p5.md", &chunk),
    ]);
    let claude_total = 5 * chunk.len() + 4;
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [format!(
            "Agentfile:2: warning: system-unread: SYSTEM has {claude_total} bytes, over 4194304"
        )]
    );
}

// spec(ap lint): A rule that depends on the harness's version uses the version that `Agentfile.lock` records, or with no lockfile, the version that `AGENT` names when that is exact.
// spec(ap lint): A rule that needs the harness's version gets one when neither the lockfile nor `AGENT` gives an exact version.
// spec(ap lint across harnesses): | `opencode` | 512 KiB (524,288 bytes) from `2.4.4` onward; none before `2.4.4` | [OpenCode](https://github.com/anomalyco/opencode/blob/v2.5.1/packages/core/src/session/instructions.ts) skips `~/.config/opencode/AGENTS.md` past 512 KiB |
#[test]
fn system_unread_resolves_version_from_lockfile_or_exact_agent_and_warns_without_one() {
    let scratch = Scratch::new("system-unread-version");
    let over = format!("{}\n", "o".repeat(512 * 1024));
    let at = format!("{}\n", "o".repeat(512 * 1024 - 1));
    let digest = "44fb9fb3de611c98ea42a1f5b5fc016952044f69afafd392b86f867b64291def";

    // Without a lockfile or exact version, OpenCode's version-dependent rule
    // emits one `not checked` warning naming `ap build` on the `AGENT` line.
    scratch.write(&[
        ("Agentfile", "AGENT opencode\nSYSTEM ./sys.md\n"),
        ("sys.md", &over),
    ]);
    let missing_version = [
        "Agentfile:1: warning: not checked: neither Agentfile.lock nor AGENT gives an exact \
         version of OpenCode. Run `ap build` to lock one",
    ];
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), missing_version);
    assert_eq!(
        printed(&scratch.ap(&["lint", "--strict"]), 1),
        missing_version
    );

    // Without any `SYSTEM` text, the rule has nothing to check, so no warning.
    scratch.write(&[("Agentfile", "AGENT opencode\n")]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());

    // With `Agentfile.lock` recording `2.5.1`, `AGENT opencode` uses it:
    // 524,289 bytes flags `system-unread`, and 524,288 bytes passes.
    scratch.write(&[
        ("Agentfile", "AGENT opencode\nSYSTEM ./sys.md\n"),
        (
            "Agentfile.lock",
            &format!("LOCK 1\nHARNESS opencode 2.5.1 {digest}\n"),
        ),
        ("sys.md", &over),
    ]);
    let flagged = ["Agentfile:2: warning: system-unread: SYSTEM has 524289 bytes, over 524288"];
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), flagged);
    assert_eq!(printed(&scratch.ap(&["lint", "--strict"]), 1), flagged);
    scratch.write(&[("sys.md", &at)]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());

    // With `Agentfile.lock` recording `2.4.3` (before 2.4.4), no limit applies.
    scratch.write(&[
        (
            "Agentfile.lock",
            &format!("LOCK 1\nHARNESS opencode 2.4.3 {digest}\n"),
        ),
        ("sys.md", &over),
    ]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());

    // With no lockfile and an exact `AGENT` version, `AGENT`'s version applies.
    fs::remove_file(scratch.agent().join("Agentfile.lock")).unwrap();
    scratch.write(&[
        ("Agentfile", "AGENT opencode:2.5.1\nSYSTEM ./sys.md\n"),
        ("sys.md", &over),
    ]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), flagged);
    scratch.write(&[("sys.md", &at)]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());

    scratch.write(&[
        ("Agentfile", "AGENT opencode:2.4.3\nSYSTEM ./sys.md\n"),
        ("sys.md", &over),
    ]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), Vec::<String>::new());

    // A lockfile pinning a different harness doesn't supply OpenCode's version.
    scratch.write(&[
        ("Agentfile", "AGENT opencode\nSYSTEM ./sys.md\n"),
        (
            "Agentfile.lock",
            &format!("LOCK 1\nHARNESS claude 2.1.323 {digest}\n"),
        ),
        ("sys.md", &over),
    ]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), missing_version);

    // An oversized `SYSTEM` file under an unlocked version-dependent harness
    // gets only `system-size`, not a missing-version `not checked` warning.
    scratch.write(&[
        ("Agentfile", "AGENT opencode\nSYSTEM ./huge.md\n"),
        ("huge.md", &padded("Intro.\n".to_string(), MAX_FILE + 1)),
    ]);
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [
            "Agentfile:2: warning: system-size: ./huge.md is over 1 MiB, the most that `ap lint` reads"
        ]
    );

    // An exact `AGENT` version overrides a stale lockfile of the same harness.
    scratch.write(&[
        ("Agentfile", "AGENT opencode:2.5.1\nSYSTEM ./sys.md\n"),
        (
            "Agentfile.lock",
            &format!("LOCK 1\nHARNESS opencode 2.4.3 {digest}\n"),
        ),
        ("sys.md", &over),
    ]);
    assert_eq!(printed(&scratch.ap(&["lint"]), 0), flagged);

    // An unreadable lockfile emits only its own `not checked` warning, not two.
    scratch.write(&[
        ("Agentfile", "AGENT opencode\nSYSTEM ./sys.md\n"),
        (
            "Agentfile.lock",
            &padded("LOCK 1\n".to_string(), MAX_FILE + 1),
        ),
    ]);
    assert_eq!(
        printed(&scratch.ap(&["lint"]), 0),
        [
            "Agentfile:1: warning: not checked: Agentfile.lock is over 1 MiB, the most that `ap lint` reads, so nothing it pins was read"
        ]
    );
}

/// The lines `output` printed on standard output.
fn stdout_lines(output: &Output) -> Vec<String> {
    stdout(output).lines().map(str::to_string).collect()
}

/// Parses one non-header, non-total row of `ap lint --cost` into
/// `(start, on_use, line, what)`.
fn parse_cost_row(row: &str) -> (&str, &str, &str, &str) {
    let mut parts = row.split_whitespace();
    let start = parts.next().expect("START column");
    let on_use = parts.next().expect("ON USE column");
    let line = parts.next().expect("LINE column");
    // Locate `what` after the three numeric/dash columns.
    let line_end = {
        let mut offset = 0;
        for token in [start, on_use, line] {
            let rel = row[offset..].find(token).expect("column in row");
            offset += rel + token.len();
        }
        offset
    };
    let what = row[line_end..].trim_start();
    (start, on_use, line, what)
}

// spec(ap lint): `ap lint [--strict] [--cost] [dir]` reads the Agentfile in `dir`, its instructions, and its extensions, without building the agent, and flags what wastes the agent's context or contradicts itself.
// spec(ap lint): `ap lint` reads the Agentfile and `Agentfile.lock`, each `SYSTEM` and `PROMPT` value and the file that a bare path names, and each `SKILL`, `PLUGIN`, and `MCP` source, as `ap build` reads them.
// spec(ap lint): **Cost.** `ap lint --cost` prints no rule's finding.
// spec(ap lint): In their place, it prints a table on standard output of what each part of the agent adds to its context, in tokens.
// spec(ap lint): The table's first column, `START`, is what the harness loads when a session begins, and its second, `ON USE`, is what it loads only when the agent uses the part.
// spec(ap lint): Then come `LINE`, the line of the part's instruction, or for the `SYSTEM` text, of the first `SYSTEM`, and `WHAT`, which names the part.
// spec(ap lint): The table has a row for each part that the harness takes, in the order of their lines, then of their names: the `SYSTEM` text, a `PROMPT`, each skill, command, and subagent, and each MCP server.
// spec(ap lint): An MCP server's row counts nothing, and says that its tools aren't counted, because a server lists its tools only when it runs.
// spec(ap lint): The last row is the total of `START`.
// spec(ap lint): It says that the counts are estimates, and that they leave out the harness's own prompt and tools.
// spec(ap lint): A cell with nothing to show holds `-`, except in the last row, which holds only the total and its note.
// spec(ap lint): `ap lint` exits 0 when it found no error, and 1 when it found one, so warnings alone leave it at 0.
#[test]
fn cost_prints_table_for_all_parts_in_order_and_suppresses_rule_findings() {
    let scratch = Scratch::new("cost-all");
    let twenty = paragraph("word", 20);
    // Over 200 lines + duplicate paragraph -> plain `ap lint` flags `system-size`
    // and `duplicate-text`, while `--cost` prints no rule's finding.
    let system_a = format!("{twenty}\n\n{}\n{twenty}\n", numbered("Rule", 200));
    let system_b = "Be concise.";
    let prompt_text = "Review the pull request carefully.\n";
    let pdf_desc = "Read, extract, merge, split, and inspect PDF files.";
    let pdf_body = numbered("PDF step", 500); // > 500 lines -> triggers `skill-size`
    let pdf_md = format!("---\nname: pdf\ndescription: {pdf_desc}\n---\n{pdf_body}");
    let pdf_forms_desc = "Read, extract, merge, split, and fill PDF forms.";
    let pdf_forms_body = "Fill forms accurately.\n";
    let pdf_forms_md =
        format!("---\nname: pdf-forms\ndescription: {pdf_forms_desc}\n---\n{pdf_forms_body}");
    let remote_desc = "Summarize changes.";
    let remote_body = "Write a concise changelog.\n";
    let remote_md = format!("---\nname: summary\ndescription: {remote_desc}\n---\n{remote_body}");

    let url = "https://github.com/skillful/remote-skills";
    let commits = cached(&scratch, url, &[&[("summary/SKILL.md", &remote_md)]], false);

    let cmd_desc = "Show current status.";
    let cmd_body = "Check repository and service status.\n";
    let cmd_md = format!("---\ndescription: {cmd_desc}\n---\n{cmd_body}");
    let agent_desc = "Reviews pull requests.";
    let agent_body = "Inspect diffs for correctness and security.\n";
    let agent_md = format!("---\nname: reviewer\ndescription: {agent_desc}\n---\n{agent_body}");
    let plug_skill_desc = "Deploy services safely.";
    let plug_skill_body = "Run deployment checks.\n";
    let plug_skill_md =
        format!("---\nname: deploy\ndescription: {plug_skill_desc}\n---\n{plug_skill_body}");

    let agentfile = "\
AGENT claude
OS minimal
POLICY +helper
SYSTEM ./a.md
SYSTEM Be concise.
PROMPT ./prompt.md
SKILL ./skills
SKILL skillful/remote-skills/summary@main
PLUGIN ./tools
MCP github https://mcp.example.com/mcp
MCP ./local-mcp
";
    scratch.write(&[
        ("Agentfile", agentfile),
        (
            "Agentfile.lock",
            &format!("LOCK 1\nSOURCE {url} main refs/heads/main {}\n", commits[0]),
        ),
        ("a.md", &system_a),
        ("prompt.md", prompt_text),
        ("skills/pdf-forms/SKILL.md", &pdf_forms_md),
        ("skills/pdf/SKILL.md", &pdf_md),
        (
            "skills/synced/SKILL.md",
            &skill_md("synced", "Ignored by Claude.\n"),
        ),
        ("tools/.claude-plugin/plugin.json", "{\"name\":\"tools\"}\n"),
        ("tools/skills/deploy/SKILL.md", &plug_skill_md),
        ("tools/commands/status.md", &cmd_md),
        ("tools/agents/reviewer.md", &agent_md),
        (
            "tools/.mcp.json",
            "{\"mcpServers\":{\"api\":{\"type\":\"http\",\"url\":\"https://api.example.com/mcp\"}}}\n",
        ),
        (
            "local-mcp/.mcp.json",
            "{\"mcpServers\":{\"local\":{\"command\":\"node\",\"args\":[\"srv.js\"]}}}\n",
        ),
    ]);

    // Plain `ap lint` flags rule findings and writes nothing on stdout.
    let plain = scratch.ap(&["lint"]);
    let plain_warnings = printed(&plain, 0);
    assert!(
        plain_warnings
            .iter()
            .any(|line| line.contains("system-size:")),
        "{plain_warnings:?}"
    );
    assert!(
        plain_warnings
            .iter()
            .any(|line| line.contains("skill-size:")),
        "{plain_warnings:?}"
    );
    assert!(
        plain_warnings
            .iter()
            .any(|line| line.contains("duplicate-text:")),
        "{plain_warnings:?}"
    );

    // `ap lint --cost` prints no rule's finding and prints the cost table on stdout.
    let cost = scratch.ap(&["lint", "--cost"]);
    assert_eq!(cost.status.code(), Some(0), "{}", stderr(&cost));
    assert!(cost.stderr.is_empty(), "{}", stderr(&cost));

    // Passing `[dir]` explicitly prints the exact same table.
    let by_dir = scratch.ap_in(&scratch.root, &["lint", "--cost", "agent"]);
    assert_eq!(by_dir.status.code(), Some(0), "{}", stderr(&by_dir));
    assert!(by_dir.stderr.is_empty(), "{}", stderr(&by_dir));
    assert_eq!(by_dir.stdout, cost.stdout);

    let out = stdout_lines(&cost);
    assert_eq!(
        out[0].split_whitespace().collect::<Vec<_>>(),
        ["START", "ON", "USE", "LINE", "WHAT"]
    );
    assert!(out[0].starts_with("START") && out[0].contains("ON USE") && out[0].ends_with("WHAT"));

    let written_system = format!("{system_a}\n{system_b}\n");
    let expected_system = lint::tokens(written_system.as_bytes());
    let expected_prompt = lint::tokens(prompt_text.as_bytes());
    let expected_pdf_start = lint::tokens(format!("pdf: {pdf_desc}").as_bytes());
    let expected_pdf_use = lint::tokens(pdf_body.as_bytes());
    let expected_forms_start = lint::tokens(format!("pdf-forms: {pdf_forms_desc}").as_bytes());
    let expected_forms_use = lint::tokens(pdf_forms_body.as_bytes());
    let expected_remote_start = lint::tokens(format!("summary: {remote_desc}").as_bytes());
    let expected_remote_use = lint::tokens(remote_body.as_bytes());
    let expected_cmd_start = lint::tokens(format!("tools:status: {cmd_desc}").as_bytes());
    let expected_cmd_use = lint::tokens(cmd_body.as_bytes());
    let expected_plug_skill_start =
        lint::tokens(format!("tools:deploy: {plug_skill_desc}").as_bytes());
    let expected_plug_skill_use = lint::tokens(plug_skill_body.as_bytes());
    let expected_agent_start = lint::tokens(format!("tools:reviewer: {agent_desc}").as_bytes());
    let expected_agent_use = lint::tokens(agent_body.as_bytes());
    let expected_ap_tools = lint::tokens(
        ap::adapter::offered_tools_json(mcp::Offered {
            computer: false,
            agents: true,
        })
        .as_bytes(),
    );

    let body_rows: Vec<(String, String, String, String)> = out[1..out.len() - 1]
        .iter()
        .map(|row| {
            let (s, u, l, w) = parse_cost_row(row);
            (s.to_owned(), u.to_owned(), l.to_owned(), w.to_owned())
        })
        .collect();
    let row = |s: &str, u: &str, l: &str, w: &str| {
        (s.to_owned(), u.to_owned(), l.to_owned(), w.to_owned())
    };
    assert_eq!(
        body_rows,
        vec![
            row(&expected_system.to_string(), "-", "4", "SYSTEM"),
            row(&expected_prompt.to_string(), "-", "6", "PROMPT"),
            row(
                &expected_pdf_start.to_string(),
                &expected_pdf_use.to_string(),
                "7",
                "skill pdf",
            ),
            row(
                &expected_forms_start.to_string(),
                &expected_forms_use.to_string(),
                "7",
                "skill pdf-forms",
            ),
            row(
                &expected_remote_start.to_string(),
                &expected_remote_use.to_string(),
                "8",
                "skill summary",
            ),
            row("-", "-", "9", "MCP plugin:tools:api, tools not counted"),
            row(
                &expected_cmd_start.to_string(),
                &expected_cmd_use.to_string(),
                "9",
                "command tools:status",
            ),
            row(
                &expected_plug_skill_start.to_string(),
                &expected_plug_skill_use.to_string(),
                "9",
                "skill tools:deploy",
            ),
            row(
                &expected_agent_start.to_string(),
                &expected_agent_use.to_string(),
                "9",
                "subagent tools:reviewer",
            ),
            row("-", "-", "10", "MCP github, tools not counted"),
            row("-", "-", "11", "MCP local, tools not counted"),
            row(&expected_ap_tools.to_string(), "-", "-", "ap's own tools"),
        ]
    );

    let total = expected_system
        + expected_prompt
        + expected_pdf_start
        + expected_forms_start
        + expected_remote_start
        + expected_cmd_start
        + expected_plug_skill_start
        + expected_agent_start
        + expected_ap_tools;
    let last = out.last().unwrap();
    let mut last_words = last.split_whitespace();
    assert_eq!(last_words.next(), Some(total.to_string().as_str()));
    assert!(!last.contains(" - "), "total row holds no dashes: {last:?}");
    assert!(
        last.contains("estimated") && last.contains("without the harness's own prompt and tools"),
        "{last:?}"
    );

    // An error (such as a broken `SKILL.md`) makes `ap lint --cost` exit 1.
    scratch.write(&[
        ("Agentfile", "AGENT codex:0.171.0\nSKILL ./broken\n"),
        ("broken/SKILL.md", "# No front matter\n"),
    ]);
    let failed = scratch.ap(&["lint", "--cost"]);
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    assert!(failed.stdout.is_empty(), "{failed:?}");
    assert!(stderr(&failed).starts_with("Agentfile:2: "), "{failed:?}");
}

// spec(ap lint): The table has a row for each part that the harness takes, in the order of their lines, then of their names: the `SYSTEM` text, a `PROMPT`, each skill, command, and subagent, and each MCP server.
#[test]
fn cost_matches_each_harness_loaded_parts_and_omits_untaken_parts() {
    let scratch = Scratch::new("cost-harnesses");
    let sys = "Follow every rule.\n";
    let prompt = "Start now.\n";
    let alpha = "---\nname: alpha\ndescription: Does alpha.\n---\nAlpha body.\n";
    let synced = "---\nname: synced\ndescription: Synced skill.\n---\nSynced body.\n";
    let cmd = "---\ndescription: Check status.\n---\nRun checks now.\n";
    let reviewer = "---\nname: reviewer\ndescription: Reviews code.\n---\nReview body.\n";
    let reserved_self = "---\nname: self\ndescription: Reserved.\n---\nSelf body.\n";
    let plug_skill = "---\nname: deploy\ndescription: Deploys.\n---\nDeploy body.\n";
    let plug_mcp = r#"{"mcpServers":{"http_srv":{"type":"http","url":"https://h.example.com/mcp"},"sse_srv":{"type":"sse","url":"https://s.example.com/sse"}}}"#;

    scratch.write(&[
        ("sys.md", sys),
        ("prompt.md", prompt),
        ("skills/alpha/SKILL.md", alpha),
        ("skills/synced/SKILL.md", synced),
        ("tools/.claude-plugin/plugin.json", "{\"name\":\"tools\"}\n"),
        ("tools/skills/deploy/SKILL.md", plug_skill),
        ("tools/commands/status.md", cmd),
        ("tools/agents/reviewer.md", reviewer),
        ("tools/agents/self.md", reserved_self),
        ("tools/.mcp.json", plug_mcp),
    ]);

    let run_for = |harness: &str| {
        let agentfile = format!(
            "AGENT {harness}\nSYSTEM ./sys.md\nPROMPT ./prompt.md\nSKILL ./skills\nPLUGIN ./tools\n"
        );
        scratch.write(&[("Agentfile", &agentfile)]);
        let output = scratch.ap(&["lint", "--cost"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{harness}: {}",
            stderr(&output)
        );
        assert!(
            output.stderr.is_empty(),
            "{harness}: unexpected stderr: {}",
            stderr(&output)
        );
        stdout_lines(&output)
    };

    let sys_tokens = lint::tokens(sys.as_bytes()).to_string();
    let prompt_tokens = lint::tokens(prompt.as_bytes()).to_string();
    let alpha_start = lint::tokens(b"alpha: Does alpha.").to_string();
    let alpha_use = lint::tokens(b"Alpha body.\n").to_string();
    let cmd_use = lint::tokens(b"Run checks now.\n").to_string();

    // Claude takes SYSTEM, PROMPT, alpha (not synced), plugin skill, command
    // (SummaryAtStart), both subagents, and both HTTP and SSE MCP servers.
    let claude = run_for("claude");
    let claude_rows: Vec<_> = claude[1..claude.len() - 1]
        .iter()
        .map(|row| parse_cost_row(row))
        .collect();
    assert!(claude_rows.iter().any(|(_, _, _, w)| *w == "SYSTEM"));
    assert!(claude_rows.iter().any(|(_, _, _, w)| *w == "PROMPT"));
    assert!(
        claude_rows
            .iter()
            .any(|(s, u, _, w)| *w == "skill alpha" && *s == alpha_start && *u == alpha_use)
    );
    assert!(!claude_rows.iter().any(|(_, _, _, w)| *w == "skill synced"));
    assert!(
        claude_rows
            .iter()
            .any(|(s, u, _, w)| *w == "command tools:status" && *s != "-" && *u == cmd_use)
    );
    assert!(
        claude_rows
            .iter()
            .any(|(_, _, _, w)| *w == "subagent tools:reviewer")
    );
    assert!(
        claude_rows
            .iter()
            .any(|(_, _, _, w)| *w == "subagent tools:self")
    );
    assert!(
        claude_rows
            .iter()
            .any(|(_, _, _, w)| *w == "MCP plugin:tools:http_srv, tools not counted")
    );
    assert!(
        claude_rows
            .iter()
            .any(|(_, _, _, w)| *w == "MCP plugin:tools:sse_srv, tools not counted")
    );

    // Codex takes SYSTEM, PROMPT, both alpha and synced, plugin skill, and
    // HTTP MCP server only — NO command, NO subagent, NO SSE MCP server.
    let codex = run_for("codex");
    let codex_rows: Vec<_> = codex[1..codex.len() - 1]
        .iter()
        .map(|row| parse_cost_row(row))
        .collect();
    assert!(
        codex_rows
            .iter()
            .any(|(s, _, _, w)| *w == "SYSTEM" && *s == sys_tokens)
    );
    assert!(
        codex_rows
            .iter()
            .any(|(s, _, _, w)| *w == "PROMPT" && *s == prompt_tokens)
    );
    assert!(
        codex_rows
            .iter()
            .any(|(s, u, _, w)| *w == "skill alpha" && *s == alpha_start && *u == alpha_use)
    );
    assert!(codex_rows.iter().any(|(_, _, _, w)| *w == "skill synced"));
    assert!(
        codex_rows
            .iter()
            .any(|(_, _, _, w)| *w == "skill tools:deploy")
    );
    assert!(
        !codex_rows
            .iter()
            .any(|(_, _, _, w)| w.starts_with("command "))
    );
    assert!(
        !codex_rows
            .iter()
            .any(|(_, _, _, w)| w.starts_with("subagent "))
    );
    assert!(
        codex_rows
            .iter()
            .any(|(_, _, _, w)| *w == "MCP http_srv, tools not counted")
    );
    assert!(!codex_rows.iter().any(|(_, _, _, w)| w.contains("sse_srv")));

    // Antigravity takes SYSTEM, PROMPT, alpha + synced, plugin skill, non-reserved
    // subagent `reviewer` (omitting reserved `self`), HTTP MCP server only —
    // NO command, NO SSE MCP server.
    let agy = run_for("antigravity");
    let agy_rows: Vec<_> = agy[1..agy.len() - 1]
        .iter()
        .map(|row| parse_cost_row(row))
        .collect();
    assert!(
        agy_rows
            .iter()
            .any(|(s, _, _, w)| *w == "SYSTEM" && *s == sys_tokens)
    );
    assert!(
        agy_rows
            .iter()
            .any(|(s, _, _, w)| *w == "PROMPT" && *s == prompt_tokens)
    );
    assert!(
        agy_rows
            .iter()
            .any(|(s, u, _, w)| *w == "skill alpha" && *s == alpha_start && *u == alpha_use)
    );
    assert!(agy_rows.iter().any(|(_, _, _, w)| *w == "skill synced"));
    assert!(
        agy_rows
            .iter()
            .any(|(_, _, _, w)| *w == "skill tools:deploy")
    );
    assert!(
        !agy_rows
            .iter()
            .any(|(_, _, _, w)| w.starts_with("command "))
    );
    assert!(
        agy_rows
            .iter()
            .any(|(s, _, _, w)| *w == "subagent reviewer" && *s != "-")
    );
    assert!(!agy_rows.iter().any(|(_, _, _, w)| *w == "subagent self"));
    assert!(
        agy_rows
            .iter()
            .any(|(_, _, _, w)| *w == "MCP tools_http_srv, tools not counted")
    );
    assert!(!agy_rows.iter().any(|(_, _, _, w)| w.contains("sse_srv")));

    // OpenCode takes SYSTEM, PROMPT, alpha + synced, plugin skill (`deploy`),
    // command (`tools/status`, loaded OnUse only so START is `-`), subagents,
    // and HTTP MCP server only — NO SSE MCP server and NO missing-version warning.
    let oc = run_for("opencode");
    let oc_rows: Vec<_> = oc[1..oc.len() - 1]
        .iter()
        .map(|row| parse_cost_row(row))
        .collect();
    assert!(
        oc_rows
            .iter()
            .any(|(s, _, _, w)| *w == "SYSTEM" && *s == sys_tokens)
    );
    assert!(
        oc_rows
            .iter()
            .any(|(s, _, _, w)| *w == "PROMPT" && *s == prompt_tokens)
    );
    assert!(
        oc_rows
            .iter()
            .any(|(s, u, _, w)| *w == "skill alpha" && *s == alpha_start && *u == alpha_use)
    );
    assert!(oc_rows.iter().any(|(_, _, _, w)| *w == "skill synced"));
    assert!(oc_rows.iter().any(|(_, _, _, w)| *w == "skill deploy"));
    assert!(
        oc_rows
            .iter()
            .any(|(s, u, _, w)| *w == "command tools/status" && *s == "-" && *u == cmd_use),
        "{oc_rows:?}"
    );
    assert!(
        oc_rows
            .iter()
            .any(|(s, _, _, w)| *w == "subagent tools/reviewer" && *s != "-")
    );
    assert!(
        oc_rows
            .iter()
            .any(|(_, _, _, w)| *w == "MCP http_srv, tools not counted")
    );
    assert!(!oc_rows.iter().any(|(_, _, _, w)| w.contains("sse_srv")));
}

// spec(ap lint): After the parts comes a row for the tools of `ap`'s own server.
// spec(ap lint): It counts the tools that the server offers this agent, and is missing when the server offers none (see [MCP](#mcp)).
#[test]
fn cost_counts_ap_own_tools_by_policy_and_desktop_tier() {
    let scratch = Scratch::new("cost-ap-tools");
    let sys_tokens = lint::tokens(b"Be brief.\n");

    let run = |agentfile: &str| {
        scratch.write(&[("Agentfile", agentfile)]);
        let output = scratch.ap(&["lint", "--cost"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert!(output.stderr.is_empty(), "{}", stderr(&output));
        stdout_lines(&output)
    };

    // Minimal or standard with no allowed agent -> no `ap's own tools` row.
    for agentfile in [
        "AGENT claude\nOS minimal\nSYSTEM Be brief.\n",
        "AGENT claude\nOS standard\nSYSTEM Be brief.\n",
        "AGENT claude\nOS minimal\nPOLICY -\nSYSTEM Be brief.\n",
        "AGENT claude\nOS minimal\nPOLICY +helper\nPOLICY -helper\nSYSTEM Be brief.\n",
    ] {
        let out = run(agentfile);
        assert!(
            !out.iter().any(|line| line.contains("ap's own tools")),
            "{agentfile}\n{out:?}"
        );
        assert!(
            out.last()
                .unwrap()
                .trim_start()
                .starts_with(&sys_tokens.to_string())
        );
    }

    // `OS minimal` with `POLICY` allowing an agent -> agent tools only, after
    // parts and before total.
    let agent_only = run("AGENT claude\nOS minimal\nPOLICY +helper\nSYSTEM Be brief.\n");
    let expected_agents = lint::tokens(
        ap::adapter::offered_tools_json(mcp::Offered {
            computer: false,
            agents: true,
        })
        .as_bytes(),
    );
    let sys_str = sys_tokens.to_string();
    let expected_agents_str = expected_agents.to_string();
    let rows: Vec<_> = agent_only[1..agent_only.len() - 1]
        .iter()
        .map(|row| parse_cost_row(row))
        .collect();
    assert_eq!(
        rows,
        vec![
            (sys_str.as_str(), "-", "4", "SYSTEM"),
            (expected_agents_str.as_str(), "-", "-", "ap's own tools"),
        ]
    );
    assert!(
        agent_only
            .last()
            .unwrap()
            .trim_start()
            .starts_with(&(sys_tokens + expected_agents).to_string())
    );

    // Default tier (`OS desktop`) or explicit `OS desktop` alone -> computer-use
    // tools only.
    let expected_computer = lint::tokens(
        ap::adapter::offered_tools_json(mcp::Offered {
            computer: true,
            agents: false,
        })
        .as_bytes(),
    );
    let expected_computer_str = expected_computer.to_string();
    for (agentfile, sys_line) in [
        ("AGENT claude\nSYSTEM Be brief.\n", "2"),
        ("AGENT claude\nOS desktop\nSYSTEM Be brief.\n", "3"),
    ] {
        let desktop_only = run(agentfile);
        let rows: Vec<_> = desktop_only[1..desktop_only.len() - 1]
            .iter()
            .map(|row| parse_cost_row(row))
            .collect();
        assert_eq!(
            rows,
            vec![
                (sys_str.as_str(), "-", sys_line, "SYSTEM"),
                (expected_computer_str.as_str(), "-", "-", "ap's own tools"),
            ]
        );
    }

    // OS desktop + POLICY + -> both sets of tools.
    let both = run("AGENT claude\nOS desktop\nPOLICY +\nSYSTEM Be brief.\n");
    let expected_both = lint::tokens(
        ap::adapter::offered_tools_json(mcp::Offered {
            computer: true,
            agents: true,
        })
        .as_bytes(),
    );
    assert!(expected_both > expected_computer && expected_both > expected_agents);
    let expected_both_str = expected_both.to_string();
    let rows: Vec<_> = both[1..both.len() - 1]
        .iter()
        .map(|row| parse_cost_row(row))
        .collect();
    assert_eq!(
        rows,
        vec![
            (sys_str.as_str(), "-", "4", "SYSTEM"),
            (expected_both_str.as_str(), "-", "-", "ap's own tools"),
        ]
    );
}

// spec(ap lint): A part with a file past the size that `ap lint` reads has a row that says so, with `-` for its counts.
// spec(ap lint): A source that is not checked has a row that says so, beside its `not checked` warning.
#[test]
fn cost_handles_oversized_files_and_not_checked_sources() {
    let scratch = Scratch::new("cost-oversized-unchecked");
    let outside_dir = scratch.root.join("outside-mcp");
    fs::create_dir_all(&outside_dir).unwrap();
    fs::write(outside_dir.join(".mcp.json"), "{\"mcpServers\":{}}\n").unwrap();
    let outside_plugin = scratch.root.join("outside-plugin");
    fs::create_dir_all(outside_plugin.join(".claude-plugin")).unwrap();
    fs::write(
        outside_plugin.join(".claude-plugin/plugin.json"),
        "{\"name\":\"ext\"}\n",
    )
    .unwrap();

    let agentfile = format!(
        "\
AGENT codex
OS minimal
SYSTEM ./big-sys.md
PROMPT ./big-prompt.md
SKILL ./skills
SKILL skillful/unpinned/alpha@main
MCP {}
PLUGIN {}
",
        outside_dir.display(),
        outside_plugin.display(),
    );
    scratch.write(&[
        ("Agentfile", &agentfile),
        (
            "big-sys.md",
            &padded("Be brief.\n".to_string(), MAX_FILE + 1),
        ),
        ("big-prompt.md", &padded("Go.\n".to_string(), MAX_FILE + 1)),
        (
            "skills/big/SKILL.md",
            &padded(skill_md("big", "Too big.\n"), MAX_FILE + 1),
        ),
        ("skills/small/SKILL.md", &skill_md("small", "Fits.\n")),
    ]);

    let output = scratch.ap(&["lint", "--cost"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let err = lines(&output);
    // No rule findings (`system-size`, `skill-size`) on stderr.
    assert!(
        !err.iter()
            .any(|line| line.contains("system-size:") || line.contains("skill-size:")),
        "{err:?}"
    );
    // `not checked` warnings are printed on stderr.
    assert!(
        err.iter()
            .any(|line| line.starts_with("Agentfile:4: warning: not checked:")),
        "{err:?}"
    );
    assert!(
        err.iter()
            .any(|line| line.starts_with("Agentfile:6: warning: not checked:")),
        "{err:?}"
    );
    assert!(
        err.iter()
            .any(|line| line.starts_with("Agentfile:7: warning: not checked:")),
        "{err:?}"
    );
    assert!(
        err.iter()
            .any(|line| line.starts_with("Agentfile:8: warning: not checked:")),
        "{err:?}"
    );

    let out = stdout_lines(&output);
    let rows: Vec<_> = out[1..out.len() - 1]
        .iter()
        .map(|row| parse_cost_row(row))
        .collect();
    let small_start = lint::tokens(b"small: Does small things.").to_string();
    let small_use = lint::tokens(b"Fits.\n").to_string();
    let outside_mcp_row = format!("MCP {}, not checked", outside_dir.display());
    let outside_plugin_row = format!("PLUGIN {}, not checked", outside_plugin.display());
    assert_eq!(
        rows,
        vec![
            ("-", "-", "3", "SYSTEM, over 1 MiB"),
            ("-", "-", "4", "PROMPT, over 1 MiB"),
            ("-", "-", "5", "skill big, over 1 MiB"),
            (small_start.as_str(), small_use.as_str(), "5", "skill small"),
            (
                "-",
                "-",
                "6",
                "SKILL https://github.com/skillful/unpinned/alpha@main, not checked"
            ),
            ("-", "-", "7", outside_mcp_row.as_str()),
            ("-", "-", "8", outside_plugin_row.as_str()),
        ]
    );
    // Only the readable `small` skill contributes to the total.
    assert!(out.last().unwrap().trim_start().starts_with(&small_start));

    // An oversized Agentfile itself gets a `not checked` row beside its warning.
    scratch.write(&[(
        "Agentfile",
        &padded("AGENT claude\n".to_string(), MAX_FILE + 1),
    )]);
    let huge_af = scratch.ap(&["lint", "--cost"]);
    assert_eq!(huge_af.status.code(), Some(0), "{}", stderr(&huge_af));
    assert_eq!(
        lines(&huge_af),
        [
            "Agentfile:1: warning: not checked: Agentfile is over 1 MiB, the most that `ap lint` reads"
        ]
    );
    let huge_rows = stdout_lines(&huge_af);
    assert_eq!(
        parse_cost_row(&huge_rows[1]),
        ("-", "-", "1", "Agentfile, not checked")
    );
}

// spec(ap lint): It reads no secret's value, no credential that `AUTH` reads, and no host variable that an `ENV` value reads.
#[test]
fn cost_escapes_source_chosen_names_reads_no_secrets_and_writes_nothing() {
    let scratch = Scratch::new("cost-safety-escape");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();

    // Secret command writes a marker if anything executes it.
    let marker = scratch.root.join("secret-read");
    let command = scratch.root.join("secret.sh");
    fs::write(
        &command,
        format!("#!/bin/sh\n: > '{}'\necho top-secret\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(&command, fs::Permissions::from_mode(0o755)).unwrap();
    let set = scratch.ap(&[
        "secret",
        "set",
        "API_TOKEN",
        "--command",
        command.to_str().unwrap(),
    ]);
    assert_eq!(set.status.code(), Some(0), "{set:?}");

    // Plugin with control characters and bidi override in chosen names.
    let bad_cmd = "bad\x1b[31m\u{202e}cmd";
    let bad_agent = "ag\x1b[32m\u{202e}ent";
    let bad_mcp = "srv\x1b[33m\u{202e}name";
    let manifest = format!(
        r#"{{"name":"tools","commands":{{"{}":{{"content":"Run.\n"}}}}}}"#,
        bad_cmd.replace('\x1b', "\\u001b")
    );
    let agent_md = format!("---\nname: \"{bad_agent}\"\ndescription: Escaped.\n---\nGo.\n");
    let mcp_json = format!(
        r#"{{"mcpServers":{{"{}":{{"type":"http","url":"https://mcp.example.com/mcp"}}}}}}"#,
        bad_mcp.replace('\x1b', "\\u001b")
    );

    let agentfile = format!(
        "\
AGENT claude
AUTH key
SECRET API_TOKEN visible
ENV REGION $REGION
SYSTEM Be brief.
PLUGIN ./tools
MCP ./local-mcp
SKILL https://127.0.0.1:{port}/skills.git
"
    );
    scratch.write(&[
        ("Agentfile", &agentfile),
        ("tools/.claude-plugin/plugin.json", &manifest),
        ("tools/agents/one.md", &agent_md),
        ("local-mcp/.mcp.json", &mcp_json),
    ]);
    let before = snapshot(&scratch.root);

    let output = scratch
        .command(&scratch.agent(), &["lint", "--cost"])
        .env("ANTHROPIC_API_KEY", "sk-should-not-be-read")
        .env("REGION", "should-not-be-read")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    let out = stdout(&output);
    assert!(
        !out.contains('\x1b') && !out.contains('\u{202e}'),
        "raw control/bidi bytes in stdout: {out:?}"
    );
    assert!(
        out.contains(r"command tools:bad\u{1b}[31m\u{202e}cmd"),
        "{out}"
    );
    assert!(
        out.contains(r"subagent tools:ag\u{1b}[32m\u{202e}ent"),
        "{out}"
    );
    assert!(
        out.contains(r"MCP srv\u{1b}[33m\u{202e}name, tools not counted"),
        "{out}"
    );
    assert!(!out.contains("sk-should-not-be-read"), "{out}");
    assert!(!out.contains("should-not-be-read"), "{out}");
    assert!(!out.contains("top-secret"), "{out}");

    // Nothing written to disk/store/cache, no secret read, no network connection.
    assert_eq!(snapshot(&scratch.root), before);
    assert!(!marker.exists());
    let accepted = listener.accept().map(|_| ());
    assert_eq!(
        accepted.map_err(|error| error.kind()),
        Err(io::ErrorKind::WouldBlock)
    );
}

// spec(ap lint): `--cost` with `--strict` is bad usage.
#[test]
fn cost_with_strict_is_bad_usage() {
    let scratch = Scratch::new("cost-strict-usage");
    scratch.write(&[("Agentfile", "AGENT claude\n")]);
    for args in [
        &["lint", "--cost", "--strict"][..],
        &["lint", "--strict", "--cost"][..],
        &["lint", "--cost", "--cost"][..],
    ] {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert!(
            stderr(&output).contains("ap lint [--strict] [--cost] [dir]"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn cost_measures_large_command_and_subagent_bodies_past_front_matter_bound() {
    let scratch = Scratch::new("cost-large-components");
    let big_cmd_body = format!("{}\n", "c".repeat(80_000));
    let big_agent_body = format!("{}\n", "a".repeat(90_000));
    scratch.write(&[
        ("Agentfile", "AGENT claude\nOS minimal\nPLUGIN ./tools\n"),
        ("tools/.claude-plugin/plugin.json", "{\"name\":\"tools\"}\n"),
        (
            "tools/commands/big.md",
            &format!("---\ndescription: Big command.\n---\n{big_cmd_body}"),
        ),
        (
            "tools/agents/deep.md",
            &format!("---\nname: deep\ndescription: Big agent.\n---\n{big_agent_body}"),
        ),
    ]);
    let output = scratch.ap(&["lint", "--cost"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(output.stderr.is_empty(), "{}", stderr(&output));
    let out = stdout_lines(&output);
    let rows: Vec<_> = out[1..out.len() - 1]
        .iter()
        .map(|row| parse_cost_row(row))
        .collect();
    let cmd_start = lint::tokens(b"tools:big: Big command.").to_string();
    let cmd_use = lint::tokens(big_cmd_body.as_bytes()).to_string();
    let agent_start = lint::tokens(b"tools:deep: Big agent.").to_string();
    let agent_use = lint::tokens(big_agent_body.as_bytes()).to_string();
    assert_eq!(
        rows,
        vec![
            (
                cmd_start.as_str(),
                cmd_use.as_str(),
                "3",
                "command tools:big"
            ),
            (
                agent_start.as_str(),
                agent_use.as_str(),
                "3",
                "subagent tools:deep"
            ),
        ]
    );
}

/// A marketplace's plugins cost the same from a remote source as from a local
/// one, down to a skill of each that is past the size, by one name. One that
/// isn't read has a row that says so.
// spec(ap lint): A part with a file past the size that `ap lint` reads has a row that says so, with `-` for its counts.
// spec(ap lint): A source that is not checked has a row that says so, beside its `not checked` warning.
#[test]
fn cost_measures_a_remote_plugin_as_a_local_one() {
    let scratch = Scratch::new("cost-remote-plugin");
    let marketplace = r#"{"name":"mkt","owner":{"name":"Me"},"plugins":[
{"name":"alpha","source":"./alpha"},{"name":"beta","source":"./beta"}]}"#;
    let big = padded(skill_md("big", "Oversized.\n"), MAX_FILE + 1);
    let small = skill_md("small", "Fits.\n");
    let files = [
        (".claude-plugin/marketplace.json", marketplace),
        ("alpha/skills/big/SKILL.md", &big),
        ("alpha/skills/small/SKILL.md", &small),
        (
            "alpha/commands/run.md",
            "---\ndescription: Run.\n---\nRun it.\n",
        ),
        // `ap` opens any `SKILL.md`, however large, and this one is a command.
        ("alpha/commands/huge/SKILL.md", &big),
        ("beta/skills/big/SKILL.md", &big),
        (
            "beta/agents/look.md",
            "---\nname: look\ndescription: Looks.\n---\nLook at it.\n",
        ),
        (
            "beta/.mcp.json",
            r#"{"mcpServers":{"docs":{"command":"docs"}}}"#,
        ),
    ];
    let url = "https://github.com/plugged/mkt";
    let commits = cached(&scratch, url, &[&files], false);
    for (path, text) in files {
        scratch.write(&[(&format!("mkt/{path}"), text)]);
    }
    let costs = |harness: &str, source: &str, unread: &str| {
        let agentfile =
            format!("AGENT {harness}\nOS minimal\nPLUGIN {source} alpha beta\n{unread}");
        scratch.write(&[
            ("Agentfile", &agentfile),
            (
                "Agentfile.lock",
                &format!("LOCK 1\nSOURCE {url} main refs/heads/main {}\n", commits[0]),
            ),
        ]);
        let output = scratch.ap(&["lint", "--cost"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(lines(&output).len(), usize::from(!unread.is_empty()));
        stdout_lines(&output)
    };
    // Claude Code takes commands and subagents, and never loads either `big`.
    let of_claude = [
        "MCP plugin:beta:docs, tools not counted",
        "command alpha:huge, over 1 MiB",
        "command alpha:run",
        "skill alpha:small",
        "subagent beta:look",
    ];
    let of_codex = [
        "MCP docs, tools not counted",
        "skill alpha:big, over 1 MiB",
        "skill alpha:small",
        "skill beta:big, over 1 MiB",
    ];
    for (harness, rows) in [("claude", &of_claude[..]), ("codex", &of_codex)] {
        let local = costs(harness, "./mkt", "");
        let what: Vec<&str> = (local[1..local.len() - 1].iter())
            .map(|row| parse_cost_row(row).3)
            .collect();
        assert_eq!(what, rows, "{harness}");
        assert_eq!(costs(harness, "plugged/mkt@main", ""), local, "{harness}");
    }

    let gone = costs("claude", "plugged/mkt@main", "PLUGIN plugged/gone/x@main\n");
    let row = gone.iter().find(|row| row.contains("not checked"));
    assert_eq!(
        parse_cost_row(row.expect("no row for what isn't checked")),
        (
            "-",
            "-",
            "4",
            "PLUGIN https://github.com/plugged/gone/x@main, not checked"
        )
    );
}

#[test]
fn cost_handles_claude_non_strict_command_yaml_and_multi_plugin_marketplace_oversized_skills() {
    let scratch = Scratch::new("cost-review-edge-cases");

    // Claude Code command with YAML list `allowed-tools`, unquoted colon in
    // `description`, and `:\t` tab separator still counts its description. In
    // `notes`, a line of two `\u{3000}`, which YAML doesn't take as spaces, ends
    // the block scalar, and the front matter doesn't parse. Claude Code 2.1.323
    // then loads no description from it, so only the command's name counts.
    let cmd_body = "Deploy cleanly.\n";
    let cmd_colon =
        format!("---\nallowed-tools: [Read, Bash]\ndescription: Deploy: prod\n---\n{cmd_body}");
    let cmd_tab = format!("---\ndescription:\tCheck: health\n---\n{cmd_body}");
    let cmd_block = format!(
        "---\nallowed-tools: [Read]\ndescription: |\n    Line one.\n\u{3000}\u{3000}\n    Line two.\n---\n{cmd_body}"
    );

    // Multi-plugin marketplace with a gitignored Claude marketplace manifest
    // (so Codex manifest is used) and oversized skills of the same bare name
    // `big` in both `alpha` and `beta`.
    let codex_marketplace = r#"{"name":"mkt","plugins":[{"name":"alpha","source":{"source":"local","path":"./alpha"}},{"name":"beta","source":{"source":"local","path":"./beta"}}]}"#;
    let ignored_claude_marketplace = r#"{"name":"ignored","plugins":[]}"#;

    scratch.write(&[
        (
            "Agentfile",
            "AGENT claude\nOS minimal\nPLUGIN ./tools\nPLUGIN ./mkt alpha beta\n",
        ),
        ("tools/.claude-plugin/plugin.json", "{\"name\":\"tools\"}\n"),
        ("tools/commands/deploy.md", &cmd_colon),
        ("tools/commands/health.md", &cmd_tab),
        ("tools/commands/notes.md", &cmd_block),
        ("mkt/.gitignore", ".claude-plugin/\n"),
        (
            "mkt/.claude-plugin/marketplace.json",
            ignored_claude_marketplace,
        ),
        ("mkt/.agents/plugins/marketplace.json", codex_marketplace),
        (
            "mkt/alpha/.claude-plugin/plugin.json",
            "{\"name\":\"alpha\"}\n",
        ),
        (
            "mkt/alpha/skills/big/SKILL.md",
            &padded(skill_md("big", "Oversized alpha.\n"), MAX_FILE + 1),
        ),
        (
            "mkt/alpha/commands/run.md",
            "---\ndescription: Run.\n---\nRun.\n",
        ),
        (
            "mkt/beta/.claude-plugin/plugin.json",
            "{\"name\":\"beta\"}\n",
        ),
        (
            "mkt/beta/skills/big/SKILL.md",
            &padded(skill_md("big", "Oversized beta.\n"), MAX_FILE + 1),
        ),
    ]);

    let output = scratch.ap(&["lint", "--cost"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(output.stderr.is_empty(), "{}", stderr(&output));

    let out = stdout_lines(&output);
    let rows: Vec<_> = out[1..out.len() - 1]
        .iter()
        .map(|row| parse_cost_row(row))
        .collect();
    let deploy_start = lint::tokens(b"tools:deploy: Deploy: prod").to_string();
    let health_start = lint::tokens(b"tools:health: Check: health").to_string();
    let notes_start = lint::tokens(b"tools:notes").to_string();
    let cmd_use = lint::tokens(cmd_body.as_bytes()).to_string();
    let run_start = lint::tokens(b"alpha:run: Run.").to_string();
    let run_use = lint::tokens(b"Run.\n").to_string();
    assert_eq!(
        rows,
        vec![
            (
                deploy_start.as_str(),
                cmd_use.as_str(),
                "3",
                "command tools:deploy"
            ),
            (
                health_start.as_str(),
                cmd_use.as_str(),
                "3",
                "command tools:health"
            ),
            (
                notes_start.as_str(),
                cmd_use.as_str(),
                "3",
                "command tools:notes"
            ),
            (
                run_start.as_str(),
                run_use.as_str(),
                "4",
                "command alpha:run"
            ),
        ]
    );

    // Claude Code never loads either `big`, and Codex loads both.
    let agentfile = "AGENT codex\nOS minimal\nPLUGIN ./mkt alpha beta\n";
    scratch.write(&[("Agentfile", agentfile)]);
    let output = scratch.ap(&["lint", "--cost"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let out = stdout_lines(&output);
    let rows: Vec<_> = out[1..out.len() - 1]
        .iter()
        .map(|row| parse_cost_row(row))
        .collect();
    assert_eq!(
        rows,
        [
            ("-", "-", "3", "skill alpha:big, over 1 MiB"),
            ("-", "-", "3", "skill beta:big, over 1 MiB"),
        ]
    );
}

/// An Agentfile whose cost `ap lint` counts, and one too long for it to read,
/// which has a table of its own.
fn costed() -> [String; 2] {
    [
        "AGENT claude\nSYSTEM Be brief.\n".to_string(),
        padded("AGENT claude\n".to_string(), MAX_FILE + 1),
    ]
}

// spec(Commands): `ap build`, `ap update`, and `ap lint --cost` do the same for their standard output, and exit with status 1 if they can't write it.
#[cfg(target_os = "linux")]
#[test]
fn a_cost_table_that_can_t_be_written_is_an_error() {
    let scratch = Scratch::new("cost-full");
    for agentfile in costed() {
        scratch.write(&[("Agentfile", &agentfile)]);
        let mut expected = lines(&scratch.ap(&["lint", "--cost"]));
        expected.push(
            "ap: can't write to standard output: No space left on device (os error 28)".to_string(),
        );
        let mut lint = scratch.command(&scratch.agent(), &["lint", "--cost"]);
        let output = lint.stdout(full()).output().unwrap();
        assert_eq!(lines(&output), expected);
        assert_eq!(output.status.code(), Some(1));
    }
}

// spec(Commands): `ap build`, `ap update`, and `ap lint --cost` do the same for their standard output, and exit with status 1 if they can't write it.
#[test]
fn a_cost_table_whose_reader_went_away_is_no_error() {
    let scratch = Scratch::new("cost-unread");
    for agentfile in costed() {
        scratch.write(&[("Agentfile", &agentfile)]);
        let read = scratch.ap(&["lint", "--cost"]);
        let mut lint = scratch.command(&scratch.agent(), &["lint", "--cost"]);
        let output = lint.stdout(unread()).output().unwrap();
        assert_eq!(lines(&output), lines(&read));
        assert_eq!(output.status.code(), Some(0));
    }
}
