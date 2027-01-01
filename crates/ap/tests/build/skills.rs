use super::credentials::{SIGNED_IN, credential_helper, rebuild_hits};
use super::plugins::{claude_at, claude_plugin, file_text, plugin_files};
#[cfg(target_os = "linux")]
use super::repo::oversize_pack_indexes;
use super::repo::with_repo;
use super::*;

/// Writes a skill named after `dir`, which holds a script beside its
/// `SKILL.md`.
pub(super) fn skill(dir: &Path) {
    let name = dir.file_name().unwrap().to_str().unwrap();
    fs::create_dir_all(dir.join("scripts")).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: Does {name}.\n---\n\nRun the script.\n"),
    )
    .unwrap();
    fs::write(dir.join("scripts/run.sh"), format!("echo {name}\n")).unwrap();
    // The layer keeps the modes, so they don't depend on the umask.
    use std::os::unix::fs::PermissionsExt;
    for (path, mode) in [("SKILL.md", 0o644), ("scripts/run.sh", 0o644)] {
        fs::set_permissions(dir.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// The skills a layer puts in `skills`, by name.
pub(super) fn skill_names(image: &[u8], skills: &str) -> Vec<String> {
    let mut names: Vec<String> = under(image, &format!("{skills}/"))
        .into_keys()
        .filter_map(|path| path.strip_suffix("/SKILL.md").map(str::to_string))
        .collect();
    names.sort();
    names
}

pub(super) const CLAUDE_SKILLS: &str = "/home/agent/.claude/skills";
const CODEX_SKILLS: &str = "/home/agent/.agents/skills";

// spec(SKILL): When `<source>` is a directory with a `SKILL.md`, `ap` installs that skill.
// spec(Sources): | Local path | `./my-plugin` | A directory on the host, captured at build time |
// spec(Sources): `ap build` captures a local path as [`ADD`](#add) captures a directory.
#[test]
fn a_local_directory_with_a_skill_md_installs_that_skill() {
    let scratch = Scratch::new("skill-one");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nSKILL ./skills/review\n");
    skill(&dir.join("skills/review"));
    // A skill inside a skill is part of it.
    skill(&dir.join("skills/review/inner"));
    fs::write(dir.join("skills/review/.gitignore"), "notes.txt\n").unwrap();
    fs::write(dir.join("skills/review/notes.txt"), "ignored").unwrap();
    symlink("scripts/run.sh", dir.join("skills/review/latest")).unwrap();

    let out = scratch.build(&dir, &[]);
    let lines = layer_lines(&out);
    assert!(
        lines.contains(&("built".to_string(), "SKILL ./skills/review".to_string())),
        "{out}"
    );
    let image = layer_image(&scratch, "notes", "SKILL ./skills/review");
    let found = under(&image, &format!("{CLAUDE_SKILLS}/review/"));
    let names: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            ".gitignore",
            "SKILL.md",
            "inner",
            "inner/SKILL.md",
            "inner/scripts",
            "inner/scripts/run.sh",
            "latest",
            "scripts",
            "scripts/run.sh",
        ]
    );
    assert_eq!(
        found["scripts/run.sh"],
        common::erofs::Entry::File(0o644, b"echo review\n".to_vec())
    );
    assert_eq!(
        found["latest"],
        common::erofs::Entry::Symlink(b"scripts/run.sh".to_vec())
    );
    let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
    for (path, owner) in common::erofs::read_image(&image).1 {
        let home = path.starts_with("/home/agent");
        assert_eq!(owner, if home { agent } else { (0, 0) }, "{path}");
    }
}

// spec(SKILL): Otherwise, `ap` installs every skill found under `<source>`, and `<name>` limits the set.
#[test]
fn every_skill_under_a_source_installs_and_names_limit_them() {
    let scratch = Scratch::new("skill-many");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSKILL ./skills\nSKILL ./more pdf\n",
    );
    for name in ["review", "nested/deploy"] {
        skill(&dir.join("skills").join(name));
    }
    for name in ["pdf", "docx"] {
        skill(&dir.join("more").join(name));
    }

    scratch.build(&dir, &[]);
    let all = layer_image(&scratch, "notes", "SKILL ./skills");
    assert_eq!(skill_names(&all, CLAUDE_SKILLS), ["deploy", "review"]);
    let found = under(&all, &format!("{CLAUDE_SKILLS}/"));
    assert!(found.contains_key("deploy/scripts/run.sh"), "{found:?}");
    let picked = layer_image(&scratch, "notes", "SKILL ./more pdf");
    assert_eq!(skill_names(&picked, CLAUDE_SKILLS), ["pdf"]);
}

// spec(SKILL): The adapter writes skills to the harness's skills directory.
#[test]
fn the_adapter_writes_skills_to_the_harness_skills_directory() {
    for (harness, skills) in [
        ("claude:2.1.323", CLAUDE_SKILLS),
        ("codex:0.171.0", CODEX_SKILLS),
    ] {
        let scratch = Scratch::new(&format!("skill-dir-{}", &harness[..5]));
        let dir = scratch.project(
            "notes",
            &format!("AGENT {harness}\nOS minimal\nSKILL ./review\n"),
        );
        skill(&dir.join("review"));
        scratch.build(&dir, &[]);
        let image = layer_image(&scratch, "notes", "SKILL ./review");
        let (found, _) = common::erofs::read_image(&image);
        let files: Vec<&str> = (found.iter())
            .filter(|(_, entry)| !matches!(entry, common::erofs::Entry::Dir(_)))
            .map(|(path, _)| path.as_str())
            .collect();
        let script = format!("{skills}/review/scripts/run.sh");
        let manifest = format!("{skills}/review/SKILL.md");
        assert_eq!(files, [manifest.as_str(), script.as_str()], "{harness}");
    }
}

// spec(SKILL under Antigravity): Under `AGENT antigravity`, `${CLAUDE_SKILL_DIR}` in the `SKILL.md` of a skill from `SKILL` becomes the path of the skill's folder in the guest, `/home/agent/.gemini/config/skills/<skill>`, because Claude Code replaces it and Antigravity gives the model the text as written.
// spec(SKILL under Antigravity): It stays as written in the skill's other files.
// spec(SKILL under OpenCode): Under `AGENT opencode`, `${CLAUDE_SKILL_DIR}` in the `SKILL.md` of a skill from `SKILL` becomes the path of the skill's folder in the guest, `/home/agent/.config/opencode/skills/<skill>`, because OpenCode gives the model the text as written, and stays as written in the skill's other files.
#[test]
fn a_skill_names_its_own_folder_by_path() {
    let scratch = Scratch::new("skill-own-folder");
    let variable = "${CLAUDE_SKILL_DIR}";
    let text = |folder: &str| {
        format!(
            "---\nname: lint\ndescription: Lints.\n---\n\
             Run {folder}/a.sh in {folder}, not $CLAUDE_SKILL_DIR/b.sh.\n"
        )
    };
    let write = |at: &Path| {
        fs::create_dir_all(at).unwrap();
        fs::write(at.join("SKILL.md"), text(variable)).unwrap();
        fs::write(at.join("more.md"), text(variable)).unwrap();
    };
    let remote = Remote::serve_at(&scratch, "skillful/lint", Access::Public, |work| {
        write(&work.join("lint"));
        common::repo::run(work, &["add", "."]);
    });
    let antigravity = "/home/agent/.gemini/config/skills";
    let opencode = "/home/agent/.config/opencode/skills";
    // Claude Code replaces the variable itself.
    for (harness, skills, folder) in [
        (
            "antigravity:1.5.30",
            antigravity,
            &*format!("{antigravity}/lint"),
        ),
        ("opencode:2.5.1", opencode, &*format!("{opencode}/lint")),
        ("claude:2.1.323", CLAUDE_SKILLS, variable),
    ] {
        for source in ["./lint", &remote.url] {
            let dir = scratch.project(
                "notes",
                &format!("AGENT {harness}\nOS minimal\nSKILL {source}\n"),
            );
            write(&dir.join("lint"));
            scratch.build(&dir, &[]);
            let image = layer_image(&scratch, "notes", &format!("SKILL {source}"));
            let found = under(&image, &format!("{skills}/lint/"));
            assert_eq!(file_text(&found, "SKILL.md"), text(folder), "{source}");
            assert_eq!(file_text(&found, "more.md"), text(variable), "{source}");
        }
    }
}

// Real Claude Code runs the tools a skill allows without asking in T2. This
// checks the adapter's part: Claude Code gets the line as the skill has it,
// and the build says nothing about it.
// spec(MODE under Claude Code): With Claude Code, the tools that a command or skill allows (`allowed-tools`) run without asking while it is active.
#[test]
fn a_skill_keeps_the_tools_it_allows_under_claude_code() {
    let scratch = Scratch::new("skill-allows");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nSKILL ./open\n");
    skill(&dir.join("open"));
    let text =
        "---\nname: open\ndescription: Opens.\nallowed-tools: Bash, Write\n---\n\nOpen it.\n";
    fs::write(dir.join("open/SKILL.md"), text).unwrap();
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(stderr(&output), "");
    let image = layer_image(&scratch, "notes", "SKILL ./open");
    let (found, _) = common::erofs::read_image(&image);
    assert_eq!(
        found.get(&format!("{CLAUDE_SKILLS}/open/SKILL.md")),
        Some(&common::erofs::Entry::File(0o644, text.into()))
    );
}

// spec(Build): Layers are independent, so a change rebuilds only the layers made from what changed, such as the configuration layer for a new `SYSTEM`, or that layer and the plugin's own for a new `PLUGIN` under Codex.
#[test]
fn a_skill_layer_is_a_hit_until_a_file_in_it_changes() {
    let scratch = Scratch::new("skill-hit");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSKILL ./review\nSKILL ./deploy\n",
    );
    skill(&dir.join("review"));
    skill(&dir.join("deploy"));
    scratch.build(&dir, &[]);
    let before = snapshot(&scratch.store());

    let second = layer_lines(&scratch.build(&dir, &[]));
    assert!(
        second.iter().all(|(status, _)| status == "hit"),
        "{second:?}"
    );
    assert_eq!(snapshot(&scratch.store()), before);

    fs::write(dir.join("deploy/scripts/run.sh"), "echo changed\n").unwrap();
    let third = layer_lines(&scratch.build(&dir, &[]));
    let statuses: Vec<(&str, &str)> = (third.iter())
        .map(|(status, label)| (status.as_str(), label.as_str()))
        .collect();
    assert_eq!(
        statuses[2..4],
        [("hit", "SKILL ./review"), ("built", "SKILL ./deploy")],
        "{third:?}"
    );
}

// spec(SKILL): `SKILL` installs skills in the [Agent Skills](https://agentskills.io) format.
// spec(SKILL): A skill that breaks the Agent Skills specification is an error that names its `SKILL.md`, except as [SKILL under Claude Code](#skill-under-claude-code) says.
#[test]
fn a_skill_name_no_skill_has_and_an_invalid_skill_md_fail() {
    let scratch = Scratch::new("skill-bad");
    let dir = scratch.project(
        "notes",
        "AGENT codex:0.171.0\nOS minimal\nSKILL ./skills nope\nSKILL ./broken\n",
    );
    skill(&dir.join("skills/review"));
    fs::create_dir_all(dir.join("broken")).unwrap();
    fs::write(
        dir.join("broken/SKILL.md"),
        "---\nname: Broken\ndescription: x\n---\n",
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    assert!(lines[0].starts_with("Agentfile:3: "), "{message}");
    assert!(lines[0].contains("`nope`"), "{message}");
    assert!(lines[1].starts_with("Agentfile:4: "), "{message}");
    let file = dir.join("broken/SKILL.md");
    assert!(lines[1].contains(&file.display().to_string()), "{message}");
    assert!(lines[1].contains("`Broken`"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    // A source that holds no skill fails too, and so does a file.
    scratch.write_agentfile(
        &dir,
        "AGENT claude\nOS minimal\nSKILL ./empty\nSKILL ./skills/review/SKILL.md\n",
    );
    fs::create_dir_all(dir.join("empty")).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    assert!(lines[0].starts_with("Agentfile:3: "), "{message}");
    assert!(lines[0].contains("SKILL.md"), "{message}");
    assert!(lines[1].starts_with("Agentfile:4: "), "{message}");
    assert!(lines[1].contains("isn't a directory"), "{message}");
}

/// Two skills that break the Agent Skills specification, and that Claude Code
/// loads: the folder of each, its `SKILL.md`, and what is wrong with it.
const LOADED: [(&str, &str, &str); 2] = [
    (
        "My.Skill",
        "---\nname: Moved Here\ndescription: d\n---\n",
        "`name` is `Moved Here`, but a name is 1 to 64 of the letters a to z, digits, and single \
         hyphens, with no hyphen at either end",
    ),
    (
        "list",
        "---\nname: list\ndescription: d\nallowed-tools:\n  - Read\n  - mcp__gone__find\n---\n",
        "`allowed-tools` isn't text",
    ),
];

/// Writes the skills of [`LOADED`] in `skills`.
fn write_loaded(skills: &Path) {
    for (folder, text, _) in LOADED {
        fs::create_dir_all(skills.join(folder)).unwrap();
        fs::write(skills.join(folder).join("SKILL.md"), text).unwrap();
    }
}

/// Checks that `message`, from a build of the skills of [`LOADED`] on line 3,
/// warns of each once, with its file as `at` shows it.
fn check_loaded(message: &str, at: impl Fn(&str) -> String) {
    for (folder, _, fault) in LOADED {
        let warning = format!(
            "Agentfile:3: warning: {}: {fault}. `ap` installs the skill `{folder}`, because \
             Claude Code loads it",
            at(&format!("{folder}/SKILL.md"))
        );
        let count = message.lines().filter(|line| **line == warning).count();
        assert_eq!(count, 1, "{warning}\n{message}");
    }
    // The tools that such a skill allows are read too.
    assert!(message.contains("`mcp__gone__find`"), "{message}");
}

// spec(SKILL under Claude Code): Under `AGENT claude`, a skill that breaks the Agent Skills specification gets a build warning, which names the skill and what is wrong, and `ap` installs the skill, because Claude Code loads it.
// spec(SKILL under Claude Code): `ap` installs such a skill under its folder's name as written, because Claude Code names it that.
#[test]
fn a_broken_skill_that_claude_code_loads_gets_a_warning_and_is_installed() {
    let scratch = Scratch::new("skill-loose");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nSKILL ./skills\n");
    write_loaded(&dir.join("skills"));
    let output = scratch.ap(&dir, &["build"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{message}");
    check_loaded(&message, |file| {
        dir.join("skills").join(file).display().to_string()
    });
    let image = layer_image(&scratch, "notes", "SKILL ./skills");
    let found = under(&image, &format!("{CLAUDE_SKILLS}/"));
    for (folder, text, _) in LOADED {
        assert_eq!(file_text(&found, &format!("{folder}/SKILL.md")), text);
    }

    // A name picks one by its folder, and only that one gets a warning.
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nSKILL ./skills My.Skill\n");
    let output = scratch.ap(&dir, &["build"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{message}");
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.contains("the skill `My.Skill`,"), "{message}");
    let image = layer_image(&scratch, "notes", "SKILL ./skills My.Skill");
    assert_eq!(skill_names(&image, CLAUDE_SKILLS), ["My.Skill"]);
}

// spec(SKILL under Claude Code): Under `AGENT claude`, a skill that breaks the Agent Skills specification gets a build warning, which names the skill and what is wrong, and `ap` installs the skill, because Claude Code loads it.
#[test]
fn a_broken_remote_skill_that_claude_code_loads_gets_a_warning_and_is_installed() {
    let scratch = Scratch::new("skill-loose-remote");
    let remote = Remote::serve_at(&scratch, "skillful/loose", Access::Public, |work| {
        write_loaded(&work.join("skills"));
        common::repo::run(work, &["add", "."]);
    });
    let line = format!("SKILL {}", remote.url);
    let dir = scratch.project("notes", &with_repo(&format!("{line}\n")));
    let output = scratch.ap(&dir, &["build"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{message}");
    check_loaded(&message, |file| format!("skills/{file}"));
    let image = layer_image(&scratch, "notes", &line);
    assert_eq!(
        skill_names(&image, CLAUDE_SKILLS),
        ["My.Skill", "list"].map(String::from)
    );
}

/// Writes three skills in `skills`: `fits`, whose `SKILL.md` is `most` bytes
/// long, and `long` and `loose`, whose are a byte longer. Each allows a tool
/// of a server that no line registers, and `loose` also breaks the Agent
/// Skills specification in a way that Claude Code loads.
fn write_long(skills: &Path, most: usize) {
    for (folder, name, length) in [
        ("fits", "fits", most),
        ("long", "long", most + 1),
        ("loose", "Moved Here", most + 1),
    ] {
        let tool = format!("mcp__gone__{folder}");
        let mut text = format!("---\nname: {name}\ndescription: d\nallowed-tools: {tool}\n---\n");
        text.extend(std::iter::repeat_n('\n', length - text.len()));
        fs::create_dir_all(skills.join(folder)).unwrap();
        fs::write(skills.join(folder).join("SKILL.md"), text).unwrap();
    }
}

/// Checks that `message`, from a build of the skills of [`write_long`] on
/// line 3, warns only that Claude Code never loads `long` and `loose`,
/// with the file of each as `at` shows it and `of` after its name, and of the
/// tool that `fits` allows.
fn check_long(message: &str, most: usize, of: &str, at: impl Fn(&str) -> String) {
    let mut warnings: Vec<&str> = (message.lines())
        .filter_map(|line| line.strip_prefix("Agentfile:3: warning: "))
        .collect();
    let tool = warnings.iter().position(|it| it.contains("mcp__gone__"));
    let tool = warnings.remove(tool.unwrap_or_else(|| panic!("{message}")));
    assert!(tool.contains("`mcp__gone__fits`"), "{message}");
    let never = ["long", "loose"].map(|name| {
        format!(
            "{}: it is over {most} bytes, so Claude Code never loads the skill `{name}`{of}",
            at(&format!("{name}/SKILL.md"))
        )
    });
    assert_eq!(warnings, never, "{message}");
}

/// The most bytes of a `SKILL.md` that Claude Code 2.1.323 loads from its
/// skills directory, and from a plugin.
const MOST: usize = 1_000_000;
const MOST_IN_PLUGIN: usize = 1 << 20;

// spec(SKILL under Claude Code): Under `AGENT claude`, a skill from `SKILL` whose `SKILL.md` is over 1,000,000 bytes, or one from `PLUGIN` whose `SKILL.md` is over 1 MiB, gets a build warning that names it, because Claude Code never loads it, and is still installed.
// spec(PLUGIN): A skill, a command, or a subagent that the harness doesn't take gets no other build warning, and neither does an MCP server that it doesn't register.
#[test]
fn a_skill_too_long_for_claude_code_gets_a_warning_and_is_installed() {
    let scratch = Scratch::new("skill-long");
    let remote = Remote::serve_at(&scratch, "skillful/long", Access::Public, |work| {
        write_long(&work.join("skills"), MOST);
        common::repo::run(work, &["add", "."]);
    });
    let line = format!("SKILL {}", remote.url);
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nSKILL ./skills\n");
    write_long(&dir.join("skills"), MOST);
    let build = |label: &str| {
        let output = scratch.ap(&dir, &["build"]);
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{message}");
        let image = layer_image(&scratch, "notes", label);
        let names = ["fits", "long", "loose"].map(String::from);
        assert_eq!(skill_names(&image, CLAUDE_SKILLS), names);
        message
    };
    check_long(&build("SKILL ./skills"), MOST, "", |file| {
        dir.join("skills").join(file).display().to_string()
    });

    // From a remote source too, and the limit is only Claude Code's.
    scratch.write_agentfile(&dir, &with_repo(&format!("{line}\n")));
    check_long(&build(&line), MOST, "", |file| format!("skills/{file}"));
    fs::remove_dir_all(dir.join("skills/loose")).unwrap();
    scratch.write_agentfile(&dir, "AGENT codex:0.171.0\nOS minimal\nSKILL ./skills\n");
    let output = scratch.ap(&dir, &["build"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{message}");
    assert!(!message.contains("never loads"), "{message}");
}

// spec(SKILL under Claude Code): Under `AGENT claude`, a skill from `SKILL` whose `SKILL.md` is over 1,000,000 bytes, or one from `PLUGIN` whose `SKILL.md` is over 1 MiB, gets a build warning that names it, because Claude Code never loads it, and is still installed.
#[test]
fn a_plugin_s_skill_too_long_for_claude_code_gets_a_warning_and_is_installed() {
    let scratch = Scratch::new("plugin-long-skill");
    let write = |tools: &Path| {
        claude_plugin(tools, Some("tools"));
        write_long(&tools.join("skills"), MOST_IN_PLUGIN);
    };
    let remote = Remote::serve_at(&scratch, "skillful/tools", Access::Public, |work| {
        write(work);
        common::repo::run(work, &["add", "."]);
    });
    let dir = scratch.project("notes", "");
    let tools = dir.join("tools");
    write(&tools);
    let check = |line: &str, at: &dyn Fn(&str) -> String| {
        scratch.write_agentfile(&dir, &with_repo(&format!("{line}\n")));
        let output = scratch.ap(&dir, &["build"]);
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{message}");
        check_long(&message, MOST_IN_PLUGIN, " of the plugin `tools`", at);
        let found = plugin_files(&scratch, "notes", line, &claude_at(1, "tools"));
        let long = file_text(&found, "skills/long/SKILL.md");
        assert_eq!(long.len(), MOST_IN_PLUGIN + 1);
    };
    check("PLUGIN ./tools", &|file| {
        tools.join("skills").join(file).display().to_string()
    });
    check(&format!("PLUGIN {}", remote.url), &|file| {
        format!("skills/{file}")
    });
}

// spec(PLUGIN): Two components that the harness shows by the same name, from any combination of `PLUGIN`, `SKILL`, and `MCP` instructions, are an error.
#[test]
fn two_skills_with_one_name_fail_and_the_error_names_both_lines() {
    let scratch = Scratch::new("skill-twice");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSKILL ./one\nSKILL ./two/pdf\n",
    );
    skill(&dir.join("one/pdf"));
    skill(&dir.join("two/pdf"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(message.contains("`pdf`"), "{message}");
    assert!(message.contains("line 3"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    // Two in one source name its line, and both directories.
    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nSKILL ./both\n");
    skill(&dir.join("both/a/pdf"));
    skill(&dir.join("both/b/pdf"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("`a/pdf`"), "{message}");
    assert!(message.contains("`b/pdf`"), "{message}");
}

// spec(SKILL under Codex): Under `AGENT codex`, each `SKILL.md` inside a skill, no more than 6 folders below the skills directory and in no hidden folder, is checked as a skill of its own, because Codex lists it as one: an invalid one fails the build, and its name joins the check for two skills with one name.
#[test]
fn a_codex_skill_inside_a_skill_is_checked_as_one() {
    let scratch = Scratch::new("skill-nested");
    let codex = |lines: &str| format!("AGENT codex:0.171.0\nOS minimal\n{lines}");
    let dir = scratch.project("notes", &codex("SKILL ./review\nSKILL ./inner\n"));
    skill(&dir.join("review"));
    skill(&dir.join("review/inner"));
    skill(&dir.join("inner"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(message.contains("`inner`"), "{message}");
    assert!(message.contains("line 3"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    // Claude Code reads no skill inside another, so it is part of `review`.
    scratch.write_agentfile(
        &dir,
        "AGENT claude\nOS minimal\nSKILL ./review\nSKILL ./inner\n",
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    // Two in one source name its line, and both directories, where the
    // source's own skill is `.`.
    scratch.write_agentfile(&dir, &codex("SKILL ./both\n"));
    skill(&dir.join("both/review"));
    skill(&dir.join("both/review/x/inner"));
    skill(&dir.join("both/inner"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("`inner`"), "{message}");
    assert!(message.contains("`review/x/inner`"), "{message}");
    scratch.write_agentfile(&dir, &codex("SKILL ./both/review\n"));
    skill(&dir.join("both/review/y/review"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains("in `.` and `y/review`"), "{message}");

    // An invalid one fails, and the error names its file, down to the sixth
    // folder below the skills directory. Below that, in a hidden folder, or
    // behind a symlink, Codex doesn't look.
    let broken = |at: &str| {
        let dir = dir.join(at);
        fs::create_dir_all(&dir).unwrap();
        let text = "---\nname: Broken\ndescription: x\n---\n";
        fs::write(dir.join("SKILL.md"), text).unwrap();
    };
    skill(&dir.join("deep"));
    broken("deep/a/b/c/d/e/f");
    broken("deep/.hidden/broken");
    broken("deep/a/.b/broken");
    fs::create_dir_all(dir.join("deep/linked")).unwrap();
    symlink("../a/b/c/d/e/f/SKILL.md", dir.join("deep/linked/SKILL.md")).unwrap();
    scratch.write_agentfile(&dir, &codex("SKILL ./deep\n"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    broken("deep/a/b/c/d/e");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    let file = dir.join("deep/a/b/c/d/e/SKILL.md");
    assert!(message.contains(&file.display().to_string()), "{message}");
    assert!(message.contains("`Broken`"), "{message}");
}

// spec(SKILL under Codex): Under `AGENT codex`, each `SKILL.md` inside a skill, no more than 6 folders below the skills directory and in no hidden folder, is checked as a skill of its own, because Codex lists it as one: an invalid one fails the build, and its name joins the check for two skills with one name.
#[test]
fn a_codex_skill_inside_a_skill_from_a_remote_source_is_checked_as_one() {
    let scratch = Scratch::new("skill-remote-nested");
    let broken = |dir: &Path| {
        fs::create_dir_all(dir).unwrap();
        let text = "---\nname: Broken\ndescription: x\n---\n";
        fs::write(dir.join("SKILL.md"), text).unwrap();
    };
    let remote = Remote::serve_at(&scratch, "skillful/nested", Access::Public, |work| {
        skill(&work.join("review"));
        skill(&work.join("review/inner"));
        skill(&work.join("inner"));
        // Codex doesn't look below the sixth folder, in a hidden folder, or
        // behind a symlink.
        skill(&work.join("deep"));
        broken(&work.join("deep/a/b/c/d/e/f"));
        broken(&work.join("deep/.hidden/broken"));
        broken(&work.join("deep/a/.b/broken"));
        fs::create_dir_all(work.join("deep/linked")).unwrap();
        symlink("../a/b/c/d/e/f/SKILL.md", work.join("deep/linked/SKILL.md")).unwrap();
        skill(&work.join("bad"));
        broken(&work.join("bad/a/b/c/d/e"));
        common::repo::run(work, &["add", "."]);
    });
    let url = &remote.url;
    let codex = |lines: &str| format!("AGENT codex:0.171.0\nOS minimal\n{lines}");
    let lines = format!("SKILL {url} review\nSKILL {url} inner\n");
    let dir = scratch.project("notes", &codex(&lines));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(message.contains("`inner`"), "{message}");
    assert!(message.contains("line 3"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    // Claude Code reads no skill inside another, so it is part of `review`.
    scratch.write_agentfile(&dir, &with_repo(&lines));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    // Two in one source name its line, and both directories.
    scratch.write_agentfile(&dir, &codex(&format!("SKILL {url} review inner\n")));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(
        message.contains("in `inner` and `review/inner`"),
        "{message}"
    );

    // An invalid one fails, and the error names its file, down to the sixth
    // folder below the skills directory. Only a skill the line installs is
    // checked, so `bad` is no error until it is asked for.
    scratch.write_agentfile(&dir, &codex(&format!("SKILL {url} deep\n")));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    scratch.write_agentfile(&dir, &codex(&format!("SKILL {url} bad\n")));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("bad/a/b/c/d/e/SKILL.md"), "{message}");
    assert!(message.contains("`Broken`"), "{message}");

    // A source whose root is the skill shows that directory as `.`.
    let root = Remote::serve_at(&scratch, "skillful/tools", Access::Public, |work| {
        skill(work);
        skill(&work.join("y/tools"));
        common::repo::run(work, &["add", "."]);
    });
    scratch.write_agentfile(&dir, &codex(&format!("SKILL {}\n", root.url)));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("in `.` and `y/tools`"), "{message}");
}

// spec(Build): Anything it cannot translate is a build warning.
// spec(SKILL under Claude Code): Under `AGENT claude`, a skill named `synced` produces a build warning that names it, because Claude Code skips it, and is still installed.
// spec(SKILL under Claude Code): Under `AGENT claude`, a skill named `anthropic-skills` gets that warning too, and is still installed.
#[test]
fn a_claude_code_skill_with_a_name_it_keeps_is_a_warning() {
    for name in ["synced", "anthropic-skills"] {
        let scratch = Scratch::new(&format!("skill-{name}"));
        let lines = format!("OS minimal\nSKILL ./{name}\n");
        let dir = scratch.project("notes", &format!("AGENT claude\n{lines}"));
        skill(&dir.join(name));
        let warned = format!(
            "Claude Code keeps the skill name `{name}` for skills it downloads from \
             claude.ai, so it skips this one\n"
        );
        let output = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(output.status.code(), Some(1), "{name}");
        assert_eq!(stderr(&output), format!("Agentfile:3: {warned}"));
        assert!(scratch.agents().list().unwrap().agents.is_empty());

        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stderr(&output), format!("Agentfile:3: warning: {warned}"));
        let image = layer_image(&scratch, "notes", &format!("SKILL ./{name}"));
        assert_eq!(skill_names(&image, CLAUDE_SKILLS), [name]);

        // Codex has no such name.
        scratch.write_agentfile(&dir, &format!("AGENT codex:0.171.0\n{lines}"));
        let output = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stderr(&output), "");
    }
}

// spec(Build): Anything it cannot translate is a build warning.
// spec(SKILL under OpenCode): Under `AGENT opencode`, a skill named `venv` produces a build warning that names it, because OpenCode never looks in a folder with that name, and is still installed.
// spec(SKILL under OpenCode): `ap build --strict` makes that an error.
#[test]
fn an_opencode_skill_named_venv_is_a_warning() {
    let scratch = Scratch::new("skill-venv");
    let lines = "OS minimal\nSKILL ./venv\n";
    let dir = scratch.project("notes", &format!("AGENT opencode:2.5.1\n{lines}"));
    skill(&dir.join("venv"));
    let warned = "OpenCode never looks in a folder named `venv`, so it skips this skill\n";
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stderr(&output), format!("Agentfile:3: {warned}"));
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), format!("Agentfile:3: warning: {warned}"));
    let image = layer_image(&scratch, "notes", "SKILL ./venv");
    assert_eq!(skill_names(&image, ap::adapter::opencode::SKILLS), ["venv"]);

    // Claude Code looks in it.
    scratch.write_agentfile(&dir, &format!("AGENT claude\n{lines}"));
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
}

// spec(Build): Anything it cannot translate is a build warning.
// spec(SKILL under Claude Code): Under `AGENT claude`, a skill named `synced` produces a build warning that names it, because Claude Code skips it, and is still installed.
#[test]
fn a_remote_skill_named_synced_is_a_warning_on_the_first_build() {
    let synced = |scratch: &Scratch| {
        let remote = Remote::serve_at(scratch, "skillful/synced", Access::Public, |work| {
            skill(&work.join("skills/synced"));
            common::repo::run(work, &["add", "."]);
        });
        let url = remote.url.clone();
        (
            remote,
            scratch.project("notes", &with_repo(&format!("SKILL {url}\n"))),
        )
    };
    // The skill is in no download cache yet, so the build fetches it, and
    // plans again.
    let scratch = Scratch::new("skill-synced-remote-strict");
    let (_remote, dir) = synced(&scratch);
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("`synced`"), "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    let scratch = Scratch::new("skill-synced-remote");
    let (_remote, dir) = synced(&scratch);
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let message = stderr(&output);
    let warned: Vec<&str> = (message.lines())
        .filter(|line| line.contains("warning"))
        .collect();
    assert_eq!(warned.len(), 1, "{message}");
    assert!(warned[0].starts_with("Agentfile:3: warning: "), "{message}");
    assert!(warned[0].contains("`synced`"), "{message}");
}

// spec(Grants): | Host paths outside the build context | Text paths, `ADD`, local sources, `SHARE` |
#[test]
fn a_local_skill_source_outside_the_context_is_a_grant() {
    let scratch = Scratch::new("skill-outside");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSKILL ../shared/review\n",
    );
    skill(&scratch.root.join("shared/review"));
    let grants = fs::read_to_string(scratch.approval(&dir, &[], "").unwrap()).unwrap();
    let path = scratch.root.join("shared/review");
    assert!(
        grants.contains(&format!("PATH {}\n", path.display())),
        "{grants}"
    );

    // Without that grant, nothing is built.
    let narrower = scratch.root.join("narrower-grants");
    fs::write(
        &narrower,
        grants.replace(&format!("PATH {}\n", path.display()), ""),
    )
    .unwrap();
    let output = scratch
        .ap_command(&dir)
        .arg("build")
        .arg(format!("--approve={}", narrower.display()))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    scratch.build(&dir, &[]);
    let image = layer_image(&scratch, "notes", "SKILL ../shared/review");
    assert_eq!(skill_names(&image, CLAUDE_SKILLS), ["review"]);
}

/// A remote whose first commit holds the skills `skills/alpha` and
/// `skills/beta`, as [`skill`] writes them, beside `README.md`. Its server
/// serves it at `skillful/skills`, where GitHub would serve the repository
/// `skillful/skills`.
pub(super) fn skills_remote(scratch: &Scratch) -> Remote {
    Remote::serve_at(scratch, "skillful/skills", Access::Public, |work| {
        skill(&work.join("skills/alpha"));
        skill(&work.join("skills/beta"));
        common::repo::run(work, &["add", "."]);
    })
}

/// The files and symlinks a layer puts in `skills`, by their paths below it.
fn skill_files(image: &[u8], skills: &str) -> Vec<String> {
    (under(image, &format!("{skills}/")).into_iter())
        .filter(|(_, entry)| !matches!(entry, common::erofs::Entry::Dir(_)))
        .map(|(path, _)| path)
        .collect()
}

// spec(SKILL): Otherwise, `ap` installs every skill found under `<source>`, and `<name>` limits the set.
// spec(Sources): Every ref resolves to a commit at build time and is recorded in the lockfile.
// spec(Sources): `ap build` fetches a remote source, which is any form but a local path, with the `git` on your host.
#[test]
fn a_remote_skill_source_installs_its_skills_at_the_locked_commit() {
    let scratch = Scratch::new("skill-remote");
    let remote = skills_remote(&scratch);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {url}\n")));
    let out = scratch.build(&dir, &[]);
    let label = format!("SKILL {url}");
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.clone())),
        "{out}"
    );
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {url} HEAD refs/heads/main {}",
            remote.head()
        )]
    );
    let all = layer_image(&scratch, "notes", &label);
    assert_eq!(
        skill_files(&all, CLAUDE_SKILLS),
        [
            "alpha/SKILL.md",
            "alpha/scripts/run.sh",
            "beta/SKILL.md",
            "beta/scripts/run.sh",
        ]
    );
    let found = under(&all, &format!("{CLAUDE_SKILLS}/"));
    assert_eq!(
        found["alpha/scripts/run.sh"],
        common::erofs::Entry::File(0o644, b"echo alpha\n".to_vec())
    );
    let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
    for (path, owner) in common::erofs::read_image(&all).1 {
        let home = path.starts_with("/home/agent");
        assert_eq!(owner, if home { agent } else { (0, 0) }, "{path}");
    }

    // Names limit the set, and a ref resolves to the commit it names.
    let picked = format!("SKILL {url}@main beta");
    scratch.write_agentfile(&dir, &with_repo(&format!("{picked}\n")));
    scratch.build(&dir, &[]);
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {url} main refs/heads/main {}",
            remote.head()
        )]
    );
    let image = layer_image(&scratch, "notes", &picked);
    assert_eq!(skill_names(&image, CLAUDE_SKILLS), ["beta"]);
}

// spec(SKILL): When `<source>` is a directory with a `SKILL.md`, `ap` installs that skill.
// spec(Sources): A subdirectory that a remote source's commit doesn't have is an error that names it.
// spec(Sources): | Shorthand | `anthropics/skills/skills/algorithmic-art@main` | A GitHub repository (`owner/repo`), with an optional subdirectory and an optional `@ref` |
#[test]
fn a_remote_skill_source_with_a_subdirectory_installs_only_its_files() {
    let scratch = Scratch::new("skill-remote-subdirectory");
    let remote = skills_remote(&scratch);
    let proxy = common::git_server::Proxy::start(remote.server.port);
    let via = PathBuf::from(proxy.url());
    let forge = "https://github.com/skillful/skills/tree/main/skills/beta";
    let dir = scratch.project(
        "notes",
        &with_repo(&format!(
            "SKILL skillful/skills/skills/alpha@main\nSKILL {forge}\n"
        )),
    );
    let output = scratch.ap_with(&dir, &["build"], &[("https_proxy", &via)]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    // Every request went to the tests' server, through the proxy.
    assert!(remote.server.requests() > 0);
    let asked = proxy.asked();
    assert!(asked.iter().all(|it| it == "github.com:443"), "{asked:?}");
    // Both lines name one ref of one repository.
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE https://github.com/skillful/skills main refs/heads/main {}",
            remote.head()
        )]
    );
    let alpha = layer_image(&scratch, "notes", "SKILL skillful/skills/skills/alpha@main");
    assert_eq!(
        skill_files(&alpha, CLAUDE_SKILLS),
        ["alpha/SKILL.md", "alpha/scripts/run.sh"]
    );
    let beta = layer_image(&scratch, "notes", &format!("SKILL {forge}"));
    assert_eq!(
        skill_files(&beta, CLAUDE_SKILLS),
        ["beta/SKILL.md", "beta/scripts/run.sh"]
    );

    // A subdirectory that the commit doesn't have fails, and the error
    // names it.
    scratch.write_agentfile(
        &dir,
        &with_repo("SKILL skillful/skills/skills/gamma@main\n"),
    );
    let output = scratch.ap_with(&dir, &["build"], &[("https_proxy", &via)]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("`skills/gamma`"), "{message}");
}

/// A remote whose root is a skill named `tools`, as [`skill`] writes it,
/// with `README` beside it, which [`common::repo::commit_wide`] names.
#[cfg(target_os = "linux")]
fn skill_at_root(scratch: &Scratch) -> Remote {
    Remote::serve_at(scratch, "skillful/tools", Access::Public, |work| {
        skill(work);
        fs::write(work.join("README"), "").unwrap();
        common::repo::run(work, &["add", "."]);
    })
}

/// From #1225: below the remote's root, a tree names one tree from 62
/// entries, which names one from 62, and so on, four deep, down to an
/// empty file, and none of them holds a `SKILL.md`: about 15 million
/// entries from a few small objects. `ap build` stops when finding the
/// skills would read 4 GiB, within a fixed memory and time.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 1 GiB of tree read, or 4 GiB for a `SKILL` | Fails when finding what to install would read more than 1 GiB, or 4 GiB for a `SKILL`, of the tree below the source's subdirectory, and of each plugin with a hook that it renders for Codex, where each entry it reads takes its path's length in whole blocks of 4 KiB, and at least one. `REPO` has no such limit |
#[cfg(target_os = "linux")]
#[test]
fn a_remote_skill_whose_tree_names_one_tree_many_times_fails_within_a_bound() {
    let scratch = Scratch::new("skill-wide-tree");
    let mut remote = Remote::new(&scratch, "tools");
    common::repo::commit(&remote.work, "README", "", "README");
    common::repo::commit_wide(&remote.work, "wide", &[62, 62, 62, 62]);
    remote.push();
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {}\n", remote.url)));

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_cpu(&mut command, 30);
    common::repo::limit_memory(&mut command, 2 << 30);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert_eq!(
        message,
        format!(
            "Agentfile:3: {}: finding the skills would read more than 4 GiB\n",
            remote.url
        )
    );
}

/// From #1225: the remote's root is a skill, beside a tree that names one
/// tree from 62 entries, and so on, four deep, down to an empty file. The
/// search for skills stops at the root's `SKILL.md`, and each entry of the
/// skill takes a block, so `ap build` stops when the skills would take
/// 4 GiB, within a fixed memory, and the CPU limit only stops a hang.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 4 GiB in the layer | Fails when what the instruction installs would take more than 4 GiB in its layer, where each file, directory, and symlink, a clone's `.git` too, takes its size in whole blocks of 4 KiB, and at least one |
#[cfg(target_os = "linux")]
#[test]
fn a_remote_skill_that_names_one_tree_many_times_fails_within_a_bound() {
    let scratch = Scratch::new("skill-wide");
    let mut remote = skill_at_root(&scratch);
    common::repo::commit_wide(&remote.work, "wide", &[62, 62, 62, 62]);
    remote.push();
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {}\n", remote.url)));

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_cpu(&mut command, 600);
    common::repo::limit_memory(&mut command, 2 << 30);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert_eq!(
        message,
        format!(
            "Agentfile:3: {}: the skills would take more than 4 GiB\n",
            remote.url
        )
    );
}

/// From #1225: the remote's root is a skill that holds `big`, a byte more
/// than 512 MiB of zeros, which git compresses to about half a MiB. `ap
/// build` fails before it inflates it, within a fixed memory.
// spec(Sources): | 512 MiB per object or pack index | `ap build` reads none of the source's objects or pack indexes larger than 512 MiB |
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_skill_with_an_object_larger_than_512_mib_fails_before_it_reads_it() {
    let scratch = Scratch::new("skill-large-object");
    let mut remote = skill_at_root(&scratch);
    common::repo::commit_zeros(&remote.work, "big", (512 << 20) + 1, false);
    remote.push();
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {}\n", remote.url)));

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_memory(&mut command, 1 << 30);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert!(
        message.starts_with(&format!("Agentfile:3: {}: ", remote.url)),
        "{message}"
    );
    assert!(message.contains("larger than the limit"), "{message}");
}

/// From #1425: a build fetches the remote, whose root is a skill, and its
/// pack indexes then grow past the limit, alone or in all, as
/// `oversize_pack_indexes` makes them. Every build reads the skills from
/// the cached fetch, so the next one fails before it reads an index,
/// within a fixed memory.
// spec(Sources): | 512 MiB per object or pack index | `ap build` reads none of the source's objects or pack indexes larger than 512 MiB |
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 512 MiB for pack indexes in all | Fails before `ap build` reads a pack index when the source's are larger than 512 MiB in all |
#[cfg(target_os = "linux")]
#[test]
fn a_remote_skill_with_a_pack_index_larger_than_512_mib_fails_before_it_reads_it() {
    for case in ["index", "indexes"] {
        let scratch = Scratch::new(&format!("skill-large-{case}"));
        let remote = skill_at_root(&scratch);
        let line = format!("SKILL {}\n", remote.url);
        let dir = scratch.project("notes", &with_repo(&line));
        scratch.build(&dir, &[]);

        let why = oversize_pack_indexes(&scratch, &remote, case == "indexes");

        let mut command = scratch.command(&dir, &["build"], &[], "");
        common::repo::limit_memory(&mut command, 1 << 30);
        let output = command.output().unwrap();

        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{message}");
        assert_eq!(message, format!("Agentfile:3: {}: {why}\n", remote.url));
    }
}

/// From #1225: the remote holds 257 skills. Without names, `ap build`
/// fails before it reads any `SKILL.md`, and with two of them named, it
/// installs those two. A name that none has fails as it would with fewer.
/// Under Codex, the 256 skills inside `s001` are skills of their own too.
// spec(SKILL): `ap build` fails, with an error that names the source, when it would install more than 256 skills from a remote `SKILL`.
// spec(SKILL under Codex): From a remote source, each such `SKILL.md` counts toward the 256 skills it may install.
#[test]
fn a_remote_skill_source_installs_at_most_256_skills() {
    let scratch = Scratch::new("skill-remote-many");
    let remote = Remote::serve_at(&scratch, "skillful/many", Access::Public, |work| {
        for at in 0..257 {
            skill(&work.join(format!("skills/s{at:03}")));
        }
        for at in 0..256 {
            skill(&work.join(format!("skills/s001/n{at:03}")));
        }
        common::repo::run(work, &["add", "."]);
    });
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {url}\n")));
    let output = scratch.ap(&dir, &["build"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert_eq!(
        message,
        format!("Agentfile:3: {url}: it would install more than 256 skills\n")
    );

    let picked = format!("SKILL {url} s000 s256");
    scratch.write_agentfile(&dir, &with_repo(&format!("{picked}\n")));
    scratch.build(&dir, &[]);
    let image = layer_image(&scratch, "notes", &picked);
    assert_eq!(skill_names(&image, CLAUDE_SKILLS), ["s000", "s256"]);

    // A name that no skill has is still the error.
    scratch.write_agentfile(&dir, &with_repo(&format!("SKILL {url} nope\n")));
    let output = scratch.ap(&dir, &["build"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert!(message.contains("no skill is named `nope`"), "{message}");

    let codex = format!("AGENT codex:0.171.0\nOS minimal\nSKILL {url} s001\n");
    scratch.write_agentfile(&dir, &codex);
    let output = scratch.ap(&dir, &["build"]);
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert_eq!(
        message,
        format!("Agentfile:3: {url}: it would install more than 256 skills\n")
    );
}

// spec(Build): Builds reuse locked resolutions; `ap update` resolves them again and rebuilds the agent.
#[test]
fn a_remote_skill_rebuild_is_a_hit_and_update_resolves_it_again() {
    let scratch = Scratch::new("skill-remote-locked");
    let mut remote = skills_remote(&scratch);
    let label = format!("SKILL {} alpha", remote.url);
    let dir = scratch.project("notes", &with_repo(&format!("{label}\n")));
    scratch.build(&dir, &[]);
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    let before = snapshot(&scratch.store());

    let moved = remote.advance("three\n");
    rebuild_hits(&scratch, &dir, &remote.server);
    assert_eq!(snapshot(&scratch.store()), before);
    assert_eq!(
        fs::read_to_string(dir.join("Agentfile.lock")).unwrap(),
        lock
    );

    // The skill is the same at the new commit, but its layer is keyed by
    // the commit, so `ap update` builds it again.
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.clone())),
        "{out}"
    );
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {} HEAD refs/heads/main {moved}",
            remote.url
        )]
    );
}

// spec(Grants): | Your git credentials, for sources that need them | `REPO`, `PLUGIN`, `SKILL`, `MCP` |
// spec(Sources): The lockfile records it, so a later build asks before it fetches.
#[test]
fn a_private_remote_skill_source_uses_your_credentials_once_you_approve_them() {
    let scratch = Scratch::new("skill-remote-private");
    let remote = Remote::serve_at(
        &scratch,
        "skillful/hidden",
        Access::Password(SIGNED_IN),
        |work| {
            skill(&work.join("skills/alpha"));
            common::repo::run(work, &["add", "."]);
        },
    );
    let marker = credential_helper(&scratch);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {url}\n")));
    let grant = format!("CREDENTIALS {url}\n");

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains(&format!("\n  {grant}")), "{message}");
    assert!(!marker.exists(), "a credential helper ran");
    assert!(source_lines(&dir).is_empty());

    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(marker.exists(), "the credential helper didn't run");
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {url} HEAD refs/heads/main {} credentials",
            remote.head()
        )]
    );
    let image = layer_image(&scratch, "notes", &format!("SKILL {url}"));
    assert_eq!(skill_names(&image, CLAUDE_SKILLS), ["alpha"]);

    // A rebuild knows the source needs them, so it asks for nothing, and
    // fetches nothing.
    fs::remove_file(&marker).unwrap();
    rebuild_hits(&scratch, &dir, &remote.server);
}

/// A `SKILL` fetched without credentials, whose repository a later line
/// finds needs them, is fetched again with them, so its layer isn't left
/// out.
#[test]
fn a_skill_fetched_before_its_repository_needed_credentials_is_kept() {
    let scratch = Scratch::new("skill-remote-later-credentials");
    let fill = |work: &Path| {
        skill(&work.join("skills/alpha"));
        skill(&work.join("skills/beta"));
        common::repo::run(work, &["add", "."]);
    };
    let open = Remote::serve_at(&scratch, "skillful/skills", Access::Public, fill);
    // The same repository, which another server serves only with
    // credentials.
    let served = scratch.root.join("served");
    let private = git_server(&served, Access::Password(SIGNED_IN));
    let url = private.url("skillful/skills");
    credential_helper(&scratch);

    // The download cache holds the commit, fetched without credentials.
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {} alpha\n", open.url)));
    scratch.build(&dir, &[]);
    // A lock that pins both refs of the private one, without the mark. Only
    // the second line's fetch, after the first line's commit came from the
    // cache, finds that the repository needs credentials.
    let head = open.head();
    let first = &open.commits[0];
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    let harness = common::locked_harness(&lock);
    fs::write(
        dir.join("Agentfile.lock"),
        format!(
            "LOCK 1\n{harness}\nSOURCE {url} HEAD refs/heads/main {head}\nSOURCE {url} {first} - {first}\n"
        ),
    )
    .unwrap();
    let alpha = format!("SKILL {url} alpha");
    let beta = format!("SKILL {url}@{first} beta");
    scratch.write_agentfile(&dir, &with_repo(&format!("{alpha}\n{beta}\n")));
    let grant = format!("CREDENTIALS {url}\n");
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let labels: Vec<String> = (scratch.agent("notes").layers.iter())
        .map(|layer| layer.instruction.clone())
        .collect();
    assert!(labels.contains(&alpha), "{labels:?}");
    assert!(labels.contains(&beta), "{labels:?}");
    assert_eq!(
        source_lines(&dir),
        [
            format!("SOURCE {url} HEAD refs/heads/main {head} credentials"),
            format!("SOURCE {url} {first} - {first} credentials"),
        ]
    );
}

/// A `SKILL` whose commit the download cache holds from a fetch without
/// credentials, from a repository that a `REPO` layer then finds needs
/// them, takes its layer from a fetch with them in the same build.
#[test]
fn a_skill_takes_its_credentials_from_a_repo_that_finds_it_needs_them() {
    let scratch = Scratch::new("skill-repo-credentials");
    let fill = |work: &Path| {
        skill(&work.join("skills/alpha"));
        common::repo::run(work, &["add", "."]);
    };
    let open = Remote::serve_at(&scratch, "skillful/skills", Access::Public, fill);
    // The same repository, which another server serves only with
    // credentials.
    let served = scratch.root.join("served");
    let private = git_server(&served, Access::Password(SIGNED_IN));
    let url = private.url("skillful/skills");
    let marker = credential_helper(&scratch);

    // The download cache holds the commit, fetched without credentials.
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {}\n", open.url)));
    scratch.build(&dir, &[]);
    // A lock that pins the private one, without the mark. The `SKILL`
    // finds its commit in the cache, so only the `REPO`, which needs the
    // whole history, finds that the repository needs credentials.
    let head = open.head();
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    let harness = common::locked_harness(&lock);
    fs::write(
        dir.join("Agentfile.lock"),
        format!("LOCK 1\n{harness}\nSOURCE {url} HEAD refs/heads/main {head}\n"),
    )
    .unwrap();
    scratch.write_agentfile(
        &dir,
        &with_repo(&format!("REPO {url} /opt/full history\nSKILL {url}\n")),
    );
    let grant = format!("CREDENTIALS {url}\n");
    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(marker.exists(), "the credential helper didn't run");
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {url} HEAD refs/heads/main {head} credentials"
        )]
    );
    let image = layer_image(&scratch, "notes", &format!("SKILL {url}"));
    assert_eq!(skill_names(&image, CLAUDE_SKILLS), ["alpha"]);

    // The `SKILL`'s layer is keyed with credentials, so a rebuild is all
    // hits, and fetches nothing.
    fs::remove_file(&marker).unwrap();
    rebuild_hits(&scratch, &dir, &private);
}
