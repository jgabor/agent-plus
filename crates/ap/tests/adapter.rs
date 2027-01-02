//! The harness adapters, against the golden files in `golden/<harness>/`:
//! the files each renders, the arguments it starts the harness with, and the
//! variables it keeps.
//!
//! `AP_BLESS=1 cargo test --test adapter` writes the golden files from the
//! adapter, for a change that means to change them. Read the diff before you
//! commit it.
//!
//! Its tests read `crates/ap/tests/golden/`.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use agentfile::{Auth, Effort, Mode};
use ap::adapter::{self, Taking, antigravity, claude, codex, opencode};
use common::erofs::Image;
use extensions::json::{self, Value};

const EFFORTS: [Effort; 5] = [
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Xhigh,
    Effort::Max,
];

const MODES: [Mode; 5] = [Mode::Read, Mode::Ask, Mode::Edit, Mode::Auto, Mode::Full];

/// The current version, and the versions on either side of each change in
/// what Claude Code accepts.
const VERSIONS: [&str; 11] = [
    "2.0.45", "2.0.46", "2.1.22", "2.1.23", "2.1.37", "2.1.38", "2.1.70", "2.1.71", "2.1.110",
    "2.1.111", "2.1.323",
];

/// The current version, and the versions on either side of each change in
/// what Codex accepts.
const CODEX_VERSIONS: [&str; 13] = [
    "0.137.0", "0.138.0", "0.144.6", "0.145.0", "0.146.1", "0.147.0", "0.155.1", "0.156.0",
    "0.157.0", "0.159.3", "0.160.0", "0.168.0", "0.169.0",
];

/// Fails unless `actual` is what the Claude Code golden file `name` holds.
fn golden(name: &str, actual: &[u8]) {
    golden_in("claude", name, actual);
}

/// Fails unless `actual` is what the golden file `name` in `golden/<dir>/`
/// holds.
fn golden_in(dir: &str, name: &str, actual: &[u8]) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(dir)
        .join(name);
    if std::env::var_os("AP_BLESS").is_some() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, actual).unwrap();
    }
    let expected = fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    assert_eq!(
        String::from_utf8_lossy(actual),
        String::from_utf8_lossy(&expected),
        "{name} differs from its golden file"
    );
}

/// The file the adapter renders at `path`, for these values and mode.
fn file(system: &[&str], mode: Mode, path: &str) -> Option<Vec<u8>> {
    let system: Vec<Vec<u8>> = system
        .iter()
        .map(|value| value.as_bytes().to_vec())
        .collect();
    claude::files(&system, mode)
        .into_iter()
        .find(|(at, _)| *at == path)
        .map(|(_, content)| content)
}

// spec(SYSTEM): `SYSTEM` sets the harness's global instructions, the equivalent of a global `AGENTS.md`.
// spec(SYSTEM across harnesses): | `claude` | `~/.claude/CLAUDE.md` |
// spec(SYSTEM): The values of repeated `SYSTEM` lines concatenate in file order, separated by a blank line.
#[test]
fn system_goes_to_claude_md() {
    assert_eq!(claude::INSTRUCTIONS, "/home/agent/.claude/CLAUDE.md");
    let values = ["Be careful.", "Never push to main.\n\n", "Ask first.\n"];
    let rendered = file(&values, Mode::Auto, claude::INSTRUCTIONS).expect("no CLAUDE.md");
    golden("CLAUDE.md", &rendered);
    assert_eq!(file(&[], Mode::Auto, claude::INSTRUCTIONS), None);
}

// spec(Run): **Updates.** The harness version changes only through the Agentfile and the lockfile.
// spec(Guest environment under Claude Code): | `CLAUDE_CODE_SANDBOXED` and `DISABLE_AUTOUPDATER` | Every run of `claude` |
#[test]
fn the_settings_turn_self_updates_off() {
    for mode in MODES {
        let settings = file(&[], mode, claude::SETTINGS).expect("no settings");
        let text = String::from_utf8(settings.clone()).unwrap();
        assert!(
            text.contains("\"DISABLE_AUTOUPDATER\": \"1\""),
            "{}: {text}",
            mode.name()
        );
        if mode != Mode::Full {
            golden("settings.json", &settings);
        }
    }
    for version in VERSIONS {
        assert_eq!(
            claude::environment(version, None),
            [("CLAUDE_CODE_SANDBOXED".to_owned(), "1".to_owned())],
            "{version}"
        );
    }
}

// spec(MODE under Claude Code): With `full` on Claude Code, the adapter also sets the user-level key that skips the first-run warning (`skipDangerousModePermissionPrompt`).
#[test]
fn full_mode_skips_its_first_run_warning() {
    assert_eq!(claude::SETTINGS, "/home/agent/.claude/settings.json");
    let settings = file(&[], Mode::Full, claude::SETTINGS).expect("no settings");
    golden("settings-full.json", &settings);
    for mode in MODES.into_iter().filter(|mode| *mode != Mode::Full) {
        let settings = file(&[], mode, claude::SETTINGS).unwrap();
        assert!(
            !String::from_utf8(settings)
                .unwrap()
                .contains("skipDangerous"),
            "{}",
            mode.name()
        );
    }
}

// spec(AGENT): It prepares the harness's first-run state, so a new VM doesn't repeat the harness's setup.
// spec(Guest environment under Claude Code): | `~/.claude.json` | Claude Code's first-launch state, generated by the adapter |
#[test]
fn the_state_marks_onboarding_done() {
    assert_eq!(claude::STATE, "/home/agent/.claude.json");
    for mode in MODES {
        let state = file(&["Be careful."], mode, claude::STATE).expect("no state");
        golden("claude.json", &state);
    }
}

// spec(Run under Claude Code): The Claude Code adapter marks `/` as trusted (`projects["/"].hasTrustDialogAccepted` in `~/.claude.json`), so an interactive run whose working directory isn't in a git repository doesn't ask whether to trust it.
#[test]
fn the_state_trusts_the_root_directory() {
    for mode in MODES {
        let state = String::from_utf8(file(&[], mode, claude::STATE).unwrap()).unwrap();
        assert!(
            state.contains(
                "\"projects\": {\n    \"/\": {\n      \"hasTrustDialogAccepted\": true\n    }\n  }"
            ),
            "{}: {state}",
            mode.name()
        );
    }
}

// spec(MODEL): `<model>` is passed to the harness unchanged, so it accepts whatever names or aliases the harness accepts.
// spec(MODEL): Without `MODEL`, the harness uses its default model.
// spec(EFFORT): Without `EFFORT`, the harness uses its default effort.
// spec(MODEL): `MODEL` sets the model the harness uses.
#[test]
fn the_model_passes_unchanged() {
    let mut lines = String::new();
    for model in [
        None,
        Some("opus"),
        Some("claude-opus-5-5"),
        Some("claude-opus-5-5[1m]"),
        Some("-weird name"),
    ] {
        let arguments = claude::arguments("2.1.323", model, None, Mode::Auto);
        lines.push_str(&format!("{model:?}: {arguments:?}\n"));
    }
    golden("model.txt", lines.as_bytes());
}

// spec(EFFORT): A level the harness doesn't accept is a build warning, and the adapter uses the nearest lower level, or the harness's lowest level if none is lower.
// spec(Guest environment under Claude Code): | `CLAUDE_CODE_EFFORT_LEVEL` | A run of `claude` 2.0.46 to 2.1.37 with `EFFORT` |
// spec(EFFORT): `EFFORT` sets how much the model reasons before it answers.
#[test]
fn each_effort_maps_to_a_level_the_version_accepts() {
    let mut lines = String::new();
    for version in VERSIONS {
        for effort in EFFORTS {
            let (level, warning) = claude::effort(version, effort);
            let arguments = claude::arguments(version, None, Some(effort), Mode::Auto);
            let environment = claude::environment(version, Some(effort));
            lines.push_str(&format!(
                "{version} {}: {level:?} {arguments:?} {environment:?}{}\n",
                effort.name(),
                warning.map_or(String::new(), |warning| format!(", warning: {warning}"))
            ));
        }
    }
    golden("effort.txt", lines.as_bytes());
}

// spec(EFFORT): A level the model doesn't support is left to the harness, at run time.
#[test]
fn each_effort_reaches_the_harness_with_a_model_ap_doesnt_know() {
    for effort in EFFORTS {
        let level = effort.name();
        for (agent, version, model, given) in [
            (
                "claude",
                "2.1.323",
                "no-such-model",
                ["--effort".to_owned(), level.to_owned()],
            ),
            (
                "codex",
                "0.171.0",
                "no-such-model",
                [
                    "-c".to_owned(),
                    format!("model_reasoning_effort=\"{level}\""),
                ],
            ),
            (
                "antigravity",
                "1.5.30",
                "no-such-model",
                ["--effort".to_owned(), level.to_owned()],
            ),
            (
                "opencode",
                "2.5.1",
                "no-such/model",
                ["--model".to_owned(), format!("no-such/model#{level}")],
            ),
        ] {
            let source = format!("AGENT {agent}\nMODEL {model}\nEFFORT {level}\n");
            let instructions = agentfile::parse(&source).unwrap();
            let settings = agentfile::Settings::read(&instructions).unwrap();
            let headless = Taking::Headless;
            let run = (&settings, None, false);
            let arguments = adapter::run_arguments(run, version, headless, (false, &[]), &[], None);
            let given = arguments.windows(2).any(|pair| pair == given);
            assert!(given, "{agent} {level}: {arguments:?}");
        }
    }
}

// spec(EFFORT under Codex): With Codex 0.145.0 and later, the adapter also sets the effort a subagent starts with (`agents.default_subagent_reasoning_effort`), so a project can't use that key to pick another.
// spec(EFFORT under Codex): Codex then refuses to start a subagent at a level that the model's metadata doesn't list, and a model Codex doesn't know lists none.
// spec(EFFORT under Codex): With Codex, a subagent can still run at another effort when the model asks for one as it starts the subagent, or, when the working directory is a share, when an agent role that its `.codex` defines sets one.
#[test]
fn a_codex_project_cant_change_a_subagents_effort() {
    // Real Codex refuses a subagent, or runs one at another effort, in T2.
    // This checks the adapter's part: it sets the level of `EFFORT` with any
    // model, one Codex doesn't know included, and sets no other `agents.`
    // key, so no role of its own replaces a project's.
    for version in CODEX_VERSIONS {
        // Before 0.145.0, Codex reads the key as an agent role, and refuses
        // to start.
        let number: Vec<u64> = version
            .split('.')
            .map(|part| part.parse().unwrap())
            .collect();
        let has_key = number.as_slice() >= [0, 145, 0].as_slice();
        for interactive in [false, true] {
            for mode in MODES {
                for effort in [None].into_iter().chain(EFFORTS.map(Some)) {
                    for model in [None, Some("unlisted-model")] {
                        let arguments = codex::arguments(version, model, effort, mode, interactive);
                        let subagent: Vec<&str> = (arguments.windows(2))
                            .filter(|pair| pair[0] == "-c")
                            .map(|pair| pair[1].as_str())
                            .filter(|value| value.starts_with("agents."))
                            .collect();
                        let run = format!("{version} {mode:?} {interactive} {effort:?} {model:?}");
                        let expected = match effort {
                            Some(effort) if has_key => {
                                let (level, _) = codex::effort(version, effort);
                                vec![format!(
                                    "agents.default_subagent_reasoning_effort=\"{level}\""
                                )]
                            }
                            _ => Vec::new(),
                        };
                        assert_eq!(subagent, expected, "{run}");
                    }
                }
            }
        }
    }
}

// spec(MODE across harnesses): | `read` | reads and explores, and doesn't edit. In an interactive Claude Code run, approving its plan lets it start editing, and in an interactive Antigravity run, approving a command outside its sandbox lets that command edit. In an Antigravity session, `ap` refuses each tool call that Antigravity asks about, such as an edit, a command, or a read outside its workspace, which ends the turn. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so that session can still change a share there | `plan` | `read-only` sandbox, approval `never` | `default`, the sandbox, `proceed-in-sandbox`, and a deny rule `write_file(*)`. In a session, only `default` | The `plan` agent. `read`, `glob`, `grep`, and `question` are allowed, a policy denies `edit`, and every other action asks |
// spec(MODE across harnesses): | `ask` | reads, and asks before anything else. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so it can change a share there | `default` | `read-only` sandbox, approval `on-request` | `default` | The `build` agent. `read`, `glob`, `grep`, and `question` are allowed, and every other action asks |
// spec(MODE across harnesses): | `edit` | also edits files in its workspace. Claude Code asks before commands other than common file operations. Codex runs commands inside its sandbox and asks before leaving it. So does Antigravity, except in a session, where it asks before each command. OpenCode asks before every command | `acceptEdits` | `workspace-write` sandbox, approval `on-request` | `accept-edits`, the sandbox, `proceed-in-sandbox`, and an allow rule `write_file(<directory>)` for each directory of the workspace. In a session, `accept-edits`, with no sandbox | As `ask`, with `edit` allowed in the workspace |
// spec(MODE across harnesses): | `auto` | runs without routine prompts. The harness's own reviewer checks actions beyond reads and workspace edits (Claude Code) or beyond the sandbox (Codex and Antigravity). OpenCode has no reviewer and no sandbox, so it is close to `full`, and the VM is the boundary | `auto` | `workspace-write` sandbox, approval `on-request`, reviewer `auto_review` | `auto`. Where the locked version refuses it with the `AUTH` method, `edit`'s settings, with a build warning | The `build` agent, with OpenCode's own default rules, which allow every action, except that reading a `.env` file asks |
// spec(MODE across harnesses): | `full` | skips permission prompts and the harness's checks, except the few actions the harness never auto-approves. The VM is the boundary | `bypassPermissions` | `--dangerously-bypass-approvals-and-sandbox` | `--dangerously-skip-permissions` | Every action allowed, `.env` files included, and `--auto` on a headless run |
// spec(MODE across harnesses): Except under OpenCode, the adapter sets the mode on the harness's command line, with flags, Codex's `-c` overrides, or a settings file it writes, or with `session/set_mode` in an Antigravity session, every time it starts the harness, including on `--resume`, so a project's settings or an earlier session can't pick a different one.
// spec(MODE): `MODE` sets how much the harness does inside the VM without asking.
#[test]
fn each_mode_is_set_on_the_command_line() {
    let mut lines = String::new();
    for version in VERSIONS {
        for mode in MODES {
            let arguments = claude::arguments(version, Some("opus"), Some(Effort::High), mode);
            lines.push_str(&format!("{version} {}: {arguments:?}\n", mode.name()));
        }
    }
    golden("mode.txt", lines.as_bytes());
}

// spec(ap acp across harnesses): | The model's reasoning, as `agent_thought_chunk` | A summary of it, which the adapter asks for with `--thinking-display summarized` | A summary of it | A summary of it | What the model's provider sends of it |
#[test]
fn a_session_asks_claude_code_for_its_questions_and_its_thinking() {
    let arguments = claude::session_arguments("2.1.94");
    for pair in [
        ["--permission-prompt-tool", "stdio"],
        ["--thinking-display", "summarized"],
        ["--input-format", "stream-json"],
        ["--output-format", "stream-json"],
    ] {
        assert!(
            arguments.windows(2).any(|given| given == pair),
            "{pair:?} in {arguments:?}"
        );
    }
}

// 2.1.92's `cli.js` has no `--thinking-display`, which 2.1.94's defines,
// and no 2.1.93 was published.
#[test]
fn a_session_of_claude_code_before_its_thinking_display_asks_for_none() {
    for version in ["2.0.45", "2.1.92"] {
        let arguments = claude::session_arguments(version);
        assert!(
            !arguments.contains(&"--thinking-display".to_owned()),
            "{version}: {arguments:?}"
        );
        assert!(
            (arguments.windows(2)).any(|given| given == ["--permission-prompt-tool", "stdio"]),
            "{version}: {arguments:?}"
        );
    }
}

// spec(ap acp across harnesses): The adapter turns on no harness's plan tool.
#[test]
fn neither_harness_gets_its_plan_tool() {
    // Claude Code turns `TodoWrite` and its task tools on for every model
    // with this variable, and Codex turns `update_plan` on with
    // `tools.update_plan.enabled`.
    let mut given = claude::session_arguments("2.1.323").join(" ");
    for version in VERSIONS {
        for mode in MODES {
            let arguments = claude::arguments(version, Some("opus"), Some(Effort::High), mode);
            given.push_str(&arguments.join(" "));
            for (path, content) in claude::files(&[b"Be brief".to_vec()], mode) {
                given.push_str(&format!("{path} {}", String::from_utf8_lossy(&content)));
            }
        }
        for (name, value) in claude::environment(version, Some(Effort::High)) {
            given.push_str(&format!("{name}={value}"));
        }
    }
    assert!(!given.contains("CLAUDE_CODE_ENABLE_TODO_TOOLS"), "{given}");
    let mut given = String::new();
    for version in CODEX_VERSIONS {
        for mode in MODES {
            for interactive in [false, true] {
                let arguments = codex::arguments(version, None, None, mode, interactive);
                given.push_str(&arguments.join(" "));
            }
            given.push_str(&codex::workspace(&["/work"], mode).join(" "));
            let session = codex::session_arguments(version, None, None, mode, &["/work"]);
            given.push_str(&session.join(" "));
        }
    }
    for (path, content) in codex::files(&[b"Be brief".to_vec()]) {
        given.push_str(&format!("{path} {}", String::from_utf8_lossy(&content)));
    }
    for (name, value) in codex::environment() {
        given.push_str(&format!("{name}={value}"));
    }
    assert!(!given.contains("update_plan"), "{given}");
}

// Real Claude Code follows each in T2. This checks the adapter's part: a run
// gets its mode and nothing that keeps a project's settings from turning the
// mode off. Before 2.1.71, no Claude Code has `auto`, so the adapter starts
// the manual mode in its place.
// spec(MODE under Claude Code): A project's Claude Code settings can still turn a mode off: `disableAutoMode` makes `auto` start in manual mode, and `permissions.disableBypassPermissionsMode` makes Claude Code reject `full`.
// spec(MODE under Claude Code): When `auto` isn't available, Claude Code starts in its manual mode instead, so the run behaves like `ask`.
#[test]
fn claude_code_gets_its_mode_and_nothing_that_overrides_a_projects_settings() {
    let started = |version: &str, mode: Mode, taking: Taking| {
        let source = format!("AGENT claude\nOS minimal\nMODE {}\n", mode.name());
        let instructions = agentfile::parse(&source).unwrap();
        let settings = agentfile::Settings::read(&instructions).unwrap();
        let given = (&settings, None, false);
        adapter::run_arguments(given, version, taking, (false, &[]), &[], None)
    };
    for (mode, value) in [
        (Mode::Read, "plan"),
        (Mode::Ask, "default"),
        (Mode::Edit, "acceptEdits"),
        (Mode::Auto, "auto"),
        (Mode::Full, "bypassPermissions"),
    ] {
        let expected = ["--permission-mode", value, "--"];
        assert_eq!(started("2.1.323", mode, Taking::Interactive), expected);
        let headless = started("2.1.323", mode, Taking::Headless);
        assert_eq!(headless, [&["-p"], &expected[..]].concat());
        // Nor do the settings it writes for the user name a mode or a rule,
        // and it writes no others.
        let files = claude::files(&[], mode);
        let paths: Vec<&str> = files.iter().map(|(path, _)| *path).collect();
        assert_eq!(paths, [claude::SETTINGS, claude::STATE], "{mode:?}");
        let settings = file(&[], mode, claude::SETTINGS).unwrap();
        let settings = json::parse(std::str::from_utf8(&settings).unwrap()).unwrap();
        for key in ["permissions", "disableAutoMode"] {
            assert_eq!(settings.get(key), None, "{mode:?}");
        }
    }
    for taking in [Taking::Interactive, Taking::Headless] {
        let auto = started("2.1.70", Mode::Auto, taking);
        assert_eq!(auto, started("2.1.70", Mode::Ask, taking));
    }
}

// spec(MODE): The default is `auto`.
#[test]
fn an_agentfile_without_mode_starts_in_auto() {
    let instructions = agentfile::parse("AGENT claude\nOS minimal\n").unwrap();
    let settings = agentfile::Settings::read(&instructions).unwrap();
    let arguments = claude::arguments("2.1.323", None, None, settings.mode);
    assert_eq!(arguments, ["--permission-mode", "auto"]);
}

#[test]
fn codex_older_than_the_oldest_it_configures_is_unsupported() {
    assert_eq!(codex::OLDEST, "0.137.0");
    assert_eq!(
        codex::unsupported("0.136.0").as_deref(),
        Some("Codex 0.136.0 is older than 0.137.0, the oldest version `ap` configures")
    );
    for version in CODEX_VERSIONS {
        assert_eq!(codex::unsupported(version), None, "{version}");
    }
}

/// The file the Codex adapter renders at `path`, for these values.
fn codex_file(system: &[&str], path: &str) -> Option<Vec<u8>> {
    let system: Vec<Vec<u8>> = system
        .iter()
        .map(|value| value.as_bytes().to_vec())
        .collect();
    codex::files(&system)
        .into_iter()
        .find(|(at, _)| *at == path)
        .map(|(_, content)| content)
}

// spec(SYSTEM): `SYSTEM` sets the harness's global instructions, the equivalent of a global `AGENTS.md`.
// spec(SYSTEM across harnesses): | `codex` | `~/.codex/AGENTS.md` |
// spec(SYSTEM): The values of repeated `SYSTEM` lines concatenate in file order, separated by a blank line.
#[test]
fn system_goes_to_codex_agents_md() {
    assert_eq!(codex::INSTRUCTIONS, "/home/agent/.codex/AGENTS.md");
    let values = ["Be careful.", "Never push to main.\n\n", "Ask first.\n"];
    let rendered = codex_file(&values, codex::INSTRUCTIONS).expect("no AGENTS.md");
    golden_in("codex", "AGENTS.md", &rendered);
    assert_eq!(codex_file(&[], codex::INSTRUCTIONS), None);
}

// spec(Run): **Updates.** The harness version changes only through the Agentfile and the lockfile.
// spec(AGENT): It prepares the harness's first-run state, so a new VM doesn't repeat the harness's setup.
#[test]
fn the_codex_configuration_turns_updates_off_and_holds_first_run_state() {
    assert_eq!(codex::CONFIGURATION, "/home/agent/.codex/config.toml");
    for system in [&[][..], &["Be careful."][..]] {
        let configuration = codex_file(system, codex::CONFIGURATION).expect("no config.toml");
        golden_in("codex", "config.toml", &configuration);
    }
    let text = String::from_utf8(codex_file(&[], codex::CONFIGURATION).unwrap()).unwrap();
    assert!(
        text.contains("check_for_update_on_startup = false"),
        "{text}"
    );
    assert!(
        text.contains("screen_reader_detection_done = true"),
        "{text}"
    );
}

// spec(MODEL): `<model>` is passed to the harness unchanged, so it accepts whatever names or aliases the harness accepts.
// spec(MODEL): Without `MODEL`, the harness uses its default model.
// spec(EFFORT): Without `EFFORT`, the harness uses its default effort.
// spec(MODEL): `MODEL` sets the model the harness uses.
#[test]
fn the_codex_model_passes_unchanged() {
    let mut lines = String::new();
    for model in [
        None,
        Some("gpt-5.5-codex"),
        Some("o3"),
        Some("-weird name"),
        Some("model=\"quoted\""),
    ] {
        let arguments = codex::arguments("0.169.0", model, None, Mode::Edit, false);
        lines.push_str(&format!("{model:?}: {arguments:?}\n"));
    }
    golden_in("codex", "model.txt", lines.as_bytes());
}

// spec(EFFORT): A level the harness doesn't accept is a build warning, and the adapter uses the nearest lower level, or the harness's lowest level if none is lower.
// spec(EFFORT): `EFFORT` sets how much the model reasons before it answers.
#[test]
fn each_codex_effort_maps_to_a_level_the_version_accepts() {
    let mut lines = String::new();
    for version in CODEX_VERSIONS {
        for effort in EFFORTS {
            let (level, warning) = codex::effort(version, effort);
            let arguments = codex::arguments(version, None, Some(effort), Mode::Full, false);
            lines.push_str(&format!(
                "{version} {}: {level:?} {arguments:?}{}\n",
                effort.name(),
                warning.map_or(String::new(), |warning| format!(", warning: {warning}"))
            ));
        }
    }
    golden_in("codex", "effort.txt", lines.as_bytes());
}

// spec(EFFORT under Codex): With Codex, the adapter also sets the effort of plan mode (`plan_mode_reasoning_effort`), so plan mode uses the same level, and a project's settings can't pick another.
#[test]
fn codex_plan_mode_gets_the_effort() {
    for version in CODEX_VERSIONS {
        for interactive in [false, true] {
            for mode in MODES {
                for effort in [None].into_iter().chain(EFFORTS.map(Some)) {
                    let arguments = codex::arguments(version, None, effort, mode, interactive);
                    let efforts: Vec<&str> = (arguments.windows(2))
                        .filter(|pair| pair[0] == "-c")
                        .filter(|pair| {
                            ["model_reasoning_effort=", "plan_mode_reasoning_effort="]
                                .iter()
                                .any(|key| pair[1].starts_with(key))
                        })
                        .map(|pair| pair[1].as_str())
                        .collect();
                    let run = format!("{version} {mode:?} {interactive} {effort:?}");
                    let Some(effort) = effort else {
                        assert!(efforts.is_empty(), "{run} {efforts:?}");
                        continue;
                    };
                    let (level, _) = codex::effort(version, effort);
                    assert_eq!(
                        efforts,
                        [
                            format!("model_reasoning_effort=\"{level}\""),
                            format!("plan_mode_reasoning_effort=\"{level}\""),
                        ],
                        "{run}"
                    );
                }
            }
        }
    }
}

// spec(MODE across harnesses): | `read` | reads and explores, and doesn't edit. In an interactive Claude Code run, approving its plan lets it start editing, and in an interactive Antigravity run, approving a command outside its sandbox lets that command edit. In an Antigravity session, `ap` refuses each tool call that Antigravity asks about, such as an edit, a command, or a read outside its workspace, which ends the turn. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so that session can still change a share there | `plan` | `read-only` sandbox, approval `never` | `default`, the sandbox, `proceed-in-sandbox`, and a deny rule `write_file(*)`. In a session, only `default` | The `plan` agent. `read`, `glob`, `grep`, and `question` are allowed, a policy denies `edit`, and every other action asks |
// spec(MODE across harnesses): | `ask` | reads, and asks before anything else. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so it can change a share there | `default` | `read-only` sandbox, approval `on-request` | `default` | The `build` agent. `read`, `glob`, `grep`, and `question` are allowed, and every other action asks |
// spec(MODE across harnesses): | `edit` | also edits files in its workspace. Claude Code asks before commands other than common file operations. Codex runs commands inside its sandbox and asks before leaving it. So does Antigravity, except in a session, where it asks before each command. OpenCode asks before every command | `acceptEdits` | `workspace-write` sandbox, approval `on-request` | `accept-edits`, the sandbox, `proceed-in-sandbox`, and an allow rule `write_file(<directory>)` for each directory of the workspace. In a session, `accept-edits`, with no sandbox | As `ask`, with `edit` allowed in the workspace |
// spec(MODE across harnesses): | `auto` | runs without routine prompts. The harness's own reviewer checks actions beyond reads and workspace edits (Claude Code) or beyond the sandbox (Codex and Antigravity). OpenCode has no reviewer and no sandbox, so it is close to `full`, and the VM is the boundary | `auto` | `workspace-write` sandbox, approval `on-request`, reviewer `auto_review` | `auto`. Where the locked version refuses it with the `AUTH` method, `edit`'s settings, with a build warning | The `build` agent, with OpenCode's own default rules, which allow every action, except that reading a `.env` file asks |
// spec(MODE across harnesses): | `full` | skips permission prompts and the harness's checks, except the few actions the harness never auto-approves. The VM is the boundary | `bypassPermissions` | `--dangerously-bypass-approvals-and-sandbox` | `--dangerously-skip-permissions` | Every action allowed, `.env` files included, and `--auto` on a headless run |
// spec(MODE across harnesses): Except under OpenCode, the adapter sets the mode on the harness's command line, with flags, Codex's `-c` overrides, or a settings file it writes, or with `session/set_mode` in an Antigravity session, every time it starts the harness, including on `--resume`, so a project's settings or an earlier session can't pick a different one.
// spec(MODE under Codex): With `auto`, the adapter turns it on (`sandbox_workspace_write.network_access`), because `NETWORK` already decides what the agent can reach.
// spec(MODE under Codex): With `edit`, it stays off, so Codex asks before commands that need the network.
// spec(MODE under Codex): In a headless Codex run, `MODE auto` uses `codex exec --approve-for-me`, which selects the same sandbox, approval policy, and reviewer.
// spec(MODE): `MODE` sets how much the harness does inside the VM without asking.
#[test]
fn each_codex_mode_is_set_on_the_command_line() {
    let mut lines = String::new();
    for version in CODEX_VERSIONS {
        for interactive in [false, true] {
            for mode in MODES {
                let arguments = codex::arguments(
                    version,
                    Some("gpt-5.5-codex"),
                    Some(Effort::High),
                    mode,
                    interactive,
                );
                let run = if interactive {
                    "interactive"
                } else {
                    "headless"
                };
                lines.push_str(&format!("{version} {run} {}: {arguments:?}\n", mode.name()));
            }
        }
    }
    golden_in("codex", "mode.txt", lines.as_bytes());
}

// spec(MODE under Codex): In a session, `codex app-server` takes only `-c` overrides.
// spec(MODE under Codex): So `full` is the `danger-full-access` sandbox and approval `never`, which `--dangerously-bypass-approvals-and-sandbox` sets.
// spec(MODE under Codex): With `edit` and `auto`, the Codex adapter sets `sandbox_workspace_write.writable_roots` to the workspace, in place of `--add-dir` and of the empty list.
#[test]
fn a_codex_session_sets_what_an_interactive_run_does_with_overrides() {
    let (model, effort) = (Some("gpt-5.5-codex"), Some(Effort::High));
    let directories = ["/work", "/srv/data"];
    let mut lines = String::new();
    for version in CODEX_VERSIONS {
        for mode in MODES {
            let session = codex::session_arguments(version, model, effort, mode, &directories);
            lines.push_str(&format!("{version} {}: {session:?}\n", mode.name()));
            // The interactive run's options, each as its override.
            let mut expected = vec!["app-server".to_owned()];
            let interactive = codex::arguments(version, model, effort, mode, true);
            let mut given = interactive.iter();
            while let Some(option) = given.next() {
                let set: &[&str] = match option.as_str() {
                    "-c" => match given.next().unwrap().as_str() {
                        "sandbox_workspace_write.writable_roots=[]" => {
                            &[r#"sandbox_workspace_write.writable_roots=["/work", "/srv/data"]"#]
                        }
                        value => &[value],
                    },
                    "--model" => &[&format!("model=\"{}\"", given.next().unwrap())],
                    "--dangerously-bypass-approvals-and-sandbox" => &[
                        "sandbox_mode=\"danger-full-access\"",
                        "approval_policy=\"never\"",
                    ],
                    "--no-daemon" | "--dangerously-bypass-hook-trust" => &[],
                    other => panic!("{version} {mode:?}: {other}"),
                };
                for value in set {
                    expected.extend(["-c".to_owned(), (*value).to_owned()]);
                }
            }
            let workspace = codex::workspace(&directories, mode);
            expected.extend(workspace[workspace.len() - 2..].iter().cloned());
            assert_eq!(session, expected, "{version} {mode:?}");
        }
    }
    golden_in("codex", "session.txt", lines.as_bytes());
}

// spec(MODE under Codex): With `edit` and `auto`, the Codex adapter also empties `sandbox_workspace_write.writable_roots`, so a project's settings can't add directories the sandbox lets the agent write.
#[test]
fn a_codex_project_cant_add_writable_roots() {
    let empty = "sandbox_workspace_write.writable_roots=[]";
    for version in CODEX_VERSIONS {
        for interactive in [false, true] {
            for mode in MODES {
                let arguments = codex::arguments(version, None, None, mode, interactive);
                let emptied = (arguments.windows(2)).any(|pair| pair == ["-c", empty]);
                let writes = matches!(mode, Mode::Edit | Mode::Auto);
                assert_eq!(emptied, writes, "{version} {mode:?} {interactive}");
            }
        }
    }
}

// spec(MODE under Codex): With `auto`, the Codex adapter also keeps `features.guardian_approval` on, and blanks the instructions a project can give the reviewer in `[auto_review]`, such as `policy`, so a project can't turn the reviewer off or give it instructions with those keys.
#[test]
fn a_codex_project_cant_change_the_reviewer() {
    let on = "features.guardian_approval=true";
    for version in CODEX_VERSIONS {
        for interactive in [false, true] {
            for mode in MODES {
                let arguments = codex::arguments(version, None, None, mode, interactive);
                let overrides: Vec<&str> = (arguments.windows(2))
                    .filter(|pair| pair[0] == "-c")
                    .map(|pair| pair[1].as_str())
                    .filter(|value| {
                        value.starts_with("auto_review.") || value.starts_with("features.")
                    })
                    .collect();
                let run = format!("{version} {mode:?} {interactive}");
                if mode != Mode::Auto {
                    assert!(overrides.is_empty(), "{run} {overrides:?}");
                    continue;
                }
                assert!(overrides.contains(&on), "{run}");
                assert!(overrides.contains(&"auto_review.policy=\"\""), "{run}");
                for value in overrides {
                    let blank = value.starts_with("auto_review.") && value.ends_with("=\"\"");
                    assert!(
                        blank || value == on || value == GUARDIAN_V2_OFF,
                        "{run} {value}"
                    );
                }
            }
        }
    }
}

/// The override that keeps Codex's guardian v2 off.
const GUARDIAN_V2_OFF: &str = "features.guardianv2=false";

// spec(MODE under Codex): With `auto`, the Codex adapter also keeps `features.guardianv2` off, as it is by default, so a project can't use that key to turn on the classifier that lets Codex approve an action without asking the reviewer.
#[test]
fn a_codex_project_cant_skip_the_reviewer() {
    for version in CODEX_VERSIONS {
        for interactive in [false, true] {
            for mode in MODES {
                let arguments = codex::arguments(version, None, None, mode, interactive);
                let off = (arguments.windows(2)).any(|pair| pair == ["-c", GUARDIAN_V2_OFF]);
                assert_eq!(off, mode == Mode::Auto, "{version} {mode:?} {interactive}");
            }
        }
    }
}

// spec(WORKDIR under Codex): A headless Codex run can start in a directory that isn't a git repository, such as `/home/agent`, because the adapter passes `codex exec --skip-git-repo-check`.
#[test]
fn a_headless_codex_run_skips_the_git_repository_check() {
    for version in CODEX_VERSIONS {
        for mode in MODES {
            let headless = codex::arguments(version, None, None, mode, false);
            assert_eq!(
                headless[..2],
                ["exec", "--skip-git-repo-check"],
                "{version}"
            );
            let interactive = codex::arguments(version, None, None, mode, true);
            assert!(!interactive.iter().any(|a| a == "--skip-git-repo-check"));
        }
    }
}

// spec(MODE): The default is `auto`.
#[test]
fn a_codex_agentfile_without_mode_starts_in_auto() {
    let instructions = agentfile::parse("AGENT codex\nOS minimal\n").unwrap();
    let settings = agentfile::Settings::read(&instructions).unwrap();
    let arguments = codex::arguments("0.169.0", None, None, settings.mode, false);
    assert_eq!(
        arguments,
        [
            "exec",
            "--skip-git-repo-check",
            "--dangerously-bypass-hook-trust",
            "--approve-for-me",
            "-c",
            "sandbox_workspace_write.network_access=true",
            "-c",
            "sandbox_workspace_write.writable_roots=[]",
            "-c",
            "features.guardian_approval=true",
            "-c",
            GUARDIAN_V2_OFF,
            "-c",
            "auto_review.policy=\"\"",
            "-c",
            "auto_review.experimental_conversation_history_prompt=\"\""
        ]
    );
}

/// The errors the adapter for `agent`'s harness finds in `lines`.
fn reserved_errors(agent: &str, lines: &str) -> Vec<agentfile::Error> {
    let instructions = agentfile::parse(&format!("AGENT {agent}\n{lines}")).unwrap();
    let settings = agentfile::Settings::read(&instructions).unwrap();
    let reserved = ap::adapter::reserved(settings.agent.harness, settings.provider());
    agentfile::reserved(&instructions, &reserved)
}

/// What `show` gives for each provider whose key `AUTH key` knows under
/// OpenCode, in the order of SPEC.md's table, each after its name.
fn each_provider(show: fn(agentfile::Harness, Option<&str>) -> String) -> String {
    (opencode::PROVIDERS.iter())
        .map(|known| {
            let shown = show(agentfile::Harness::OpenCode, Some(known.name));
            format!("{}:\n{shown}", known.name)
        })
        .collect()
}

/// The variables the adapter for `harness` and `provider` keeps, one per line, each after
/// the reason it is kept: `set` when `ap` or the adapter sets it, `sign-in`
/// when the harness reads it for sign-in, and `key` when `AUTH key` reads it.
fn reserved_variables(harness: agentfile::Harness, provider: Option<&str>) -> String {
    let reserved = ap::adapter::reserved(harness, provider);
    let mut lines = String::new();
    for (why, names) in [
        ("set", reserved.set.as_slice()),
        ("sign-in", reserved.sign_in),
        ("key", &[reserved.key]),
    ] {
        for name in names {
            lines.push_str(&format!("{why} {name}\n"));
        }
    }
    lines
}

#[test]
fn each_adapter_keeps_its_variables() {
    golden(
        "reserved.txt",
        reserved_variables(agentfile::Harness::Claude, None).as_bytes(),
    );
    golden_in(
        "codex",
        "reserved.txt",
        reserved_variables(agentfile::Harness::Codex, None).as_bytes(),
    );
    golden_in(
        "antigravity",
        "reserved.txt",
        reserved_variables(agentfile::Harness::Antigravity, None).as_bytes(),
    );
    golden_in(
        "opencode",
        "reserved.txt",
        each_provider(reserved_variables).as_bytes(),
    );
}

#[test]
fn each_adapter_keeps_the_variables_the_guest_names_the_bundle_with() {
    let mut env = Vec::new();
    guest::agent::name_bundle(&mut env);
    assert!(!env.is_empty());
    for harness in [
        agentfile::Harness::Claude,
        agentfile::Harness::Codex,
        agentfile::Harness::Antigravity,
        agentfile::Harness::OpenCode,
    ] {
        let reserved = ap::adapter::reserved(harness, None);
        for (name, _) in &env {
            let name = std::str::from_utf8(name).unwrap();
            assert!(reserved.set.contains(&name), "{harness:?}: {name}");
        }
    }
}

// spec(ENV): None of the three can use a name that the adapter sets, such as `CLAUDE_CONFIG_DIR`, another name whose value the run would replace, such as `HOME`, `USER`, `LOGNAME`, or a certificate variable under [SECRET](#secret), or a name that the harness reads for sign-in, because only [`AUTH`](#auth) signs the harness in.
// spec(Guest environment under Codex): | `CODEX_HOME` | Every run of `codex` |
#[test]
fn an_agentfile_cannot_move_codex_home() {
    for line in ["ENV CODEX_HOME /home/agent/c", "SECRET CODEX_HOME"] {
        let source = format!("AGENT codex\nOS minimal\n{line}\n");
        let errors = agentfile::parse_for(&source, ap::adapter::reserved).unwrap_err();
        assert_eq!(errors.len(), 1, "{source:?}: {errors:?}");
        assert_eq!(errors[0].line, 3, "{source:?}: {errors:?}");
        let message = &errors[0].message;
        assert!(message.contains("`CODEX_HOME`"), "{message}");
    }
    // The adapter sets it to the directory its own files are in.
    let home = "/home/agent/.codex";
    let environment = codex::environment();
    assert_eq!(environment, [("CODEX_HOME".to_owned(), home.to_owned())]);
    for path in [codex::INSTRUCTIONS, codex::CONFIGURATION, codex::SESSIONS] {
        assert!(path.starts_with(&format!("{home}/")), "{path}");
    }
}

#[test]
fn one_harness_may_use_what_the_other_keeps() {
    let claude = "ENV CODEX_API_KEY x\nENV CODEX_HOME x\nSECRET OPENAI_API_KEY\n\
                  SECRET MINE @chatgpt.com\nNETWORK +\n";
    assert!(reserved_errors("claude", claude).is_empty());
    let codex =
        "ENV CLAUDE_CONFIG_DIR x\nSECRET ANTHROPIC_API_KEY\nSECRET MINE @claude.ai\nNETWORK +\n";
    assert!(reserved_errors("codex", codex).is_empty());
    assert_eq!(reserved_errors("claude", codex).len(), 3);
    assert_eq!(reserved_errors("codex", claude).len(), 4);
}

// spec(ENV): An `ENV` value that reads the host variable of a hidden `SECRET` or `SEAL`, or the one that [`AUTH key`](#auth) takes its key from, is an error, as in `ENV TOKEN $GITHUB_TOKEN` with `SECRET GITHUB_TOKEN`, because it would hand the agent the value that the other line hides.
#[test]
fn an_env_value_cannot_read_the_key_auth_key_hides() {
    for (agent, key, model) in [
        ("claude", claude::KEY, ""),
        ("codex", codex::KEY, ""),
        ("opencode", "OPENROUTER_API_KEY", "MODEL openrouter/a\n"),
    ] {
        for value in [
            format!("${key}"),
            format!("${{{key}}}"),
            format!("${{{key}:-none}}"),
            format!("\"x-api-key: ${key}\""),
        ] {
            let env = format!("ENV LEAK {value}");
            for (lines, env_line, auth_line) in [
                (format!("AUTH key\n{env}\n"), 4, 3),
                (format!("{env}\nAUTH key\n"), 3, 4),
            ] {
                let source = format!("AGENT {agent}\nOS minimal\n{lines}{model}");
                let errors = agentfile::parse_for(&source, ap::adapter::reserved).unwrap_err();
                let lines: Vec<usize> = errors.iter().map(|error| error.line).collect();
                assert_eq!(lines, [env_line], "{source:?}: {errors:?}");
                let message = &errors[0].message;
                for named in [
                    "`ENV LEAK`",
                    &format!("`${key}`"),
                    &format!("line {auth_line}"),
                    "`AUTH key`",
                    "Remove",
                ] {
                    assert!(message.contains(named), "{named}: {message}");
                }
            }
        }
        // Without `AUTH key`, or with `\$`, the value reads no hidden key.
        let mut allowed = vec![
            format!("ENV LEAK ${key}\n"),
            format!("AUTH key\nENV LEAK \\${key}\n"),
        ];
        if agent == "claude" {
            // `AUTH token` works only with Claude Code.
            allowed.push(format!("AUTH token\nENV LEAK ${key}\n"));
        } else {
            // Codex reads `OPENAI_API_KEY` to sign in, but `AUTH key` doesn't,
            // and it is another provider's key for OpenCode here.
            allowed.push("AUTH key\nENV LEAK $OPENAI_API_KEY\n".to_string());
        }
        for lines in allowed {
            let source = format!("AGENT {agent}\nOS minimal\n{lines}{model}");
            let parsed = agentfile::parse_for(&source, ap::adapter::reserved);
            assert!(parsed.is_ok(), "{source:?}: {parsed:?}");
        }
    }
}

/// The Agentfile the workspace golden files show, and whether each `SHARE`
/// is a directory on the host, in line order.
const SHARES: &str = "\
SHARE ./app
SHARE ./notes.md ~/notes.md ro
SHARE /var/log/output.log rw
SHARE /var/log/error.log rw
SHARE ./data /srv/my.data
SHARE \"./My Notes\"
SHARE ./app /srv/app
";
const SHARE_DIRECTORIES: [bool; 7] = [true, false, false, false, true, true, true];

/// The Agentfile's shares, for `agent`, as [`ap::adapter::workspace`] takes
/// them, and the directories it gives.
fn shares(agent: &str) -> (String, Vec<String>) {
    let text = format!("AGENT {agent}\n{SHARES}");
    let instructions = agentfile::parse(&text).unwrap();
    let placed = agentfile::GuestPath::read(&instructions, "project").unwrap();
    assert_eq!(placed.len(), SHARE_DIRECTORIES.len());
    let paths: Vec<(&str, bool)> = (placed.iter().zip(SHARE_DIRECTORIES))
        .map(|(placed, directory)| (placed.path.as_str(), directory))
        .collect();
    let directories = ap::adapter::workspace(paths.iter().copied());
    let mut shown = text.clone();
    for (path, directory) in &paths {
        let kind = if *directory { "directory" } else { "file" };
        shown.push_str(&format!("# {kind} {path}\n"));
    }
    (shown, directories.into_iter().map(str::to_owned).collect())
}

// spec(MODE): The harness's workspace is the working directory plus every `SHARE` and `REPO`.
// spec(MODE): The adapter adds those on the harness's command line, with `--add-dir` or a configuration override.
// spec(MODE): For a single file, it adds the parent directory, unless that is the home directory.
#[test]
fn every_share_joins_the_claude_workspace() {
    let (shown, directories) = shares("claude");
    let directories: Vec<&str> = directories.iter().map(String::as_str).collect();
    let arguments = claude::workspace(&directories);
    golden(
        "workspace.txt",
        format!("{shown}{arguments:?}\n").as_bytes(),
    );
    assert!(claude::workspace(&[]).is_empty());
}

// spec(MODE): The harness's workspace is the working directory plus every `SHARE` and `REPO`.
// spec(MODE): The adapter adds those on the harness's command line, with `--add-dir` or a configuration override.
// spec(MODE): For a single file, it adds the parent directory, unless that is the home directory.
// spec(Run under Codex): The Codex adapter marks every share as trusted (`trust_level = "trusted"`), so Codex loads a repository's own configuration, hooks, and rules.
#[test]
fn every_share_joins_the_codex_workspace_and_is_trusted() {
    let (shown, directories) = shares("codex");
    let directories: Vec<&str> = directories.iter().map(String::as_str).collect();
    let arguments = codex::workspace(&directories, Mode::Edit);
    golden_in(
        "codex",
        "workspace.txt",
        format!("{shown}{arguments:?}\n").as_bytes(),
    );
    assert!(codex::workspace(&[], Mode::Edit).is_empty());
    let quoted = codex::workspace(&["/srv/a\"b\\c"], Mode::Edit);
    assert_eq!(
        quoted[3],
        r#"projects={"/srv/a\"b\\c"={trust_level="trusted"}}"#
    );
}

// spec(MODE under Codex): With `read` and `ask`, Codex's `read-only` sandbox lets it read every file, so the Codex adapter adds no directory with `--add-dir`, which an interactive Codex refuses with that sandbox.
#[test]
fn the_codex_adapter_adds_no_directory_to_a_read_only_sandbox() {
    // Real Codex starts in T2. This checks the adapter's part: `--add-dir`
    // goes with every mode but those two, whose sandbox is `read-only`, and
    // each share is still trusted.
    let (_, directories) = shares("codex");
    let directories: Vec<&str> = directories.iter().map(String::as_str).collect();
    for version in CODEX_VERSIONS {
        for interactive in [false, true] {
            for mode in MODES {
                let read_only = matches!(mode, Mode::Read | Mode::Ask);
                let arguments = codex::arguments(version, None, None, mode, interactive);
                let sandbox = "sandbox_mode=\"read-only\"";
                let run = format!("{version} {mode:?} {interactive}");
                assert_eq!(arguments.iter().any(|a| a == sandbox), read_only, "{run}");
                let workspace = codex::workspace(&directories, mode);
                let added = workspace.iter().filter(|a| *a == "--add-dir").count();
                let expected = if read_only { 0 } else { directories.len() };
                assert_eq!(added, expected, "{run}");
                assert!(workspace.last().unwrap().starts_with("projects="), "{run}");
            }
        }
    }
}

// spec(Run under Codex): When Codex's working directory isn't in a linked git worktree, Codex loads none of them from a trusted share that doesn't hold that directory.
// spec(Run under Codex): When Codex's working directory is in a linked git worktree whose `.git` file points into a share's main checkout, Codex takes the hooks for each `.codex` directory it loads from the worktree from the main checkout's `.codex` at the same relative path, and none from the worktree's own.
// spec(Run under Codex): Codex loads the worktree's own configuration and rules, and none of the main checkout's.
// spec(Run under Codex): When the worktree's `.git` file points nowhere in the guest, as when only the worktree is shared, Codex treats it as a checkout that isn't linked.
// spec(Run under Codex): So it loads the worktree's own configuration, hooks, and rules, and none of the main checkout's.
#[test]
fn the_codex_adapter_points_at_no_shares_codex_directory() {
    // Real Codex decides which share's `.codex` it loads in T2. This checks
    // the adapter's part: no argument names a share's `.codex`, or a file
    // in it, and no override sets hooks.
    let (_, directories) = shares("codex");
    let directories: Vec<&str> = directories.iter().map(String::as_str).collect();
    for version in CODEX_VERSIONS {
        for interactive in [false, true] {
            for mode in MODES {
                let mut arguments = codex::arguments(version, None, None, mode, interactive);
                arguments.extend(codex::workspace(&directories, mode));
                let run = format!("{version} {mode:?} {interactive}");
                assert!(!arguments.iter().any(|a| a.contains(".codex")), "{run}");
                let hooks = (arguments.windows(2))
                    .any(|pair| pair[0] == "-c" && pair[1].starts_with("hooks"));
                assert!(!hooks, "{run}");
            }
        }
    }
}

// spec(MODE under Codex): With `read`, `ask`, `edit`, or `auto`, when the working directory is a share, a rule in its `.codex/rules` that allows a command lets Codex run that command outside its sandbox without asking.
// spec(MODE under Codex): With `auto`, when the working directory is a share, its `.codex/config.toml` can still name a model catalog (`model_catalog_json`) that gives Codex's reviewer its own policy, policy template, and model, and turns guardian v2's classifier on with its own threshold and instructions.
#[test]
fn a_codex_share_that_is_the_working_directory_keeps_its_rules() {
    // Real Codex follows the rule and loads the catalog in T2. This checks
    // the adapter's part. Codex loads a directory's `.codex/rules` and
    // `.codex/config.toml` only when it trusts the directory. So in each of
    // these modes, the adapter trusts every share that can be the working
    // directory, doesn't bypass the sandbox, and names no catalog of its own.
    let (_, directories) = shares("codex");
    let directories: Vec<&str> = directories.iter().map(String::as_str).collect();
    for version in CODEX_VERSIONS {
        for interactive in [false, true] {
            for mode in [Mode::Read, Mode::Ask, Mode::Edit, Mode::Auto] {
                let mut arguments = codex::arguments(version, None, None, mode, interactive);
                arguments.extend(codex::workspace(&directories, mode));
                let run = format!("{version} {mode:?} {interactive}");
                let bypass = "--dangerously-bypass-approvals-and-sandbox";
                assert!(!arguments.iter().any(|a| a == bypass), "{run}");
                let catalog = "model_catalog_json";
                assert!(!arguments.iter().any(|a| a.contains(catalog)), "{run}");
                let overrides: Vec<&str> = (arguments.windows(2))
                    .filter(|pair| pair[0] == "-c")
                    .map(|pair| pair[1].as_str())
                    .collect();
                let projects: Vec<&str> = (overrides.iter().copied())
                    .filter(|value| value.starts_with("projects"))
                    .collect();
                assert_eq!(projects.len(), 1, "{run} {projects:?}");
                for share in &directories {
                    let trusted = format!("\"{share}\"={{trust_level=\"trusted\"}}");
                    assert!(projects[0].contains(&trusted), "{run} {share}");
                }
            }
        }
    }
}

// spec(Run under Codex): The Codex adapter also passes `--dangerously-bypass-hook-trust`, so in a headless and an interactive run, Codex runs a hook from a share that is its working directory without asking you to review it.
// spec(Run under Codex): Such a hook runs outside Codex's sandbox.
// spec(Run under Codex): A hook that Codex takes from a linked worktree's main checkout also runs without asking you to review it, in a headless and an interactive run, and outside Codex's sandbox.
// spec(Run under Codex): In a headless run, Codex warns that the flag is on.
// spec(PLUGIN under Codex): In a Codex agent, a plugin's hook runs without asking you to review it, in a headless and an interactive run, because the Codex adapter passes `--dangerously-bypass-hook-trust`, as [Run under Codex](#run-under-codex) says.
// spec(PLUGIN under Codex): Such a hook runs outside Codex's sandbox.
#[test]
fn every_codex_run_bypasses_hook_trust() {
    // Real Codex runs the hooks, from a share and from a plugin, in T2.
    // This checks the adapter's part: the flag, once, in every run.
    for version in CODEX_VERSIONS {
        for interactive in [false, true] {
            for mode in MODES {
                let arguments = codex::arguments(version, None, None, mode, interactive);
                let bypass = "--dangerously-bypass-hook-trust";
                let given = arguments.iter().filter(|a| *a == bypass).count();
                assert_eq!(given, 1, "{version} {mode:?} {interactive}");
            }
        }
    }
}

// spec(SECRET): The allowlist is `Authorization` and `x-api-key` for every adapter, and Antigravity's and OpenCode's add `x-goog-api-key`.
#[test]
fn antigravity_s_and_opencode_s_allowlists_add_google_s_header() {
    use agentfile::Harness::{Antigravity, Claude, Codex, OpenCode};

    let every: &[&str] = &["authorization", "x-api-key"];
    let google: &[&str] = &["authorization", "x-api-key", "x-goog-api-key"];
    for (harness, expected) in [
        (Claude, every),
        (Codex, every),
        (Antigravity, google),
        (OpenCode, google),
    ] {
        let headers: Vec<String> = (ap::adapter::headers(harness).iter())
            .map(|header| header.to_ascii_lowercase())
            .collect();
        assert_eq!(headers, expected, "{harness:?}");
    }
}

/// How each `AUTH` method signs `harness` in with `provider`, one line each.
fn sign_ins(harness: agentfile::Harness, provider: Option<&str>) -> String {
    let mut lines = String::new();
    for &auth in Auth::ALL {
        let shown = match ap::adapter::sign_in(harness, provider, auth) {
            None => "none".to_owned(),
            Some(sign_in) if sign_in.hosts.is_empty() => format!("{} visible", sign_in.variable),
            Some(sign_in) => {
                let mut shown = format!("{} hidden", sign_in.variable);
                for host in sign_in.hosts {
                    shown.push_str(&format!(" @{host}"));
                }
                shown
            }
        };
        lines.push_str(&format!("AUTH {}: {shown}\n", auth.name()));
    }
    lines
}

/// What a run of `harness` starts with, with `AUTH login` when `login`, and
/// with `PERSIST sessions` and `PERSIST home` when `sessions` and `home`:
/// each share of the agent's state, in the order the host lists it, with
/// what it keeps and the paths that show the image's files, then the
/// adapter's variables for them, then the files the run writes, and those
/// it writes only when absent.
fn persisted_start(harness: agentfile::Harness, login: bool, sessions: bool, home: bool) -> String {
    let mut lines = String::new();
    let (kept, environment) = ap::adapter::persisted(harness, login, sessions, home);
    for kept in kept {
        let keeps = match kept.keeps {
            ap::adapter::Keeps::SignIn(names) => names.join(" "),
            ap::adapter::Keeps::Sessions => "everything".to_owned(),
            ap::adapter::Keeps::Home(left_out) if left_out.is_empty() => {
                "everything, over the image's".to_owned()
            }
            ap::adapter::Keeps::Home(left_out) => {
                format!("everything but {}, over the image's", left_out.join(" "))
            }
        };
        lines.push_str(&format!("share {} keeps {keeps}\n", kept.path));
        if !kept.from_image.is_empty() {
            let shown = kept.from_image.join(" ");
            lines.push_str(&format!("share {} shows the image's {shown}\n", kept.path));
        }
    }
    for (key, value) in environment {
        lines.push_str(&format!("env {key}={value}\n"));
    }
    let files = ap::adapter::run_files(harness, "/home/agent", None, login);
    for (path, _) in files.written {
        lines.push_str(&format!("file {path}\n"));
    }
    for (path, _) in files.absent {
        lines.push_str(&format!("file {path} when absent\n"));
    }
    lines
}

// spec(AUTH under OpenCode): Under OpenCode, the sign-in lives in OpenCode's database, `~/.local/share/opencode/opencode.db`, which holds the conversation history too, so `AUTH login` keeps that history (see [PERSIST under OpenCode](#persist-under-opencode)).
// spec(PERSIST under OpenCode): The OpenCode adapter maps each `PERSIST` name to OpenCode's own files.
// spec(PERSIST under OpenCode): One database holds OpenCode's sign-in and its history, so only `AUTH login` keeps a sign-in, as [PERSIST](#persist) says.
// spec(PERSIST under Claude Code): With `AUTH login`, Claude Code writes its sign-in, first-launch, and conversation history files in the directory that the adapter names in `CLAUDE_CONFIG_DIR` (see [AUTH under Claude Code](#auth-under-claude-code)), in place of `~/.claude` and `~`.
// spec(PERSIST across harnesses): | Locks between runs | `AUTH login` | `~/.claude/.claude.json.lock` and `~/.claude/.oauth_refresh.lock` | `~/.codex/auth.lock` and `~/.codex/auth.json.lock` | None | None |
// spec(PERSIST under Claude Code): With `AUTH login`, Claude Code's locks for saving `.claude.json` and for refreshing the sign-in are kept beside those files, so while one run of an agent holds either, no other run of the agent does what it guards.
// spec(PERSIST under Claude Code): Claude Code's `.claude.json` isn't a credential file, and the adapter prepares it only when it is absent.
// spec(Guest environment under Claude Code): | `CLAUDE_CONFIG_DIR` | A run of `claude` with `AUTH login` (see [AUTH under Claude Code](#auth-under-claude-code)) |
// spec(Guest environment under Codex): | `CODEX_SQLITE_HOME` | A run of `codex` with `PERSIST sessions` and no `PERSIST home` (see [PERSIST under Codex](#persist-under-codex)) |
// spec(PLUGIN under Codex): A run with `AUTH login` has it too.
#[test]
fn each_adapter_keeps_the_sign_in_from_auth_login_with_or_without_sessions() {
    for (dir, harness) in [
        ("claude", agentfile::Harness::Claude),
        ("codex", agentfile::Harness::Codex),
        ("antigravity", agentfile::Harness::Antigravity),
        ("opencode", agentfile::Harness::OpenCode),
    ] {
        let login = persisted_start(harness, true, false, false);
        golden_in(dir, "login.txt", login.as_bytes());
        let both = persisted_start(harness, true, true, false);
        golden_in(dir, "login-sessions.txt", both.as_bytes());
        if harness == agentfile::Harness::OpenCode {
            // One database holds both, so `PERSIST` needs `AUTH login`.
            assert_eq!(login, both);
            continue;
        }
        // Without `AUTH login`, nothing of it is kept, and Claude Code's
        // state is written in place of the image's.
        let (kept, env) = ap::adapter::persisted(harness, false, true, false);
        let paths: Vec<&str> = kept.iter().map(|kept| kept.path).collect();
        let history = match harness {
            agentfile::Harness::Claude => claude::SESSIONS,
            agentfile::Harness::Codex => codex::SESSIONS,
            agentfile::Harness::Antigravity => antigravity::SESSIONS,
            agentfile::Harness::OpenCode => unreachable!("it goes on above"),
        };
        assert_eq!(paths, [history]);
        if harness == agentfile::Harness::Codex {
            assert_eq!(env, [("CODEX_SQLITE_HOME", "/tmp")], "{dir}");
        } else {
            assert!(env.is_empty(), "{dir}: {env:?}");
        }
        let files = ap::adapter::run_files(harness, "/home/agent", None, false);
        assert!(files.absent.is_empty(), "{dir}");
    }
}

// spec(PERSIST across harnesses): | `home` | The agent's whole home directory, including `sessions` but not shares | `/home/agent` | `/home/agent` | `/home/agent` | `/home/agent` |
// spec(PERSIST under Claude Code): `PERSIST home` then keeps the rest of that directory too.
// spec(PERSIST): Only `AUTH login` persists a sign-in.
// spec(PERSIST): Files the adapter manages (the harness binary and its generated configuration) are regenerated from the image on every run.
#[test]
fn each_adapter_keeps_the_whole_home_with_or_without_the_sign_in() {
    for (dir, harness) in [
        ("claude", agentfile::Harness::Claude),
        ("codex", agentfile::Harness::Codex),
        ("antigravity", agentfile::Harness::Antigravity),
    ] {
        let home = persisted_start(harness, false, false, true);
        golden_in(dir, "home.txt", home.as_bytes());
        let both = persisted_start(harness, true, false, true);
        golden_in(dir, "login-home.txt", both.as_bytes());
        // The home keeps the sessions with or without `PERSIST sessions`.
        for login in [false, true] {
            let with = persisted_start(harness, login, true, true);
            let without = persisted_start(harness, login, false, true);
            assert_eq!(with, without, "{dir} {login}");
        }
    }
    // OpenCode's home holds its database, and needs `AUTH login`.
    let harness = agentfile::Harness::OpenCode;
    let home = persisted_start(harness, true, false, true);
    golden_in("opencode", "login-home.txt", home.as_bytes());
    assert_eq!(persisted_start(harness, true, true, true), home);
}

// spec(PERSIST under Antigravity): Under `AGENT antigravity`, with or without `AUTH login`, `PERSIST home` leaves out `~/.gemini/antigravity-cli/mcp`, because Antigravity lists there the tools of each MCP server it starts, and a list from an earlier run would pass for a server that has started.
#[test]
fn antigravity_s_kept_home_leaves_out_the_tools_of_earlier_servers() {
    assert_eq!(
        antigravity::MCP_STARTED,
        "/home/agent/.gemini/antigravity-cli/mcp"
    );
    for harness in [
        agentfile::Harness::Claude,
        agentfile::Harness::Codex,
        agentfile::Harness::Antigravity,
    ] {
        for login in [false, true] {
            let (kept, _) = ap::adapter::persisted(harness, login, false, true);
            let left_out = kept.iter().find_map(|kept| match &kept.keeps {
                ap::adapter::Keeps::Home(left_out) => Some(left_out),
                _ => None,
            });
            let left_out = left_out.unwrap_or_else(|| panic!("{kept:?}"));
            let leaves = left_out.contains(&".gemini/antigravity-cli/mcp".into());
            assert_eq!(
                leaves,
                harness == agentfile::Harness::Antigravity,
                "{kept:?}"
            );
        }
    }
}

// spec(AUTH across harnesses): With `AUTH key`, on your host, `ap` reads `ANTHROPIC_API_KEY` for Claude Code, `CODEX_API_KEY` for Codex, and `GEMINI_API_KEY` for Antigravity, the way it reads any [secret](#secret).
#[test]
fn each_adapter_signs_in_with_a_key_and_claude_code_with_a_token() {
    golden(
        "auth.txt",
        sign_ins(agentfile::Harness::Claude, None).as_bytes(),
    );
    golden_in(
        "codex",
        "auth.txt",
        sign_ins(agentfile::Harness::Codex, None).as_bytes(),
    );
    golden_in(
        "antigravity",
        "auth.txt",
        sign_ins(agentfile::Harness::Antigravity, None).as_bytes(),
    );
    golden_in("opencode", "auth.txt", each_provider(sign_ins).as_bytes());
    // A key's hosts are the harness's own, which a `SECRET` can't bind.
    let providers =
        (opencode::PROVIDERS.iter()).map(|known| (agentfile::Harness::OpenCode, Some(known.name)));
    let others = [
        (agentfile::Harness::Claude, None),
        (agentfile::Harness::Codex, None),
        (agentfile::Harness::Antigravity, None),
    ];
    for (harness, provider) in providers.chain(others) {
        let sign_in = ap::adapter::sign_in(harness, provider, Auth::Key).unwrap();
        let own = ap::adapter::reserved(harness, provider);
        assert!(sign_in.hosts.iter().all(|host| own.hosts.contains(host)));
        assert!(own.sign_in.contains(&sign_in.variable));
    }
    assert!(claude::SIGN_IN.contains(&claude::TOKEN));
}

// spec(AUTH across harnesses): `AUTH` can appear once, and for Claude Code, Codex, and Antigravity, the adapter maps `AUTH key` to that harness's own API key, so an `AUTH key` line still works after you change `AGENT` among them.
#[test]
fn auth_appears_once_and_auth_key_works_under_either_harness() {
    for (agent, key) in [
        ("claude", "ANTHROPIC_API_KEY"),
        ("codex", "CODEX_API_KEY"),
        ("antigravity", "GEMINI_API_KEY"),
    ] {
        let source = format!("AGENT {agent}\nOS minimal\nAUTH key\n");
        let instructions = agentfile::parse_for(&source, ap::adapter::reserved).unwrap();
        let settings = agentfile::Settings::read(&instructions).unwrap();
        let auth = agentfile::Secrets::read(&instructions).unwrap().auth;
        assert_eq!(auth, Some(Auth::Key), "{agent}");
        let sign_in = ap::adapter::sign_in(settings.agent.harness, None, auth.unwrap()).unwrap();
        assert_eq!(sign_in.variable, key, "{agent}");
        let twice = format!("{source}AUTH login\n");
        let errors = agentfile::parse_for(&twice, ap::adapter::reserved).unwrap_err();
        let lines: Vec<usize> = errors.iter().map(|error| error.line).collect();
        assert_eq!(lines, [4], "{twice:?}: {errors:?}");
        let message = &errors[0].message;
        assert!(message.contains("`AUTH` can appear only once"), "{message}");
    }
}

/// What the adapter keeps for the agent in `source`, and how its `AUTH key`
/// signs it in.
fn keyed(source: &str) -> (agentfile::Reserved<'static>, ap::adapter::SignIn) {
    let instructions = agentfile::parse_for(source, ap::adapter::reserved).unwrap();
    let settings = agentfile::Settings::read(&instructions).unwrap();
    let auth = agentfile::Secrets::read(&instructions).unwrap().auth;
    let (harness, provider) = (settings.agent.harness, settings.provider());
    (
        ap::adapter::reserved(harness, provider),
        ap::adapter::sign_in(harness, provider, auth.unwrap()).unwrap(),
    )
}

// spec(AUTH across harnesses): For OpenCode, it maps `AUTH key` to the key of the provider that `MODEL` names, so after you change `AGENT` to `opencode`, the line works with a `MODEL` of that provider, such as `anthropic/claude-haiku-5-5` for the key that Claude Code read.
#[test]
fn auth_key_reads_the_same_key_after_a_change_to_opencode() {
    let lines = "OS minimal\nAUTH key\n";
    let (_, claude) = keyed(&format!("AGENT claude\nMODEL haiku\n{lines}"));
    let model = "MODEL anthropic/claude-haiku-5-5";
    let (_, opencode) = keyed(&format!("AGENT opencode\n{model}\n{lines}"));
    assert_eq!(opencode.variable, claude.variable);
    assert_eq!(opencode.hosts, ["api.anthropic.com"]);
}

// spec(AUTH under OpenCode): For `AUTH key` under OpenCode, `ap` reads the variable of `MODEL`'s provider on your host, from the table below.
// spec(AUTH under OpenCode): Under OpenCode, each provider that `AUTH key` knows has a row in this table.
// spec(AUTH under OpenCode): The key is bound to the provider's host, and its sign-in hosts are the other hosts that OpenCode's own sign-in to that provider needs.
// spec(AUTH under OpenCode): | `anthropic` | `ANTHROPIC_API_KEY` | `api.anthropic.com` | none |
// spec(AUTH under OpenCode): | `openai` | `OPENAI_API_KEY` | `api.openai.com` | `auth.openai.com` and `chatgpt.com` |
// spec(AUTH under OpenCode): | `openrouter` | `OPENROUTER_API_KEY` | `openrouter.ai` | none |
// spec(AUTH under OpenCode): | `opencode` | `OPENCODE_API_KEY` | `opencode.ai` | none |
// spec(AUTH under OpenCode): | `opencode-go` | `OPENCODE_API_KEY` | `opencode.ai` | none |
// spec(NETWORK under OpenCode): OpenCode's hosts are the bound host and the sign-in hosts of that provider's row in the table under [AUTH under OpenCode](#auth-under-opencode).
#[test]
fn opencode_s_key_and_hosts_follow_from_the_provider_in_its_model() {
    let openai = ["auth.openai.com", "chatgpt.com"];
    let rows: [(&str, &str, &str, &[&str]); 5] = [
        ("anthropic", "ANTHROPIC_API_KEY", "api.anthropic.com", &[]),
        ("openai", "OPENAI_API_KEY", "api.openai.com", &openai),
        ("openrouter", "OPENROUTER_API_KEY", "openrouter.ai", &[]),
        ("opencode", "OPENCODE_API_KEY", "opencode.ai", &[]),
        ("opencode-go", "OPENCODE_API_KEY", "opencode.ai", &[]),
    ];
    let known = opencode::PROVIDERS.iter().map(|known| known.name);
    assert!(known.eq(rows.iter().map(|row| row.0)));
    for (provider, variable, bound, sign_in_hosts) in rows {
        let source = format!("AGENT opencode\nOS minimal\nMODEL {provider}/any/model\nAUTH key\n");
        let (reserved, sign_in) = keyed(&source);
        assert_eq!(sign_in.variable, variable, "{provider}");
        assert_eq!(sign_in.hosts, [bound], "{provider}");
        assert_eq!(reserved.hosts, [&[bound], sign_in_hosts].concat());
    }
}

// spec(ENV under OpenCode): Under OpenCode, the name the harness reads for sign-in is the variable of the provider that `MODEL` names, from the table under [AUTH under OpenCode](#auth-under-opencode).
// spec(ENV under OpenCode): The key of any other provider is a name it reads only to reach a model through another provider.
// spec(SECRET under OpenCode): Under OpenCode, a key for a provider other than the one that `MODEL` names is a name the harness reads only to reach a model through another provider.
// spec(SECRET under OpenCode): So it is a `SECRET` bound to that provider's host, as in `SECRET OPENROUTER_API_KEY @openrouter.ai`.
#[test]
fn only_the_key_of_the_model_s_provider_is_opencode_s_sign_in() {
    for named in &opencode::PROVIDERS {
        for other in &opencode::PROVIDERS {
            let model = format!("MODEL {}/a", named.name);
            for line in [
                format!("ENV {} x", other.key),
                format!("SECRET {} @example.com", other.key),
                format!("SECRET {} @{}", other.key, other.hosts[0]),
            ] {
                let errors = reserved_errors("opencode", &format!("{model}\n{line}\nNETWORK +\n"));
                let case = format!("{model}, {line}: {errors:?}");
                // `opencode` and `opencode-go` share a key and a host.
                if other.key != named.key {
                    assert!(errors.is_empty(), "{case}");
                    continue;
                }
                assert_eq!(errors[0].line, 3, "{case}");
                assert!(errors[0].message.contains(other.key), "{case}");
                assert!(errors[0].message.contains("sign in"), "{case}");
            }
        }
    }
    // Without a provider, OpenCode reads no name for sign-in.
    for model in ["", "MODEL groq/a\n"] {
        let lines = format!("{model}SECRET OPENROUTER_API_KEY @openrouter.ai\nNETWORK +\n");
        assert_eq!(reserved_errors("opencode", &lines), []);
    }
}

// spec(AUTH): The adapter maps `AUTH login` to that harness's own sign-in files, so an `AUTH login` line still works after you change `AGENT` too.
// spec(AUTH under Antigravity): Under Antigravity, `AUTH login` keeps Antigravity's three credential files under `~/.gemini/antigravity-cli` and `~/.config/antigravity`, without keeping `settings.json` unless `PERSIST home` is set (see [PERSIST](#persist)).
#[test]
fn auth_login_keeps_the_sign_in_under_either_harness() {
    // Each harness's directories and credential files, from SPEC.md's
    // `PERSIST` table.
    type SignInDir<'a> = (&'a str, &'a [&'a str]);
    let cases: [(&str, &[SignInDir<'_>]); 3] = [
        ("claude", &[("/home/agent/.claude", &[".credentials.json"])]),
        ("codex", &[("/home/agent/.codex", &["auth.json"])]),
        (
            "antigravity",
            &[
                (
                    "/home/agent/.gemini/antigravity-cli",
                    &[
                        "antigravity-oauth-token-unified",
                        "antigravity-oauth-token-unified-session",
                    ],
                ),
                (
                    "/home/agent/.config/antigravity",
                    &["credential-user-scope"],
                ),
            ],
        ),
    ];
    for (agent, expected) in cases {
        let source = format!("AGENT {agent}\nOS minimal\nAUTH login\n");
        let instructions = agentfile::parse_for(&source, ap::adapter::reserved).unwrap();
        let settings = agentfile::Settings::read(&instructions).unwrap();
        let auth = agentfile::Secrets::read(&instructions).unwrap().auth;
        assert_eq!(auth, Some(Auth::Login), "{agent}");
        let (kept, _) = ap::adapter::persisted(settings.agent.harness, true, false, false);
        assert_eq!(kept.len(), expected.len(), "{agent}: {kept:?}");
        for (kept, (directory, credentials)) in kept.iter().zip(expected) {
            assert_eq!(kept.path, *directory, "{agent}");
            let ap::adapter::Keeps::SignIn(names) = &kept.keeps else {
                panic!("{agent}: {kept:?}")
            };
            for credential in *credentials {
                assert!(names.contains(credential), "{agent}: {names:?}");
            }
            if agent == "antigravity" {
                assert!(!names.contains(&"settings.json"), "{agent}: {names:?}");
            }
        }
    }
    let files = ap::adapter::run_files(agentfile::Harness::Antigravity, "/home/agent", None, true);
    assert!(files.written.is_empty(), "{files:?}");
    assert_eq!(files.absent.len(), 1, "{files:?}");
    assert_eq!(files.absent[0].0, antigravity::SETTINGS);
}

// spec(AUTH): The adapter never turns off a sign-in method the harness offers.
#[test]
fn no_adapter_output_limits_how_the_harness_signs_in() {
    // The settings that limit sign-in: Claude Code's `forceLoginMethod` and
    // `forceLoginOrgUUID`, and Codex's `forced_login_method` and
    // `forced_chatgpt_workspace_id`.
    const LIMITS: [&str; 4] = [
        "forceLoginMethod",
        "forceLoginOrgUUID",
        "forced_login_method",
        "forced_chatgpt_workspace_id",
    ];
    let system = [b"Be careful.".to_vec()];
    let placeholder = b"0123456789abcdef0123456789abcdef";
    let mut outputs: Vec<(String, Vec<u8>)> = Vec::new();
    let mut add = |what: String, bytes: Vec<u8>| outputs.push((what, bytes));
    for mode in MODES {
        for (path, bytes) in claude::files(&system, mode) {
            add(format!("claude {mode:?} {path}"), bytes);
        }
        for version in VERSIONS {
            for effort in [None].into_iter().chain(EFFORTS.map(Some)) {
                let what = format!("claude {version} {mode:?} {effort:?}");
                let arguments = claude::arguments(version, Some("opus"), effort, mode);
                add(what.clone(), arguments.join(" ").into_bytes());
                let environment = claude::environment(version, effort);
                add(what, format!("{environment:?}").into_bytes());
            }
        }
        for version in CODEX_VERSIONS {
            for interactive in [false, true] {
                for effort in [None].into_iter().chain(EFFORTS.map(Some)) {
                    let arguments =
                        codex::arguments(version, Some("gpt"), effort, mode, interactive);
                    let what = format!("codex {version} {mode:?} {interactive} {effort:?}");
                    add(what, arguments.join(" ").into_bytes());
                }
            }
        }
    }
    add(
        "codex".to_owned(),
        format!("{:?}", codex::environment()).into_bytes(),
    );
    for (path, bytes) in codex::files(&system) {
        add(format!("codex {path}"), bytes);
    }
    for harness in [agentfile::Harness::Claude, agentfile::Harness::Codex] {
        for (given, login) in [(None, false), (Some(&placeholder[..]), false), (None, true)] {
            let files = ap::adapter::run_files(harness, "/home/agent", given, login);
            for (path, bytes) in files.written.into_iter().chain(files.absent) {
                add(format!("{harness:?} run {path}"), bytes);
            }
        }
    }
    assert!(outputs.len() > 100, "{}", outputs.len());
    for (what, bytes) in &outputs {
        let text = String::from_utf8_lossy(bytes);
        for limit in LIMITS {
            assert!(!text.contains(limit), "{what} sets {limit}: {text}");
        }
    }
}

// spec(ENV): A name the harness reads only to reach a model through another provider, such as Claude Code's `ANTHROPIC_FOUNDRY_API_KEY`, `AWS_BEARER_TOKEN_BEDROCK`, or `CLAUDE_CODE_USE_VERTEX`, isn't one it reads for sign-in, because `AUTH key` and `AUTH token` hold a credential only for the harness's own provider.
// spec(ENV under Claude Code): Claude Code's `ANTHROPIC_CUSTOM_HEADERS` is a name the harness reads for sign-in, because an `Authorization` or `x-api-key` header in it signs Claude Code in.
#[test]
fn another_providers_names_are_not_claude_codes_sign_in() {
    // Claude Code 2.1.330 reads each of these to reach Foundry, Bedrock, or
    // Vertex.
    for name in [
        "ANTHROPIC_FOUNDRY_API_KEY",
        "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
        "ANTHROPIC_FOUNDRY_RESOURCE",
        "AWS_BEARER_TOKEN_BEDROCK",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_FOUNDRY",
        "CLAUDE_CODE_USE_VERTEX",
        "ANTHROPIC_VERTEX_PROJECT_ID",
    ] {
        for line in [
            format!("ENV {name} x"),
            format!("SECRET {name} @example.com"),
            format!("SECRET {name} visible"),
        ] {
            let source = format!("AGENT claude\nOS minimal\n{line}\nNETWORK +\n");
            let parsed = agentfile::parse_for(&source, ap::adapter::reserved);
            assert!(parsed.is_ok(), "{line}: {parsed:?}");
        }
    }
    for line in [
        "ENV ANTHROPIC_CUSTOM_HEADERS x",
        "SECRET ANTHROPIC_CUSTOM_HEADERS @example.com",
        "SECRET ANTHROPIC_CUSTOM_HEADERS visible",
    ] {
        let source = format!("AGENT claude\nOS minimal\n{line}\nNETWORK +\n");
        let errors = agentfile::parse_for(&source, ap::adapter::reserved).unwrap_err();
        assert_eq!(errors.len(), 1, "{line}: {errors:?}");
        assert_eq!(errors[0].line, 3, "{line}");
        let message = &errors[0].message;
        assert!(message.contains("`ANTHROPIC_CUSTOM_HEADERS`"), "{message}");
        assert!(message.contains("`AUTH`"), "{message}");
        // Codex doesn't read it, so it's an ordinary name there.
        let codex = source.replace("AGENT claude", "AGENT codex");
        let parsed = agentfile::parse_for(&codex, ap::adapter::reserved);
        assert!(parsed.is_ok(), "codex {line}: {parsed:?}");
    }
}

// Claude Code approves a key from its environment by the key's last 20
// characters, in `customApiKeyResponses.approved`.
#[test]
fn a_keyed_runs_state_approves_its_placeholder_alone() {
    let placeholder = b"0123456789abcdef0123456789abcdef";
    let files = ap::adapter::run_files(agentfile::Harness::Claude, "/", Some(placeholder), false);
    let paths: Vec<&str> = files.written.iter().map(|(path, _)| *path).collect();
    assert_eq!(paths, [claude::STATE]);
    golden("claude-key.json", &files.written[0].1);
}

// spec(AUTH under Codex): With `AUTH key`, each run holds the placeholder in `~/.codex/auth.json`, because an interactive Codex and `codex app-server` don't read `CODEX_API_KEY`.
#[test]
fn a_keyed_codex_runs_sign_in_holds_its_placeholder() {
    let files = ap::adapter::run_files(agentfile::Harness::Codex, "/", Some(b"0123abcd"), false);
    let signed_in = b"{\"OPENAI_API_KEY\":\"0123abcd\"}\n".to_vec();
    assert_eq!(files.written, [("/home/agent/.codex/auth.json", signed_in)]);
    assert_eq!(files.absent, []);
}

// spec(Run under Claude Code): Each run also marks its working directory and every directory above it as trusted, so an interactive run whose working directory is in a git repository doesn't ask whether to trust it.
#[test]
fn a_runs_state_trusts_its_working_directory_and_every_directory_above_it() {
    let files = ap::adapter::run_files(
        agentfile::Harness::Claude,
        "/home/agent/project",
        None,
        false,
    );
    let paths: Vec<&str> = files.written.iter().map(|(path, _)| *path).collect();
    assert_eq!(paths, [claude::STATE]);
    golden("claude-run.json", &files.written[0].1);
    // The path is made normal, and written as a JSON string.
    let state = claude::state("/home//agent/./x/../a \"b\" \\c\u{1}/", None);
    let state = String::from_utf8(state).unwrap();
    assert_eq!(
        trusted(&state),
        ["/", "/home", "/home/agent", "/home/agent/a \"b\" \\c\u{1}"],
        "{state}"
    );
    let codex = ap::adapter::run_files(agentfile::Harness::Codex, "/home/agent", None, false);
    assert_eq!(codex, ap::adapter::RunFiles::default());
}

// Claude Code looks its trust records up by the path the kernel resolves, so
// the state trusts the path the guest resolves the working directory to.
// spec(Run under Claude Code): Each run also marks the directory its working directory resolves to, and every directory above it, as trusted, so Claude Code loads the MCP servers and hooks that a project's agent definitions in `.claude/agents` declare even when the working directory goes through a symlink.
#[test]
fn a_runs_state_also_trusts_the_directory_its_working_directory_resolves_to() {
    let placeholder = b"0123456789abcdef0123456789abcdef";
    let files = ap::adapter::run_files(
        agentfile::Harness::Claude,
        "/home/agent/work/current",
        Some(placeholder),
        false,
    );
    let (path, given) = (files.written[0].0.as_bytes(), &files.written[0].1);
    let resolved = |directory: &str| {
        ap::adapter::resolved_file(path, given, given, directory.as_bytes())
            .map(|state| String::from_utf8(state).unwrap())
    };
    let state = resolved("/home/agent/work/a \"b\" \\c").expect("no new records");
    assert_eq!(
        trusted(&state),
        [
            "/",
            "/home",
            "/home/agent",
            "/home/agent/work",
            "/home/agent/work/current",
            "/home/agent/work/a \"b\" \\c",
        ],
        "{state}"
    );
    // The rest of the state stays as it was.
    let approved = &placeholder[12..];
    let approved = std::str::from_utf8(approved).unwrap();
    assert!(state.ends_with(&format!(
        "\n  }},\n  \"customApiKeyResponses\": {{\n    \"approved\": [\n      \"{approved}\"\n    ]\n  }}\n}}\n"
    )));
    // A directory it trusts already, a path that isn't text, and another
    // file change nothing.
    assert_eq!(resolved("/home/agent/work"), None);
    assert_eq!(resolved("/home/agent/work/current/"), None);
    let text = ap::adapter::resolved_file(path, given, given, b"/home/agent/\xff");
    assert_eq!(text, None);
    let other = ap::adapter::resolved_file(claude::SETTINGS.as_bytes(), given, given, b"/x");
    assert_eq!(other, None);
    // With `AUTH login`, the state the run writes only when it is absent
    // trusts that directory too.
    let files = ap::adapter::run_files(
        agentfile::Harness::Claude,
        "/home/agent/work/current",
        None,
        true,
    );
    let (path, given) = (files.absent[0].0.as_bytes(), &files.absent[0].1);
    let state = ap::adapter::resolved_file(path, given, given, b"/home/agent/work/a");
    let state = String::from_utf8(state.expect("no new records")).unwrap();
    assert!(
        trusted(&state).ends_with(&["/home/agent/work/a".to_owned()]),
        "{state}"
    );
}

// `AUTH login` keeps the lock beside the state, so the runs share both.
// `PERSIST home` keeps the other state, which one run at a time has.
#[test]
fn only_the_state_that_runs_share_has_a_lock_for_saving_it() {
    let lock = format!("{}.lock", claude::LOGIN_STATE);
    let of = |path: &str| claude::save_lock(path.as_bytes());
    assert_eq!(of(claude::LOGIN_STATE), Some(lock.as_str()));
    assert_eq!(of(claude::STATE), None);
}

// Claude Code keeps a record for each directory it ran in, which trusts it
// only once you accept the trust dialog, and writes its state as
// `JSON.stringify(state, null, 2)` does.
// spec(PERSIST under Claude Code): When the agent keeps a `.claude.json` already, a run marks its working directory, the directory it resolves to, and every directory above each, as trusted there, as [Run under Claude Code](#run-under-claude-code) says.
// spec(PERSIST under Claude Code): It changes nothing else the file holds.
// spec(PERSIST under Claude Code): It writes the file in the layout Claude Code writes, and can escape a character in a string another way, such as a newline as `\u000a`.
// spec(PERSIST under Claude Code): It leaves alone a kept `.claude.json` that isn't a regular file holding a JSON object that `ap` can read, or whose `projects`, if it has one, or a record there, isn't an object.
#[test]
fn a_kept_state_gains_only_the_trust_it_lacks() {
    let path = claude::LOGIN_STATE.as_bytes();
    let given = claude::state("/", None);
    let trust = |kept: &str, directory: &str| {
        ap::adapter::resolved_file(path, &given, kept.as_bytes(), directory.as_bytes())
            .map(|state| String::from_utf8(state).unwrap())
    };
    let kept = "{\n  \"tips\": {\n    \"a\": 1.50e3,\n    \"b\": [\n      null,\n      \"\\u00e9 \\\"x\\\"\"\n    ]\n  },\n  \
                \"projects\": {\n    \"/\": {\n      \"hasTrustDialogAccepted\": true\n    },\n    \
                \"/a\": {\n      \"mcpServers\": {},\n      \"hasTrustDialogAccepted\": false\n    },\n    \
                \"/a/b\": {\n      \"allowedTools\": []\n    },\n    \
                \"/a/b\": {\n      \"hasTrustDialogAccepted\": \"no\"\n    }\n  }\n}\n\n";
    let state = trust(kept, "/a/b/c").expect("no new records");
    // The record a JSON reader in JavaScript keeps for a name is the last.
    let trusted = kept
        .replace(
            "\"hasTrustDialogAccepted\": false",
            "\"hasTrustDialogAccepted\": true",
        )
        .replace(
            "\"hasTrustDialogAccepted\": \"no\"",
            "\"hasTrustDialogAccepted\": true",
        )
        .replace(
            "\n    }\n  }\n}",
            "\n    },\n    \"/a/b/c\": {\n      \"hasTrustDialogAccepted\": true\n    }\n  }\n}",
        );
    // A string is written with what it holds, if not as it was written.
    let trusted = trusted.replace("\\u00e9", "\u{e9}");
    assert_eq!(state, trusted);
    assert_eq!(trust(&state, "/a/b/c"), None);
    assert_eq!(trust(&state, "/a"), None);

    // A record where nothing records its directory goes last, and so do
    // the projects where nothing records them.
    let state = trust("{\"projects\":{\"/\":{\"a\":1}}}", "/x").unwrap();
    let records = "\"/\": {\n      \"a\": 1,\n      \"hasTrustDialogAccepted\": true\n    },\n    \
                   \"/x\": {\n      \"hasTrustDialogAccepted\": true\n    }";
    assert_eq!(
        state,
        format!("{{\n  \"projects\": {{\n    {records}\n  }}\n}}")
    );
    let state = trust("{\"a\":true}", "/").unwrap();
    assert_eq!(
        state,
        "{\n  \"a\": true,\n  \"projects\": {\n    \"/\": {\n      \"hasTrustDialogAccepted\": true\n    }\n  }\n}"
    );

    // A newline in a string is escaped another way than Claude Code's.
    let state = trust("{\"a\": \"x\\ny\", \"projects\": {\"/\": {}}}", "/").unwrap();
    assert!(state.starts_with("{\n  \"a\": \"x\\u000ay\",\n"), "{state}");

    // A state that isn't JSON, or isn't shaped as Claude Code's, stays as
    // it was.
    for kept in [
        "not json",
        "[]",
        "{\"projects\": []}",
        "{\"projects\": {\"/\": true}}",
        "{\"projects\": {\"/x\": true}}",
        "{\"projects\": {}} {}",
    ] {
        assert_eq!(trust(kept, "/"), None, "{kept}");
    }
}

// A key's placeholder is new on each run. Claude Code keeps each key you
// approve after the ones before, and each key you refuse in `rejected`.
// spec(PERSIST under Claude Code): With `AUTH key`, it also approves the run's placeholder there, beside the keys the file approves already, as [AUTH under Claude Code](#auth-under-claude-code) says.
// spec(PERSIST under Claude Code): It changes nothing else the file holds.
// spec(PERSIST under Claude Code): With `AUTH key`, it also leaves alone one whose `customApiKeyResponses`, if it has one, isn't an object, or whose `approved` there, if it has one, isn't an array.
#[test]
fn a_kept_state_gains_the_runs_approval_beside_its_own() {
    let placeholder = b"0123456789abcdef0123456789abcdef";
    let files = ap::adapter::run_files(agentfile::Harness::Claude, "/", Some(placeholder), false);
    let (path, given) = (files.written[0].0.as_bytes(), &files.written[0].1);
    let added = |kept: &str| {
        ap::adapter::resolved_file(path, given, kept.as_bytes(), b"/")
            .map(|state| String::from_utf8(state).unwrap())
    };
    // Claude Code approves a key by its last 20 characters.
    let approved = "\"cdef0123456789abcdef\"";
    let trusted =
        "\"projects\": {\n    \"/\": {\n      \"hasTrustDialogAccepted\": true\n    }\n  }";
    let kept = format!(
        "{{\n  {trusted},\n  \"customApiKeyResponses\": {{\n    \"approved\": [\n      \
         \"an-earlier-key-12345\"\n    ],\n    \"rejected\": [\n      \"a-refused-key-123456\"\n    \
         ]\n  }}\n}}"
    );
    let state = added(&kept).expect("no approval");
    let earlier = "\"an-earlier-key-12345\"";
    let both = format!("{earlier},\n      {approved}");
    assert_eq!(state, kept.replace(earlier, &both));
    assert_eq!(added(&state), None);

    // Where nothing lists the approved keys, the list goes last.
    let kept = format!(
        "{{\n  {trusted},\n  \"customApiKeyResponses\": {{\n    \"rejected\": []\n  }}\n}}"
    );
    let list = format!("\"rejected\": [],\n    \"approved\": [\n      {approved}\n    ]");
    assert_eq!(added(&kept), Some(kept.replace("\"rejected\": []", &list)));
    let kept = format!("{{\n  {trusted}\n}}\n");
    let responses = format!(
        "{trusted},\n  \"customApiKeyResponses\": {{\n    \"approved\": [\n      {approved}\n    ]\n  }}"
    );
    assert_eq!(added(&kept), Some(kept.replace(trusted, &responses)));

    // A state whose approved keys aren't a list in an object stays as it
    // was, though it lacks the trust too.
    for kept in [
        "{\"customApiKeyResponses\": []}",
        "{\"customApiKeyResponses\": {\"approved\": {}}}",
        "{\"customApiKeyResponses\": {\"approved\": \"cdef0123456789abcdef\"}}",
        "{\"customApiKeyResponses\": {}, \"customApiKeyResponses\": null}",
    ] {
        assert_eq!(added(kept), None, "{kept}");
    }
    // A run with no key leaves them as they are.
    let unkeyed = claude::state("/", None);
    let kept = "{\"customApiKeyResponses\": []}";
    let state = ap::adapter::resolved_file(path, &unkeyed, kept.as_bytes(), b"/");
    let state = String::from_utf8(state.expect("no new records")).unwrap();
    assert!(
        state.starts_with("{\n  \"customApiKeyResponses\": [],\n"),
        "{state}"
    );
}

/// The directories that `state`, Claude Code's, trusts, in its order.
fn trusted(state: &str) -> Vec<String> {
    let parsed = extensions::json::parse(state).expect(state);
    let Some(extensions::json::Value::Object(projects)) = parsed.get("projects") else {
        panic!("{state}");
    };
    projects.iter().map(|(path, _)| path.clone()).collect()
}

/// The worked example in SPEC.md's NETWORK section.
fn worked_example_fence() -> &'static str {
    include_str!("../../../SPEC.md")
        .split("```\n")
        .find(|fence| fence.starts_with("# Allows https://api.anthropic.com/"))
        .unwrap()
}

/// How the proxy decides an HTTPS request for `url`, such as
/// `https://api.anthropic.com/v1/messages`, under the worked example's rules
/// in SPEC.md's NETWORK section, with `harness`'s hosts as its adapter lists
/// them.
fn worked_example(harness: agentfile::Harness, url: &str) -> String {
    worked_example_with(harness, None, url)
}

/// What [`worked_example`] gives when `MODEL` names `provider`.
fn worked_example_with(harness: agentfile::Harness, provider: Option<&str>, url: &str) -> String {
    let agent = format!("AGENT {}\n", harness.name());
    let example = worked_example_fence().replace("AGENT claude\n", &agent);
    let instructions = agentfile::parse(&example).unwrap();
    let network = agentfile::Network::read(&instructions).unwrap();
    let rest = url.strip_prefix("https://").unwrap();
    let (name, target) = rest.split_at(rest.find('/').unwrap());
    let connection = net::Connection {
        name: Some(name),
        address: "93.184.215.14".parse().unwrap(),
        port: 443,
        request: Some(net::Request {
            scheme: agentfile::Scheme::Https,
            target,
        }),
        on_your_host: false,
    };
    let hosts = ap::adapter::reserved(harness, provider).hosts;
    match net::proxied(&network, hosts, &connection) {
        net::Proxied::Harness => "allow by harness host".to_owned(),
        net::Proxied::HarnessByDefault => "allow by default".to_owned(),
        net::Proxied::Decided(decision) => match (decision.sign, decision.by) {
            (agentfile::Sign::Deny, net::By::Default) => "deny by default".to_owned(),
            other => format!("{other:?}"),
        },
        net::Proxied::Loopback => "loopback".to_owned(),
        net::Proxied::Metadata => "metadata".to_owned(),
        net::Proxied::Local => "local".to_owned(),
    }
}

// spec(NETWORK): **Harness hosts.** The hosts the harness needs for its model API and sign-in stay allowed under `NETWORK -`, so an agent never loses its own model.
// spec(NETWORK): A bare `NETWORK -` denies every destination that no rule allows.
// spec(NETWORK under Antigravity): Under Antigravity, the harness hosts are `aicode.googleapis.com`, `businessaicode.googleapis.com`, `daily-cloudcode-pa.googleapis.com`, `generativelanguage.googleapis.com`, `oauth2.googleapis.com`, and `www.googleapis.com`; telemetry (`play.googleapis.com`), plugin marketplace manifests (`www.gstatic.com`), and profile avatars (`lh3.googleusercontent.com`) get no harness host.
#[test]
fn the_worked_example_decides_harness_hosts_as_its_comments_say() {
    use agentfile::Harness::{Antigravity, Claude, Codex};
    let anthropic = "https://api.anthropic.com/v1/messages";
    let openai = "https://api.openai.com/v1/responses";
    for comment in [
        format!("# Allows {anthropic}, on a harness host.\nAGENT claude\n"),
        format!("# Denies {openai}, on a harness host of codex.\nNETWORK -\n"),
    ] {
        assert!(worked_example_fence().contains(&comment), "{comment}");
    }
    assert_eq!(worked_example(Claude, anthropic), "allow by harness host");
    assert_eq!(worked_example(Claude, openai), "deny by default");
    // Under `AGENT codex`, the hosts trade places.
    assert_eq!(worked_example(Codex, openai), "allow by harness host");
    assert_eq!(worked_example(Codex, anthropic), "deny by default");
    // Under `AGENT antigravity`, the model and Google sign-in hosts stay allowed,
    // while telemetry, marketplace manifests, avatars, and other harnesses' hosts
    // are denied by default.
    for host in [
        "aicode.googleapis.com",
        "businessaicode.googleapis.com",
        "daily-cloudcode-pa.googleapis.com",
        "generativelanguage.googleapis.com",
        "oauth2.googleapis.com",
        "www.googleapis.com",
    ] {
        let url = format!("https://{host}/v1");
        assert_eq!(
            worked_example(Antigravity, &url),
            "allow by harness host",
            "{host}"
        );
    }
    for host in [
        "play.googleapis.com",
        "www.gstatic.com",
        "lh3.googleusercontent.com",
        "api.anthropic.com",
        "api.openai.com",
    ] {
        let url = format!("https://{host}/v1");
        assert_eq!(
            worked_example(Antigravity, &url),
            "deny by default",
            "{host}"
        );
    }
}

// spec(NETWORK under OpenCode): With no `MODEL`, or with a provider outside that table, OpenCode has no harness host, so under `NETWORK -`, the agent can lose its own model.
// spec(NETWORK under OpenCode): OpenCode's other calls, such as to `models.opencode.ai` for its catalog of models, get no harness host, and a turn works without them.
// spec(MODEL under OpenCode): That is no harness host, so under `NETWORK -`, unless a rule allows it, OpenCode retries each turn for up to an hour, and then the turn fails, and the run goes on.
#[test]
fn under_opencode_the_worked_example_s_harness_hosts_follow_the_provider() {
    let decide = |provider, host: &str| {
        let url = format!("https://{host}/v1");
        worked_example_with(agentfile::Harness::OpenCode, provider, &url)
    };
    for named in &opencode::PROVIDERS {
        for other in &opencode::PROVIDERS {
            for host in other.hosts {
                let expected = match named.hosts.contains(host) {
                    true => "allow by harness host",
                    false => "deny by default",
                };
                assert_eq!(
                    decide(Some(named.name), host),
                    expected,
                    "{}: {host}",
                    named.name
                );
            }
        }
        // Real OpenCode takes a turn without its catalog in T2.
        assert_eq!(
            decide(Some(named.name), "models.opencode.ai"),
            "deny by default"
        );
    }
    // Real OpenCode retries a turn whose model this denies in T2.
    for provider in [None, Some("google")] {
        for host in [
            "opencode.ai",
            "api.anthropic.com",
            "generativelanguage.googleapis.com",
        ] {
            assert_eq!(
                decide(provider, host),
                "deny by default",
                "{provider:?}: {host}"
            );
        }
    }
}

/// What a `SKILL ./review` layer holds for `harness`, as one line for each
/// path, with its kind, mode, and owner, then each file's content.
fn skill_layer(harness: agentfile::Harness) -> Vec<u8> {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("adapter-skill");
    let _ = fs::remove_dir_all(&root);
    let review = root.join("review");
    fs::create_dir_all(review.join("scripts")).unwrap();
    fs::write(
        review.join("SKILL.md"),
        "---\nname: review\ndescription: Reviews a change.\n---\n\nRun `scripts/check.sh`.\n",
    )
    .unwrap();
    fs::write(review.join("scripts/check.sh"), "git diff --check\n").unwrap();
    // The modes come from the host, so they don't depend on the umask.
    use std::os::unix::fs::PermissionsExt;
    for (path, mode) in [
        ("", 0o755),
        ("scripts", 0o750),
        ("SKILL.md", 0o644),
        ("scripts/check.sh", 0o755),
    ] {
        fs::set_permissions(review.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
    let host = ap::paths::HostPath::resolve("./review", &root, &root).unwrap();
    let (layer, _) = ap::add::Layer::skills("./review", &[], &host, harness).unwrap();
    listed(&layer.image().unwrap()).into_bytes()
}

/// The layer `image`, as one line for each path, with its kind, mode, and
/// owner, then each file's content.
fn listed(image: &[u8]) -> String {
    use common::erofs::Entry;
    let (found, owners) = common::erofs::read_image(image);
    let mut listing = String::new();
    let mut contents = String::new();
    for (path, entry) in &found {
        let (uid, gid) = owners[path];
        let (kind, mode, target) = match entry {
            Entry::Dir(mode) => ("d", *mode, String::new()),
            Entry::File(mode, data) => {
                contents.push_str(&format!("=== {path}\n{}", String::from_utf8_lossy(data)));
                ("f", *mode, String::new())
            }
            Entry::Symlink(target) => {
                let target = format!(" -> {}", String::from_utf8_lossy(target));
                ("l", 0o777, target)
            }
        };
        listing.push_str(&format!("{kind} {mode:o} {uid}:{gid} {path}{target}\n"));
    }
    listing.push_str(&contents);
    listing
}

// spec(SKILL): The adapter writes skills to the harness's skills directory.
// spec(SKILL under Antigravity): Under `AGENT antigravity`, the harness's skills directory is `~/.gemini/config/skills`.
// spec(SKILL under Antigravity): Antigravity loads no nested `SKILL.md` inside a skill and skips no skill named `synced`.
// spec(SKILL under OpenCode): Under OpenCode, the harness's skills directory is `~/.config/opencode/skills`.
// spec(SKILL under OpenCode): OpenCode reads it after `~/.claude/skills` and `~/.agents/skills`, so a skill there wins over one with the same name in those.
// spec(SKILL under OpenCode): A skill with that name in a project's `.opencode/skills` still wins over it.
#[test]
fn each_adapter_puts_a_skill_in_its_skills_directory() {
    // For OpenCode, this is the adapter's share: the skill is in this one
    // directory, under its own name. Real OpenCode proves the order in T2.
    golden("skill.txt", &skill_layer(agentfile::Harness::Claude));
    golden_in(
        "codex",
        "skill.txt",
        &skill_layer(agentfile::Harness::Codex),
    );
    golden_in(
        "antigravity",
        "skill.txt",
        &skill_layer(agentfile::Harness::Antigravity),
    );
    golden_in(
        "opencode",
        "skill.txt",
        &skill_layer(agentfile::Harness::OpenCode),
    );
    assert!(!ap::adapter::nested_skills(agentfile::Harness::Antigravity));
    assert_eq!(
        ap::adapter::unloaded(agentfile::Harness::Antigravity, None, "synced"),
        None
    );
}

/// What a `PLUGIN ./tools` layer holds for `harness`, as [`skill_layer`]
/// shows a `SKILL` layer, then what points the harness at it: Claude Code's
/// arguments, or the configuration of Codex or OpenCode, then the layer's
/// warnings. The
/// plugin is written for `written_for`, in its own format, with the skill
/// `lint` and the MCP server `notes`, and for Claude Code the command
/// `hello`, and for Antigravity the subagent `reviewer`. With `hooked`, a
/// Claude Code plugin has a hook on `Stop`, which each harness fires, and
/// one on `Notification`, which Codex and Antigravity never fire. OpenCode
/// fires neither.
fn plugin_layer(
    written_for: agentfile::Harness,
    harness: agentfile::Harness,
    hooked: bool,
) -> Vec<u8> {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "adapter-plugin-{written_for:?}-{harness:?}-{hooked}"
    ));
    let _ = fs::remove_dir_all(&root);
    let tools = root.join("tools");
    fs::create_dir_all(tools.join("skills/lint")).unwrap();
    let skill = "---\nname: lint\ndescription: Lints the code.\n---\n\nRun the linter.\n";
    fs::write(tools.join("skills/lint/SKILL.md"), skill).unwrap();
    let mut files = vec![("", 0o755), ("skills", 0o755), ("skills/lint", 0o755)];
    files.extend([("skills/lint/SKILL.md", 0o644), ("server.sh", 0o755)]);
    fs::write(tools.join("server.sh"), "#!/bin/sh\nexec cat\n").unwrap();
    match written_for {
        agentfile::Harness::Claude => {
            fs::create_dir_all(tools.join(".claude-plugin")).unwrap();
            fs::create_dir_all(tools.join("commands")).unwrap();
            fs::write(
                tools.join(".claude-plugin/plugin.json"),
                "{\"name\": \"tools\"}\n",
            )
            .unwrap();
            fs::write(
                tools.join("commands/hello.md"),
                "---\ndescription: Says hello.\n---\n\nSay hello.\n",
            )
            .unwrap();
            fs::write(
                tools.join(".mcp.json"),
                "{\"mcpServers\": {\"notes\": {\"command\": \"${CLAUDE_PLUGIN_ROOT}/server.sh\"}}}\n",
            )
            .unwrap();
            files.extend([
                (".claude-plugin", 0o755),
                (".claude-plugin/plugin.json", 0o644),
                ("commands", 0o755),
                ("commands/hello.md", 0o644),
                (".mcp.json", 0o644),
            ]);
            if hooked {
                fs::create_dir_all(tools.join("hooks")).unwrap();
                fs::write(
                    tools.join("hooks/hooks.json"),
                    "{\"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \
                     \"${CLAUDE_PLUGIN_ROOT}/stop.sh\"}]}], \"Notification\": [{\"hooks\": \
                     [{\"type\": \"command\", \"command\": \"true\"}]}]}}\n",
                )
                .unwrap();
                files.extend([("hooks", 0o755), ("hooks/hooks.json", 0o644)]);
            }
        }
        agentfile::Harness::Codex => {
            fs::write(
                tools.join("plugin.json"),
                "{\"$schema\": \"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json\", \
                 \"name\": \"tools\"}\n",
            )
            .unwrap();
            fs::write(
                tools.join("mcp.json"),
                "{\"$schema\": \"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json\", \
                 \"mcpServers\": {\"notes\": {\"type\": \"stdio\", \"command\": \"./server.sh\"}}}\n",
            )
            .unwrap();
            files.extend([("plugin.json", 0o644), ("mcp.json", 0o644)]);
        }
        agentfile::Harness::Antigravity => {
            fs::create_dir_all(tools.join(".antigravity-plugin")).unwrap();
            fs::create_dir_all(tools.join("agents")).unwrap();
            fs::write(
                tools.join(".antigravity-plugin/plugin.json"),
                "{\"name\": \"tools\", \"version\": \"1.0.0\"}\n",
            )
            .unwrap();
            fs::write(
                tools.join("mcp_config.json"),
                "{\"mcpServers\": {\"notes\": {\"command\": \"./server.sh\"}}}\n",
            )
            .unwrap();
            fs::write(
                tools.join("agents/review.md"),
                "---\nname: reviewer\ndescription: Reviews the code.\n---\n\nReview.\n",
            )
            .unwrap();
            files.extend([
                (".antigravity-plugin", 0o755),
                (".antigravity-plugin/plugin.json", 0o644),
                ("mcp_config.json", 0o644),
                ("agents", 0o755),
                ("agents/review.md", 0o644),
            ]);
        }
        agentfile::Harness::OpenCode => unreachable!("it has no plugin format"),
    }
    // The modes come from the host, so they don't depend on the umask.
    use std::os::unix::fs::PermissionsExt;
    for (path, mode) in files {
        fs::set_permissions(tools.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
    installed_plugin(&root, harness)
}

/// The listing that [`plugin_layer`] says, for the plugin `./tools` in `root`.
fn installed_plugin(root: &Path, harness: agentfile::Harness) -> Vec<u8> {
    let host = ap::paths::HostPath::resolve("./tools", root, root).unwrap();
    let (layer, found) = ap::add::Layer::plugins("./tools", &[], &host, harness).unwrap();
    let warnings = layer.warnings.clone();
    let mut listing = listed(&layer.image().unwrap());
    match harness {
        agentfile::Harness::Claude => {
            let directory = claude::plugin_dir(1, &found[0].name);
            let directory = format!("{}/{directory}", claude::PLUGINS);
            let arguments = claude::plugin_arguments(&[directory]).join(" ");
            listing.push_str(&format!("=== arguments\n{arguments}\n"));
        }
        agentfile::Harness::Codex | agentfile::Harness::OpenCode => {
            let tier = (agentfile::Os::Minimal, false);
            let servers = ap::adapter::registers_plugins(harness)
                .then(|| found.iter().flat_map(|plugin| plugin.servers.clone()))
                .map(Vec::from_iter);
            let files = ap::adapter::extension_files(harness, tier, servers.as_deref(), &found);
            for (path, content) in files {
                let content = String::from_utf8(content).unwrap();
                listing.push_str(&format!("=== {path}\n{content}"));
            }
        }
        agentfile::Harness::Antigravity => {}
    }
    for warning in &warnings {
        listing.push_str(&format!("=== warning\n{warning}\n"));
    }
    listing.into_bytes()
}

// An `ap` before this one named each directory only by a number, which counted
// from the agent's first plugin.
#[test]
fn a_run_finds_claude_code_s_plugins_in_the_order_of_the_agentfile() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("adapter-plugin-dirs");
    let _ = fs::remove_dir_all(&root);
    let layer = |instruction: &str, names: &[&str]| {
        let dir = |entries| erofs::Dir {
            mode: 0o755,
            entries,
        };
        let mut plugins = BTreeMap::new();
        for name in names {
            let plugin = erofs::Node::Dir(dir(BTreeMap::new()));
            plugins.insert(name.as_bytes().to_vec(), plugin);
        }
        let mut top = dir(plugins);
        for name in ["plugins", "ap", "etc"] {
            let inner = (name.as_bytes().to_vec(), erofs::Node::Dir(top));
            top = dir(BTreeMap::from([inner]));
        }
        let mut image = Vec::new();
        erofs::write(top, &mut image).unwrap();
        store::Layer {
            key: String::new(),
            digest: store::Layers::new(&root).put(&image, 3).unwrap(),
            instruction: instruction.to_owned(),
        }
    };
    let layers = [
        layer("PLUGIN ./market b c a", &["1-b", "2-c", "10-a"]),
        layer("ADD ./plugins /etc/ap/plugins", &["1-x"]),
        layer("PLUGIN ./other", &["1-o"]),
        layer("PLUGIN ./older x y", &["9", "10"]),
    ];
    let dirs = |harness| ap::adapter::plugin_dirs(harness, &root, &layers).unwrap();
    let expected = ["1-b", "2-c", "10-a", "1-o", "9", "10"];
    let expected = expected.map(|name| format!("/etc/ap/plugins/{name}"));
    assert_eq!(dirs(agentfile::Harness::Claude), expected);
    assert!(dirs(agentfile::Harness::Codex).is_empty());
}

// spec(PLUGIN): `ap` renders a plugin's skills, commands, subagents, hooks, and MCP servers for the harness version in the lockfile, as a plugin in the harness's own format.
// spec(PLUGIN under Claude Code): A plugin rendered for Claude Code gets `.claude-plugin/plugin.json`.
// spec(PLUGIN under Codex): A plugin rendered for Codex gets a root `plugin.json` in the Agent Plugins 1.0 format, unless the plugin has a hook on an event Codex fires, or an MCP server that names a variable by a key, as [PLUGIN across harnesses](#plugin-across-harnesses) says.
#[test]
fn each_adapter_puts_a_plugin_where_its_harness_loads_it() {
    use agentfile::Harness::{Antigravity, Claude, Codex};
    golden("plugin.txt", &plugin_layer(Claude, Claude, false));
    golden_in("codex", "plugin.txt", &plugin_layer(Codex, Codex, false));
    golden_in(
        "antigravity",
        "plugin.txt",
        &plugin_layer(Antigravity, Antigravity, false),
    );
}

// spec(PLUGIN under Antigravity): A plugin rendered for Antigravity gets `.antigravity-plugin/plugin.json`, which Antigravity reads before a root `plugin.json` that the plugin keeps among its other files.
#[test]
fn the_antigravity_adapter_translates_a_plugin_written_for_claude_code() {
    use agentfile::Harness::{Antigravity, Claude};
    golden_in(
        "antigravity",
        "translated.txt",
        &plugin_layer(Claude, Antigravity, true),
    );
}

// spec(PLUGIN): `ap` translates it for the harness set by `AGENT`, whatever format the plugin was written in.
// spec(Build): **Translation.** The harness adapter renders `SYSTEM`, `PLUGIN`, `SKILL`, and `MCP` into the harness's own files.
// spec(PLUGIN): A component with no equivalent in that harness, such as a command or a subagent for Codex, or a hook on an event the harness never fires, produces a build warning that names it.
#[test]
fn each_adapter_translates_a_plugin_written_for_the_other_harness() {
    use agentfile::Harness::{Claude, Codex};
    golden("translated.txt", &plugin_layer(Codex, Claude, false));
    golden_in(
        "codex",
        "translated.txt",
        &plugin_layer(Claude, Codex, false),
    );
}

// spec(PLUGIN across harnesses): | Skills | `skills/` | `skills/` | `skills/` | `~/.config/opencode/skills/<plugin>/` |
// spec(PLUGIN across harnesses): | Commands | `commands/` | none | none | `~/.config/opencode/commands/<plugin>/` |
// spec(PLUGIN across harnesses): | Subagents | `agents/` | none | `agents/` | `~/.config/opencode/agents/<plugin>/`, as subagents |
// spec(PLUGIN across harnesses): | Hooks | `hooks/hooks.json` | `hooks/hooks.json` | `hooks.json` | none |
// spec(PLUGIN across harnesses): | MCP servers | `.mcp.json` | `mcp.json`, or `.mcp.json` with `.codex-plugin/plugin.json` | `mcp_config.json` | The adapter's file (see [MCP under OpenCode](#mcp-under-opencode)) |
// spec(PLUGIN under OpenCode): OpenCode has no format for a plugin of the components that [PLUGIN](#plugin) names, so for OpenCode, each component is written where OpenCode reads that kind of file.
// spec(MCP under OpenCode): The OpenCode adapter sets `codemode` to false for each server in its file, a plugin's included, so OpenCode offers the server's tools to the model as tools of their own, as Claude Code does, and not through OpenCode's `execute` tool.
#[test]
fn the_opencode_adapter_puts_each_component_where_opencode_reads_it() {
    use agentfile::Harness::{Antigravity, Claude, Codex, OpenCode};
    for (file, written_for, hooked) in [
        ("plugin-from-claude.txt", Claude, true),
        ("plugin-from-codex.txt", Codex, false),
        ("plugin-from-antigravity.txt", Antigravity, false),
    ] {
        golden_in(
            "opencode",
            file,
            &plugin_layer(written_for, OpenCode, hooked),
        );
    }
}

// spec(PLUGIN under OpenCode): Under OpenCode, `ap` writes the plugin's directory in the guest in place of `${CLAUDE_PLUGIN_ROOT}`, and its data directory in place of `${CLAUDE_PLUGIN_DATA}`, in a plugin's commands, its subagents, and each skill's `SKILL.md`, because OpenCode gives the model each of them as written, and sets no such variable for a command's shell.
// spec(PLUGIN under OpenCode): In each `SKILL.md`, it writes the path of the skill's folder in the plugin's directory in place of `${CLAUDE_SKILL_DIR}`, so a path from there, such as `${CLAUDE_SKILL_DIR}/../../scripts/x.sh`, finds the plugin's own files.
// spec(PLUGIN under OpenCode): Every other variable stays as written there, such as `${PLUGIN_ROOT}`, or `$CLAUDE_PLUGIN_ROOT` with no braces, and so does every variable in a skill's other files.
// spec(PLUGIN under OpenCode): Under OpenCode, a symlink in a plugin's skill whose target leaves the skill's folder but not the plugin, such as `scripts -> ../../scripts`, leads to the same place in the plugin's directory in the guest, because OpenCode reads a copy of the folder.
// spec(PLUGIN under OpenCode): For the same reason, in the skill's `SKILL.md`, a path that starts with `../` and names a file or a folder of the plugin, or goes through a symlink in it, becomes its path in the guest.
// spec(PLUGIN under OpenCode): Such a path holds only letters, digits, and `/._-+@%~`, so in `../../scripts/*.sh`, it is `../../scripts/`.
// spec(PLUGIN under OpenCode): A path of only `..` parts, such as `../..`, stays as written, because it can be about your project instead.
// spec(PLUGIN under OpenCode): Any other relative path stays as written, and so does each one in a skill's other files, in a command, and in a subagent.
// spec(PLUGIN under OpenCode): Nothing else in a skill's folder changes.
#[test]
fn a_plugin_s_texts_name_its_own_files_by_path_under_opencode() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("adapter-plugin-texts");
    let _ = fs::remove_dir_all(&root);
    let tools = root.join("tools");
    let variables = "Run ${CLAUDE_PLUGIN_ROOT}/scripts/x.sh for ${CLAUDE_PLUGIN_DATA}/log, \
                     not $CLAUDE_PLUGIN_ROOT or ${PLUGIN_ROOT}.\n";
    let front = |name: &str| format!("---\nname: {name}\ndescription: Helps.\n---\n{variables}");
    let paths = "Found: `../../scripts/x.sh --all`, [notes](../../notes.txt#top), \
                 \"../../scripts/\", ../other/SKILL.md, ../../linked/x.sh, \
                 ../../scripts/*.sh, and _../../notes.txt_.\n\
                 Kept: ../../missing.sh, ../../../tools/notes.txt, `cd ../..`, scripts/x.sh, \
                 $DIR/../../notes.txt, ${DIR}../../notes.txt, and /srv/../../notes.txt.\n\
                 Its own: ${CLAUDE_SKILL_DIR}/more.md and \
                 ${CLAUDE_SKILL_DIR}/../../scripts/x.sh, not $CLAUDE_SKILL_DIR.\n";
    let folder = "Kept: ${CLAUDE_SKILL_DIR}.\n";
    let about = format!("{{\"content\": {}}}", json::string(variables));
    let manifest = format!(
        "{{\"name\": \"tools\", \"commands\": {{\"about\": {about}, \
         \"show\": {{\"source\": \"./commands/show.md\"}}}}}}\n"
    );
    for (path, text) in [
        (".claude-plugin/plugin.json", manifest.as_str()),
        ("agents/helper.md", &(front("helper") + folder)),
        ("commands/show.md", &(variables.to_owned() + folder)),
        ("notes.txt", "A note.\n"),
        ("scripts/x.sh", "echo ran\n"),
        ("skills/lint/SKILL.md", &(front("lint") + paths)),
        ("skills/lint/more.md", &(variables.to_owned() + paths)),
        ("skills/other/SKILL.md", &front("other")),
    ] {
        let file = tools.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, text).unwrap();
        // The modes come from the host, so they don't depend on the umask.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        for folder in file.ancestors().skip(1).take_while(|it| *it != root) {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let deep = tools.join("skills/lint/deep");
    fs::create_dir(&deep).unwrap();
    fs::set_permissions(&deep, fs::Permissions::from_mode(0o755)).unwrap();
    for (link, target) in [
        ("linked", "scripts"),
        ("skills/lint/deep/more.md", "../more.md"),
        ("skills/lint/deep/notes.txt", "../../../notes.txt"),
        ("skills/lint/again.md", "../../skills/lint/more.md"),
        ("skills/lint/out", "../../../out"),
        ("skills/lint/scripts", "../../scripts"),
    ] {
        symlink(target, tools.join(link)).unwrap();
    }
    let layer = installed_plugin(&root, agentfile::Harness::OpenCode);
    golden_in("opencode", "plugin-texts.txt", &layer);
}

/// Each rule of the subagent `id` in the file that OpenCode gets in `mode` for a
/// Claude Code plugin named `tools` with a subagent whose front matter is
/// `front`, and a server, as `<action> <resource> <effect>`.
fn subagent_rules(front: &str, mode: Mode) -> Vec<String> {
    let files = [
        (
            ".claude-plugin/plugin.json",
            r#"{"name": "tools"}"#.to_owned(),
        ),
        ("agents/a.md", format!("---\nname: one\n{front}---\nGo.\n")),
    ];
    plugin_rules(&files, mode)
}

/// The rules, as [`subagent_rules`] gives them, of the subagent `tools/one` of
/// the plugin with `files`, in the file that OpenCode gets in `mode`, for a run
/// with a share at `/data`.
fn plugin_rules(files: &[(&str, String)], mode: Mode) -> Vec<String> {
    let paths = files.iter().map(|(path, _)| *path);
    let harness = agentfile::Harness::OpenCode;
    let plugin = extensions::plugin::read("tools", paths, harness, |path| {
        let found = files.iter().find(|(one, _)| *one == path);
        Ok(std::io::Cursor::new(found.unwrap().1.clone()))
    })
    .unwrap();
    let tier = (agentfile::Os::Minimal, false);
    let image = ap::adapter::extension_files(harness, tier, None, &[plugin]);
    let [(opencode::CONFIG, image)] = image.as_slice() else {
        panic!("{image:?}")
    };
    let file = opencode::config(None, None, mode, &["/data"], false, Some((image, &[])));
    let file = json::parse(std::str::from_utf8(&file).unwrap()).unwrap();
    let agent = file
        .get("agents")
        .and_then(|agents| agents.get("tools/one"));
    let agent = agent.expect("no subagent");
    assert_eq!(agent.get("mode").and_then(Value::as_str), Some("subagent"));
    let rules = agent.get("permissions").and_then(Value::as_array).unwrap();
    (rules.iter())
        .map(|rule| {
            ["action", "resource", "effect"]
                .map(|name| rule.get(name).and_then(Value::as_str).unwrap())
                .join(" ")
        })
        .collect()
}

// spec(PLUGIN under OpenCode): A subagent's `tools` and `disallowedTools` become permission rules for it in the adapter's file, which the adapter writes with the mode's at each start.
// spec(PLUGIN under OpenCode): So a tool that the plugin allows still asks, or is refused, as the mode says, and a project's configuration can't loosen either.
// spec(PLUGIN under OpenCode): OpenCode has one permission for every tool that edits files, so a subagent that may use one of them may use each, and one that may not use one of them may use none.
// spec(PLUGIN under OpenCode): A subagent written for Antigravity that names its `tools` keeps those of its plugin's MCP servers, because Antigravity gives every subagent each server's.
#[test]
fn a_plugin_s_subagent_keeps_its_limits_and_the_mode() {
    // With no limits of its own, it has the mode's rules, as `build` has.
    let file = opencode::config(None, None, Mode::Edit, &["/data"], false, None);
    let file = json::parse(std::str::from_utf8(&file).unwrap()).unwrap();
    let top = file.get("permissions").and_then(Value::as_array).unwrap();
    assert_eq!(subagent_rules("", Mode::Edit).len(), top.len());

    let ours = [
        "* * deny",
        "external_directory * ask",
        "read * ask",
        "edit * ask",
        "read * allow",
        "external_directory /data/* allow",
        "opencode_worktree_create * deny",
        "opencode_session_move * deny",
        "cd * deny",
    ];
    assert_eq!(subagent_rules("tools: Read, Write\n", Mode::Ask), ours);
    // Each of these is last, so it wins over what `tools` allows.
    let denied = subagent_rules(
        "tools: Read, Write\ndisallowedTools: Edit, Bash(rm:*)\n",
        Mode::Ask,
    );
    let (first, last) = denied.split_at(ours.len());
    assert_eq!(first, ours);
    assert_eq!(last, ["edit * deny", "shell * deny"]);
    // What covers a tool that the mode denies doesn't give it back.
    let covering = subagent_rules("tools: mcp__opencode, mcp__opencode__*move\n", Mode::Read);
    let (first, last) = covering.split_at(covering.len() - 3);
    assert_eq!(first[2..4], ["opencode_* * ask", "opencode_*move * ask"]);
    assert_eq!(last, &ours[6..]);
    let denied = subagent_rules("disallowedTools: mcp__docs__get_*\n", Mode::Full);
    assert_eq!(denied, ["* * allow", "docs_get_* * deny"]);
    let denied = subagent_rules("disallowedTools: [mcp__docs]\n", Mode::Full);
    assert_eq!(denied, ["* * allow", "docs_* * deny"]);
    // A server's tool, as Claude Code names it, is the one that OpenCode has.
    let tools = "tools: mcp__plugin_tools_my_notes__add-one, mcp__docs__*, mcp__ap__start_agent\n";
    assert_eq!(
        subagent_rules(tools, Mode::Full),
        [
            "* * deny",
            "external_directory * allow",
            "my_notes_add-one * allow",
            "docs_* * allow",
            "ap_start_agent * allow",
        ]
    );
    // A server's name can have a `__` too, so each can be the one before the tool.
    let tools = "disallowedTools: mcp__plugin_tools_my__notes___add\n";
    assert_eq!(
        subagent_rules(tools, Mode::Full),
        [
            "* * allow",
            "my_notes___add * deny",
            "my__notes__add * deny",
        ]
    );
    // None of the tools is one that OpenCode has, so it may use none.
    let none = subagent_rules("tools: KillShell\n", Mode::Full);
    assert_eq!(none, ["* * deny", "external_directory * allow"]);

    let files = [
        (".antigravity-plugin/plugin.json", r#"{"name": "tools"}"#),
        (
            "mcp_config.json",
            r#"{"mcpServers": {"my 🚀notes": {"command": "cat"}}}"#,
        ),
        (
            "agents/a.md",
            "---\nname: one\ndescription: Looks.\ntools: [read_file]\n---\nGo.\n",
        ),
    ]
    .map(|(path, text)| (path, text.to_owned()));
    assert_eq!(
        plugin_rules(&files, Mode::Full),
        [
            "* * deny",
            "external_directory * allow",
            "read * allow",
            "glob * allow",
            "grep * allow",
            "my___notes_* * allow",
        ]
    );
}

/// `text`, a file of OpenCode's configuration, as OpenCode 2.5.1 reads it, in a
/// guest with no variables and no files: it takes out each `{env:` and `{file:`
/// with all that follows it up to the next `}`, before it reads the rest as
/// JSON. It reads no file that isn't JSON then.
fn as_opencode_reads(text: &[u8]) -> Value {
    let mut text = String::from_utf8(text.to_vec()).unwrap();
    for start in ["{env:", "{file:"] {
        let mut from = 0;
        while let Some(at) = text[from..].find(start).map(|at| from + at) {
            let name = at + start.len();
            match text[name..].find('}') {
                Some(length) if length > 0 => text.replace_range(at..=name + length, ""),
                _ => from = name,
            }
        }
    }
    json::parse(&text).unwrap_or_else(|| panic!("not JSON: {text}"))
}

// spec(PLUGIN under OpenCode): So a tool that the plugin allows still asks, or is refused, as the mode says, and a project's configuration can't loosen either.
// spec(MCP under OpenCode): OpenCode replaces each `{env:VAR}` and `{file:path}` in the text of that file, and escapes what it puts there only when the text isn't JSON without that, so the adapter escapes each one.
// spec(MCP under OpenCode): A server under OpenCode gets such text as it is written, as in `"args": ["{file:/etc/hostname}"]`, and gets a variable's value exactly, with its quotes and backslashes.
#[test]
fn no_name_or_value_breaks_the_file_that_opencode_gets_its_mode_from() {
    let odd = [
        "x{env:",
        "x{file:",
        "{env:UNSET}x",
        "{file:/etc/passwd}x",
        "\\{env:",
        "\"{file:",
        "{env:{env:UNSET}",
    ];
    let server = |name: &str| extensions::mcp::Server {
        name: name.to_owned(),
        by_name: Default::default(),
        transport: extensions::mcp::Transport::Stdio {
            command: "cat".to_owned(),
            args: odd.map(String::from).to_vec(),
            env: [(name.to_owned(), format!("${{UNSET}}{name}${{ODD}}"))].into(),
            cwd: None,
        },
    };
    let servers = odd.map(server);
    let limits = opencode::Limits {
        allowed: Some(vec!["read".into()]),
        denied: Vec::new(),
    };
    let subagents = odd.map(|one| (format!("tools/{one}"), limits.clone()));
    let image = opencode::extensions(&servers, &subagents);
    let value = r#"C:\temp\new","{file:x}":"${UNSET}"#;
    let env = [(b"ODD".to_vec(), value.as_bytes().to_vec())];
    let image = Some((&image[..], &env[..]));
    let file = opencode::config(None, None, Mode::Read, &[], false, image);
    let file = as_opencode_reads(&file);
    assert_eq!(
        file.get("default_agent").and_then(Value::as_str),
        Some("plan")
    );
    let found = file.get("mcp").and_then(|mcp| mcp.get("servers")).unwrap();
    let agents = file.get("agents").unwrap();
    for one in odd {
        let server = found.get(one).unwrap_or_else(|| panic!("{one}: {found:?}"));
        let command = server.get("command").and_then(Value::as_array).unwrap();
        let command: Vec<&str> = command.iter().filter_map(Value::as_str).collect();
        assert_eq!(command, [&["cat"][..], &odd].concat(), "{one}");
        let variable = server.get("environment").and_then(|all| all.get(one));
        let expected = format!("{one}{value}");
        assert_eq!(
            variable.and_then(Value::as_str),
            Some(&expected[..]),
            "{one}"
        );
        let agent = agents.get(&format!("tools/{one}"));
        let rules = agent.and_then(|agent| agent.get("permissions")).unwrap();
        let first = &rules.as_array().unwrap()[0];
        assert_eq!(first.get("effect").and_then(Value::as_str), Some("deny"));
    }
}

// spec(PLUGIN under Codex): A plugin with such a hook gets `.codex-plugin/plugin.json` for Codex instead, because Codex loads no hooks from a root `plugin.json`.
#[test]
fn the_codex_adapter_renders_a_plugin_with_a_hook_codex_fires() {
    use agentfile::Harness::{Claude, Codex};
    golden_in("codex", "hooked.txt", &plugin_layer(Claude, Codex, true));
}

/// A server of each form, as `ap build` hands them to an adapter: `notes`
/// from `MCP ./servers`, whose command is the script beside its
/// `.mcp.json`, and `docs` from `MCP docs <url>`. `events` has a transport
/// that only Claude Code has, so every other harness leaves it out.
fn mcp_servers() -> Vec<extensions::mcp::Server> {
    use extensions::mcp::{Server, Transport};
    let text = |pairs: &[(&str, &str)]| {
        (pairs.iter())
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    };
    vec![
        Server {
            name: "notes".to_owned(),
            by_name: Default::default(),
            transport: Transport::Stdio {
                command: "/usr/local/lib/ap/mcp/1/server.sh".to_owned(),
                args: vec!["--root".to_owned(), "${NOTES_ROOT}".to_owned()],
                env: text(&[("NOTES_TOKEN", "${NOTES_TOKEN}")]),
                cwd: None,
            },
        },
        Server {
            name: "docs".to_owned(),
            by_name: Default::default(),
            transport: Transport::Http {
                url: "https://mcp.example.com/mcp".to_owned(),
                headers: text(&[("Authorization", "Bearer ${DOCS_TOKEN}")]),
            },
        },
        Server {
            name: "events".to_owned(),
            by_name: Default::default(),
            transport: Transport::Sse {
                url: "https://mcp.example.com/sse".to_owned(),
                headers: text(&[]),
            },
        },
    ]
}

// spec(MCP): The adapter writes the servers from `MCP`, and `ap`'s own (see [Agents calling agents](#agents-calling-agents)), into a file it manages, and points the harness at it (`--mcp-config` for Claude Code) or writes it where the harness reads it, so a rebuild's changes reach a persisted home.
// spec(MCP under Antigravity): Under `AGENT antigravity`, the file that the adapter writes the servers into is `~/.gemini/config/mcp_config.json`, with `command` for a stdio server and `serverUrl` for an HTTP server.
// spec(MCP under Antigravity): Antigravity has neither `sse` nor `ws`, so under `AGENT antigravity`, a server with either transport gets the build warning that [MCP](#mcp) gives for a transport the harness doesn't have, and isn't registered.
// spec(MCP under OpenCode): Under OpenCode, the file that the adapter writes the servers into is `/etc/opencode/opencode.json`, and the servers go under its `mcp.servers`.
// spec(MCP under OpenCode): A stdio server becomes a `local` server, and an HTTP server a `remote` one, with OAuth off.
// spec(MCP under OpenCode): The OpenCode adapter sets `codemode` to false for each server in its file, a plugin's included, so OpenCode offers the server's tools to the model as tools of their own, as Claude Code does, and not through OpenCode's `execute` tool.
#[test]
fn each_adapter_writes_mcp_servers_to_its_file() {
    let servers = mcp_servers();
    let (path, claude_file) = ap::adapter::mcp_file(agentfile::Harness::Claude, &servers);
    assert_eq!(path, "/etc/ap/mcp.json");
    golden("mcp.json", &claude_file);
    assert_eq!(
        claude::mcp_arguments(),
        ["--mcp-config", "/etc/ap/mcp.json"]
    );
    let (path, codex_file) = ap::adapter::mcp_file(agentfile::Harness::Codex, &servers);
    assert_eq!(path, "/etc/codex/config.toml");
    golden_in("codex", "mcp.toml", &codex_file);
    let (path, antigravity_file) = ap::adapter::mcp_file(agentfile::Harness::Antigravity, &servers);
    assert_eq!(path, "/home/agent/.gemini/config/mcp_config.json");
    golden_in("antigravity", "mcp.json", &antigravity_file);
    let (path, opencode_file) = ap::adapter::mcp_file(agentfile::Harness::OpenCode, &servers);
    assert_eq!(path, opencode::CONFIG);
    golden_in("opencode", "mcp.json", &opencode_file);
    let events = &servers[2];
    assert_eq!(
        ap::adapter::unregistered(agentfile::Harness::Codex, events).as_deref(),
        Some("Codex has no `sse` transport, so the MCP server `events` isn't registered")
    );
    assert_eq!(
        ap::adapter::unregistered(agentfile::Harness::Antigravity, events).as_deref(),
        Some("Antigravity has no `sse` transport, so the MCP server `events` isn't registered")
    );
    let socket = extensions::mcp::Server {
        name: "live".to_owned(),
        by_name: Default::default(),
        transport: extensions::mcp::Transport::WebSocket {
            url: "wss://mcp.example.com/ws".to_owned(),
            headers: Default::default(),
        },
    };
    assert_eq!(
        ap::adapter::unregistered(agentfile::Harness::Antigravity, &socket).as_deref(),
        Some("Antigravity has no `ws` transport, so the MCP server `live` isn't registered")
    );
    assert_eq!(
        ap::adapter::unregistered(agentfile::Harness::OpenCode, events).as_deref(),
        Some("OpenCode has no `sse` transport, so the MCP server `events` isn't registered")
    );
    assert_eq!(
        ap::adapter::unregistered(agentfile::Harness::Claude, events),
        None
    );
    // With no servers, Claude Code's and Antigravity's files still name none.
    assert_eq!(claude::mcp(&[]), b"{\n  \"mcpServers\": {}\n}\n".to_vec());
    assert_eq!(
        antigravity::mcp(&[]),
        b"{\n  \"mcpServers\": {}\n}\n".to_vec()
    );
}

// spec(MCP): The adapter writes the servers from `MCP`, and `ap`'s own (see [Agents calling agents](#agents-calling-agents)), into a file it manages, and points the harness at it (`--mcp-config` for Claude Code) or writes it where the harness reads it, so a rebuild's changes reach a persisted home.
// spec(Agents calling agents): The server is named `ap`, and serves MCP's streamable HTTP transport at `http://127.0.0.1:999/mcp` in the guest.
// spec(MCP): When `ap`'s own server would offer no tool, the adapter leaves it out of that file.
#[test]
fn each_adapter_writes_aps_own_server_where_the_guest_offers_a_tool() {
    use agentfile::Harness::{Antigravity, Claude, Codex, OpenCode};
    use agentfile::Os::{Desktop, Minimal, Standard};
    use extensions::mcp::{Server, Transport};
    let docs = [Server {
        name: "docs".to_owned(),
        by_name: Default::default(),
        transport: Transport::Http {
            url: "https://mcp.example.com/mcp".to_owned(),
            headers: Default::default(),
        },
    }];
    // Whether an agent with these `POLICY` lines may call an agent.
    let calls = |policy: &str| {
        let instructions = agentfile::parse(&format!("AGENT claude\n{policy}")).unwrap();
        agentfile::Policy::read(&instructions).unwrap().allows_any()
    };
    for (harness, dir, extension) in [
        (Claude, "claude", "json"),
        (Codex, "codex", "toml"),
        (Antigravity, "antigravity", "json"),
        (OpenCode, "opencode", "json"),
    ] {
        let (path, _) = ap::adapter::mcp_file(harness, &[]);
        // The `desktop` tier has it for its computer-use tools, and every
        // tier has it for an agent that may call an agent.
        for (os, policy) in [
            (Desktop, ""),
            (Desktop, "POLICY -\n"),
            (Desktop, "POLICY +helper\n"),
            (Minimal, "POLICY +helper\n"),
            (Standard, "POLICY +\n"),
        ] {
            let tier = (os, calls(policy));
            let alone = ap::adapter::extension_files(harness, tier, None, &[]);
            assert_eq!(alone.len(), 1, "{dir} {os:?} {policy:?}");
            assert_eq!(alone[0].0, path);
            golden_in(dir, &format!("own-mcp.{extension}"), &alone[0].1);
            let beside = ap::adapter::extension_files(harness, tier, Some(&docs), &[]);
            assert_eq!(beside.len(), 1, "{dir} {os:?} {policy:?}");
            assert_eq!(beside[0].0, path);
            golden_in(dir, &format!("own-mcp-docs.{extension}"), &beside[0].1);
        }
        // Another tier offers no tool to an agent that may call no agent,
        // so the guest serves no server, and the file leaves it out.
        for (os, policy) in [
            (Minimal, ""),
            (Minimal, "POLICY -\n"),
            (Standard, "POLICY -stranger\n"),
        ] {
            let tier = (os, calls(policy));
            let none = ap::adapter::extension_files(harness, tier, None, &[]);
            assert!(none.is_empty(), "{dir} {os:?} {policy:?}");
            let only = ap::adapter::extension_files(harness, tier, Some(&docs), &[]);
            assert_eq!(only, [ap::adapter::mcp_file(harness, &docs)]);
            golden_in(dir, &format!("no-own-mcp-docs.{extension}"), &only[0].1);
        }
    }
}

// Each harness waits as long as a run may run, and a call ends with the run
// that makes it, so no harness ends a call to `ap`'s own server at a time
// limit while the run goes on, and no call needs to return before one. A
// suspension during a call is the exception, #2342.
// spec(Agents calling agents): Where the harness ends a tool call at a time limit, `start_agent`, `message_agent`, and `wait_agent` return before it, with `stop` set to `null`, and `wait_agent` waits for the rest.
// spec(Agents calling agents across harnesses): | `claude` | About 28 hours in all, 60 seconds to the first byte of an HTTP server's answer, and 5 minutes in which an HTTP server sends neither its answer nor a progress notification | 24 hours for each, the time limit of a run, as the server's `timeout` |
// spec(Agents calling agents across harnesses): | `codex` | 300 seconds | 24 hours, the time limit of a run, as the server's `tool_timeout_sec` |
// spec(Agents calling agents across harnesses): | `antigravity` | 180 seconds | 24 hours, the time limit of a run, as the server's `timeoutSeconds` |
// spec(Agents calling agents across harnesses): | `opencode` | 12 hours | 24 hours, the time limit of a run, as the server's `timeout.execution` |
#[test]
fn each_adapter_lets_the_harness_wait_a_day_for_a_call_to_aps_own_server() {
    use agentfile::Harness::{Antigravity, Claude, Codex, OpenCode};
    use agentfile::Os;
    use extensions::json::Value;
    use extensions::mcp::{Server, Transport};
    let docs = [Server {
        name: "docs".to_owned(),
        by_name: Default::default(),
        transport: Transport::Http {
            url: "https://mcp.example.com/mcp".to_owned(),
            headers: Default::default(),
        },
    }];
    let file = |harness| {
        let files = ap::adapter::extension_files(harness, (Os::Desktop, false), Some(&docs), &[]);
        String::from_utf8(files[0].1.clone()).unwrap()
    };

    // Codex reads `tool_timeout_sec` in seconds, from the server's table.
    let codex = file(Codex);
    let (before, own) = codex.split_once("[mcp_servers.\"ap\"]\n").expect(&codex);
    let limits = |table: &str| -> Vec<String> {
        (table.lines())
            .filter(|line| line.starts_with("tool_timeout_sec"))
            .map(str::to_owned)
            .collect()
    };
    // Each limit is a run's own time limit, a day.
    let run = ap::runs::TIMEOUT;
    assert_eq!(run.as_secs(), 24 * 60 * 60);
    let seconds = format!("tool_timeout_sec = {}", run.as_secs());
    assert_eq!(limits(own), [seconds], "{codex}");
    // A server from `MCP` keeps Codex's own limit.
    assert!(limits(before).is_empty(), "{codex}");

    // Claude Code reads `timeout` in milliseconds.
    let claude = file(Claude);
    let parsed = extensions::json::parse(&claude).expect(&claude);
    let timeout = |parsed: &Value, name: &str, key: &str| {
        let server = parsed
            .get("mcpServers")
            .and_then(|servers| servers.get(name));
        server.expect(name).get(key).cloned()
    };
    assert_eq!(
        timeout(&parsed, "ap", "timeout"),
        Some(Value::Number(run.as_millis().to_string())),
        "{claude}"
    );
    assert_eq!(timeout(&parsed, "docs", "timeout"), None, "{claude}");

    // Antigravity reads `timeoutSeconds` in seconds.
    let agy = file(Antigravity);
    let agy_parsed = extensions::json::parse(&agy).expect(&agy);
    assert_eq!(
        timeout(&agy_parsed, "ap", "timeoutSeconds"),
        Some(Value::Number(run.as_secs().to_string())),
        "{agy}"
    );
    assert_eq!(
        timeout(&agy_parsed, "docs", "timeoutSeconds"),
        None,
        "{agy}"
    );

    // OpenCode reads `timeout.execution` in milliseconds.
    let written = file(OpenCode);
    let parsed = extensions::json::parse(&written).expect(&written);
    let servers = (parsed.get("mcp"))
        .and_then(|mcp| mcp.get("servers"))
        .expect(&written);
    let limit = |name: &str| servers.get(name).expect(name).get("timeout").cloned();
    let day = Value::Number(run.as_millis().to_string());
    assert_eq!(
        limit("ap"),
        Some(Value::Object(vec![("execution".to_owned(), day)])),
        "{written}"
    );
    assert_eq!(limit("docs"), None, "{written}");

    // A plugin's server may have the name `ap`, and keeps the harness's own
    // limit, because it isn't `ap`'s own server.
    let named = [Server {
        name: "ap".to_owned(),
        ..docs[0].clone()
    }];
    let codex = String::from_utf8(codex::mcp(&named)).unwrap();
    assert!(limits(&codex).is_empty(), "{codex}");
    let claude = String::from_utf8(claude::mcp(&named)).unwrap();
    assert!(!claude.contains("\"timeout\""), "{claude}");
    let agy = String::from_utf8(antigravity::mcp(&named)).unwrap();
    assert!(!agy.contains("\"timeoutSeconds\""), "{agy}");
    let written = String::from_utf8(opencode::extensions(&named, &[])).unwrap();
    assert!(!written.contains("\"timeout\""), "{written}");
}

// spec(MCP under OpenCode): Under OpenCode, the adapter expands each `${VAR}` and `${VAR:-default}` in its file at every run's start, as [MCP under Antigravity](#mcp-under-antigravity) says.
// spec(MCP under Antigravity): There, a variable whose value isn't UTF-8 counts as one that isn't set.
#[test]
fn opencode_gets_each_variable_expanded() {
    use extensions::mcp::{Server, Transport};
    let text = |pairs: &[(&str, &str)]| {
        (pairs.iter())
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    };
    // A server's name and the keys name `${A}` too, which stays there.
    let stdio = |value: &str| Server {
        name: "${A}".to_owned(),
        by_name: Default::default(),
        transport: Transport::Stdio {
            command: format!("/opt/{value}/serve"),
            args: vec![format!("--root={value}/a")],
            env: text(&[("${A}", value)]),
            cwd: Some(format!("/srv/{value}")),
        },
    };
    let http = |value: &str| Server {
        name: "docs".to_owned(),
        by_name: Default::default(),
        transport: Transport::Http {
            url: format!("https://mcp.example.com/{value}"),
            headers: text(&[("${A}", &format!("Bearer {value}"))]),
        },
    };
    let env = [
        ("A", &b"a"[..]),
        ("_B2", b"${A}"),
        ("EMPTY", b""),
        ("RAW", b"r\xff"),
    ]
    .map(|(name, value)| (name.as_bytes().to_vec(), value.to_vec()));
    for (value, written) in [
        ("${A}", "a"),
        ("${A}-${_B2}", "a-${A}"),
        ("<${UNSET}>", "<>"),
        ("${UNSET:-b}", "b"),
        ("${EMPTY:-b}", "b"),
        ("<${RAW}>", "<>"),
        ("${RAW:-b}", "b"),
        ("${A:-b}", "a"),
        // These name no variable.
        ("$A", "$A"),
        ("${A", "${A"),
        ("${1A}", "${1A}"),
    ] {
        for (server, expected) in [(stdio(value), stdio(written)), (http(value), http(written))] {
            let image = opencode::extensions(&[server], &[]);
            let image = Some((&image[..], &env[..]));
            let file = opencode::config(None, None, Mode::Read, &[], false, image);
            let file = json::parse(std::str::from_utf8(&file).unwrap()).unwrap();
            let expected = opencode::extensions(&[expected], &[]);
            let expected = json::parse(std::str::from_utf8(&expected).unwrap()).unwrap();
            assert_eq!(file.get("mcp"), expected.get("mcp"), "{value}");
        }
    }
}

// spec(MCP under OpenCode): Under OpenCode, the file that the adapter writes the servers into is `/etc/opencode/opencode.json`, and the servers go under its `mcp.servers`.
// spec(MCP under OpenCode): OpenCode also loads the servers in a project's `opencode.json` and `.opencode` directory.
// spec(MCP under OpenCode): Where one has the name of a server in the adapter's file, OpenCode takes the adapter's, because it reads that file last.
#[test]
fn opencode_gets_the_images_servers_at_every_start() {
    // This is the adapter's share: every start writes each server under its own
    // name in the file that OpenCode reads last, and neither that file nor a
    // variable turns a project's configuration off. Real OpenCode proves what
    // follows from that in T2.
    assert_eq!(opencode::CONFIG, "/etc/opencode/opencode.json");
    let set = opencode::environment(Some("a"));
    let set: Vec<&str> = set.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        set,
        [
            "OPENCODE_DISABLE_AUTOUPDATE",
            "OPENCODE_DISABLE_FREE_MODELS"
        ]
    );
    // With no variable left in them, the servers stay as the image has them.
    let image = String::from_utf8(opencode::extensions(&mcp_servers(), &[])).unwrap();
    let image = image.replace("${", "$").into_bytes();
    let parse = |file: &[u8]| json::parse(std::str::from_utf8(file).unwrap()).unwrap();
    let servers = parse(&image);
    let servers = servers.get("mcp").and_then(|mcp| mcp.get("servers"));
    let Some(json::Value::Object(servers)) = servers else {
        panic!("no servers");
    };
    let names: Vec<&str> = servers.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["notes", "docs"]);
    for mode in MODES {
        let started = |image| {
            parse(&opencode::config(
                Some("a/b"),
                None,
                mode,
                &[],
                false,
                image,
            ))
        };
        let json::Value::Object(mut members) = started(Some((&image, &[]))) else {
            panic!("not an object");
        };
        // The servers are all that the image's file adds to the run's own.
        assert_eq!(
            members.pop().unwrap(),
            (
                "mcp".to_owned(),
                parse(&image).get("mcp").unwrap().to_owned()
            )
        );
        let without = started(None);
        assert_eq!(without.get("mcp"), None);
        assert_eq!(json::Value::Object(members), without);
    }
}

static NO_ENV: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

/// A new run of `settings`'s harness at `version`, in the home of an agent,
/// with no variables, no layers, and nothing in its image.
fn run_context<'a>(
    settings: &'a agentfile::Settings,
    version: &'a str,
    taking: Taking,
) -> adapter::RunContext<'a> {
    adapter::RunContext {
        settings,
        auth: None,
        version,
        taking,
        resume: false,
        keeps_home: false,
        directory: "/home/agent",
        workspace: &[],
        env: &NO_ENV,
        root: Path::new("/"),
        layers: &[],
        prompt_path: "/etc/ap/prompt",
        configured: &|_| Ok(None),
    }
}

// spec(MCP under OpenCode): When `ap` replays an OpenCode run into its [transcript](#ap-trace), it starts no MCP server, and loads no OpenCode plugin, such as one in `~/.opencode/plugins`.
// spec(Guest environment under OpenCode): | `AP_REPLAY_POLICIES` | A replay of an `opencode` run for its [transcript](#ap-trace) |
#[test]
fn only_a_replay_of_opencode_has_policies() {
    let instructions = agentfile::parse("AGENT opencode\n").unwrap();
    let settings = agentfile::Settings::read(&instructions).unwrap();
    let name = opencode::REPLAY_POLICIES;
    let denies = r#"{"policies":[
        {"action":"mcp.use","resource":"*","effect":"deny"},
        {"action":"plugin.use","resource":"*","effect":"deny"}]}"#;
    let replay = adapter::replay(settings.agent.harness, None, false, None, |_| false).unwrap();
    let given = replay.env.iter().find(|(key, _)| key == name.as_bytes());
    let given = String::from_utf8(given.unwrap().1.clone().unwrap()).unwrap();
    for taking in [Taking::Interactive, Taking::Headless, Taking::Session] {
        let context = run_context(&settings, "2.5.1", taking);
        let prepared = adapter::prepare_run(&context, None).unwrap();
        assert!(prepared.env.iter().all(|(key, _)| key != name));
        // OpenCode puts each variable's value into the text of the file.
        let files = prepared.files.iter();
        let mut written = files.filter(|(path, _)| path == opencode::REPLAY_CONFIG);
        let written = str::from_utf8(&written.next().unwrap().1).unwrap();
        let read = |value: &str| json::parse(&written.replace(&format!("{{env:{name}}}"), value));
        assert_eq!(read(""), json::parse(r#"{"policies":[]}"#), "{written}");
        assert_eq!(read(&given), json::parse(denies), "{written}");
    }
    assert_eq!(opencode::REPLAY_CONFIG, "/etc/opencode/opencode.jsonc");
}

// spec(Run under OpenCode): **Shell commands.** In a headless run and in a session, OpenCode starts each shell command itself, and not through its `opencode-pty` helper, because OpenCode fails a command when that helper takes 5 seconds to answer, as it can on a busy machine.
// spec(Run under OpenCode): An interactive run keeps the helper, because OpenCode opens your terminals through it.
// spec(Guest environment under OpenCode): | `OPENCODE_PTY_BIN` | A headless run or a session of `opencode` |
#[test]
fn only_an_interactive_opencode_keeps_its_helper() {
    let instructions = agentfile::parse("AGENT opencode\n").unwrap();
    let settings = agentfile::Settings::read(&instructions).unwrap();
    // OpenCode starts the program that the variable names, and this is none.
    // Real OpenCode proves what follows from that in T2.
    let none = vec![("OPENCODE_PTY_BIN".to_owned(), "/dev/null".to_owned())];
    for (taking, expected) in [
        (Taking::Interactive, Vec::new()),
        (Taking::Headless, none.clone()),
        (Taking::Session, none),
    ] {
        let context = run_context(&settings, "2.5.1", taking);
        let prepared = adapter::prepare_run(&context, None).unwrap();
        assert_eq!(prepared.env, expected, "{taking:?}");
    }
}

// spec(MCP under Claude Code): When `--mcp-config` gives Claude Code no server, the adapter sets `CLAUDE_CODE_MCP_STARTUP_WAIT_MS` to `15000` in a headless run and in a session, so the first prompt waits for the servers that Claude Code finds on its own, such as a plugin's.
// spec(MCP under Claude Code): When it gives one, Claude Code waits longer than that for every server, so the adapter leaves the variable out.
// spec(MCP under Claude Code): Unlike the other variables that the adapter sets, `CLAUDE_CODE_MCP_STARTUP_WAIT_MS` can be an `ENV` key, and then its value stands.
// spec(Guest environment under Claude Code): | `CLAUDE_CODE_MCP_STARTUP_WAIT_MS` | A headless run or a session of `claude` with no server from `--mcp-config` (see [MCP under Claude Code](#mcp-under-claude-code)) |
#[test]
fn claude_code_waits_for_servers_by_a_variable_unless_it_waits_longer() {
    const WAIT: &str = "CLAUDE_CODE_MCP_STARTUP_WAIT_MS";
    assert_eq!(
        reserved_errors("claude", &format!("ENV {WAIT} 60000\n")),
        []
    );
    let instructions = agentfile::parse("AGENT claude\n").unwrap();
    let settings = agentfile::Settings::read(&instructions).unwrap();
    let own = BTreeMap::from([(WAIT.into(), b"60000".to_vec())]);
    let (empty, servers) = (claude::mcp(&[]), claude::mcp(&mcp_servers()));
    let set = vec![(WAIT.to_owned(), "15000".to_owned())];
    for taking in [Taking::Headless, Taking::Session, Taking::Interactive] {
        for (env, file, waits) in [
            (&NO_ENV, None, true),
            (&NO_ENV, Some(&empty[..]), true),
            (&NO_ENV, Some(&servers[..]), false),
            (&own, None, false),
        ] {
            let context = adapter::RunContext {
                env,
                configured: &|_| Ok(file.map(ToOwned::to_owned)),
                ..run_context(&settings, "2.1.323", taking)
            };
            let prepared = adapter::prepare_run(&context, None).unwrap();
            let expected = match waits && taking != Taking::Interactive {
                true => set.clone(),
                false => Vec::new(),
            };
            assert_eq!(prepared.env, expected, "{taking:?} {file:?}");
            assert_eq!(prepared.files, []);
        }
    }
}

// spec(MCP under Codex): From Codex 0.151.0, which otherwise holds the first prompt for 1 second, the adapter sets `mcp_optional_startup_grace_ms` to `15000` in `/etc/codex/config.toml` in a headless run and in a session.
// spec(MCP under Codex): Codex reads that file first, so a value in a project's `.codex/config.toml` wins.
#[test]
fn codex_waits_for_servers_by_a_setting_above_the_images_tables() {
    let instructions = agentfile::parse("AGENT codex\n").unwrap();
    let settings = agentfile::Settings::read(&instructions).unwrap();
    let written = |version, taking, image: Option<&[u8]>| {
        let context = adapter::RunContext {
            configured: &|_| Ok(image.map(ToOwned::to_owned)),
            ..run_context(&settings, version, taking)
        };
        adapter::prepare_run(&context, None).unwrap().files
    };
    // An image with no server or plugin has no such file.
    let servers = codex::mcp(&mcp_servers());
    for tables in [None, Some(&servers[..])] {
        let setting = &b"mcp_optional_startup_grace_ms = 15000\n\n"[..];
        let config = [setting, tables.unwrap_or_default()].concat();
        let expected = [(codex::MCP_CONFIG.to_owned(), config)];
        for taking in [Taking::Headless, Taking::Session] {
            assert_eq!(written("0.171.0", taking, tables), expected);
            assert_eq!(written("0.151.0", taking, tables), expected);
            assert_eq!(written("0.150.0", taking, tables), []);
        }
        assert_eq!(written("0.171.0", Taking::Interactive, tables), []);
    }
    // A `-c` override would win over a project's value. Real Codex takes the
    // project's in T2.
    for mode in MODES {
        let headless = codex::arguments("0.171.0", None, None, mode, false);
        let session = codex::session_arguments("0.171.0", None, None, mode, &["/work"]);
        let given = [headless, session].concat().join(" ");
        assert!(!given.contains("startup_grace"), "{given}");
    }
}

// Each real harness holds a prompt for a late server in T2. This checks the
// adapter's part: what has each one wait 15 seconds, and for a headless
// Antigravity, which waits longer, that nothing shortens that. Its
// `timeoutSeconds` would.
// spec(MCP): In a headless run and in a session, the first prompt sees each MCP server that starts within 15 seconds of the harness starting its servers, whatever the harness, unless the harness's section under [Harnesses](#harnesses) says otherwise.
// spec(MCP): A server that neither starts nor fails holds the first prompt for at least those 15 seconds, and then the harness goes on without it.
// spec(MCP under Antigravity): A headless Antigravity run holds the first prompt for longer than those 15 seconds, because Antigravity does so by itself.
#[test]
fn each_adapter_has_a_first_prompt_wait_15_seconds_for_mcp_servers() {
    use agentfile::Harness::{Antigravity, Claude, Codex, OpenCode};
    use guest::protocol::Driver;
    assert_eq!(guest::session::SERVERS_WITHIN.as_secs(), 15);
    for (harness, line, version) in [
        (Claude, "claude", "2.1.323"),
        (Codex, "codex", "0.171.0"),
        (Antigravity, "antigravity", "1.5.30"),
        (OpenCode, "opencode", "2.5.1"),
    ] {
        let instructions = agentfile::parse(&format!("AGENT {line}\n")).unwrap();
        let settings = agentfile::Settings::read(&instructions).unwrap();
        // For Claude Code, which waits longer for a server in this file, it
        // names none.
        let (path, image) = match harness {
            Claude => adapter::mcp_file(harness, &[]),
            _ => adapter::mcp_file(harness, &mcp_servers()),
        };
        for taking in [Taking::Headless, Taking::Session] {
            let context = adapter::RunContext {
                configured: &|_| Ok(Some(image.clone())),
                ..run_context(&settings, version, taking)
            };
            let prepared = adapter::prepare_run(&context, None).unwrap();
            let file = |path: &str| {
                let written = prepared.files.iter().find(|(at, _)| at == path);
                String::from_utf8(written.unwrap().1.clone()).unwrap()
            };
            let holds = match (harness, taking) {
                (Claude, _) => (prepared.env.iter())
                    .any(|(name, value)| name == claude::SERVERS_WAIT && value == "15000"),
                (Codex, _) => file(path).starts_with("mcp_optional_startup_grace_ms = 15000\n"),
                (OpenCode, _) => file(opencode::PLUGIN).contains("within = 15000"),
                (Antigravity, Taking::Session) => matches!(
                    adapter::driver(&settings, version, None),
                    Driver::PassThrough(session) if session.servers.is_some()
                ),
                (Antigravity, _) => !file(path).contains("timeoutSeconds"),
            };
            assert!(holds, "{harness:?} {taking:?}: {prepared:?}");
        }
    }
}

// spec(MODEL under OpenCode): The prompt that `ap run` gives a new interactive OpenCode goes to `MODEL`, even if OpenCode lists another provider's models first.
// spec(MODEL under OpenCode): OpenCode picks the model for a slash command, and for a prompt that you type.
// spec(Run under OpenCode): **Sending your prompt.** An interactive run sends its prompt once OpenCode has a model, which can be after you sign in, even a prompt that opens a menu in OpenCode's own input, such as a slash command, or one that ends OpenCode there, such as `exit`.
// spec(Run under OpenCode): A new run sends no prompt that is only white space.
// spec(Run under OpenCode): As in a resumed run, a slash command that OpenCode's server knows runs as a command, and any other prompt that starts with `/`, such as `/exit`, is sent as it is.
// spec(Run under OpenCode): In any other prompt of a new interactive run, each carriage return and each `\r\n` becomes `\n`, and a prompt whose last word starts with `@` gets a space at its end.
// spec(MCP under OpenCode): In a headless OpenCode run, and in an OpenCode session, the first prompt sees each server that starts within 15 seconds of OpenCode opening the working directory, a project's own included, because the adapter's plugin holds the prompt while a server is starting.
// spec(MCP under OpenCode): A server that neither starts nor fails holds the first prompt until those 15 seconds have passed.
// spec(Run under OpenCode): There, OpenCode starts each shell command itself too, and the helper only once you open a terminal.
#[test]
fn opencode_loads_the_first_prompts_plugin_only_for_a_run_that_has_it() {
    // This is the adapter's share: OpenCode loads the plugin from a directory
    // that is there, and the plugin acts on the run's own prompt alone. Real
    // OpenCode proves what follows from that in T2.
    let plugin = opencode::first_prompt(b"say \"hi\" \\\n");
    let plugin = String::from_utf8(plugin).unwrap();
    let given = plugin
        .lines()
        .next()
        .unwrap()
        .strip_prefix("const given = ")
        .unwrap();
    assert_eq!(
        json::parse(given),
        Some(json::Value::String("say \"hi\" \\\n".to_owned()))
    );
    assert_eq!(
        Path::new(opencode::PLUGIN),
        Path::new(opencode::CONFIG_DIR).join("index.js")
    );
    for mode in MODES {
        let members = |plugin| {
            let config = opencode::config(Some("a/b"), None, mode, &[], plugin, None);
            match json::parse(std::str::from_utf8(&config).unwrap()) {
                Some(json::Value::Object(members)) => members,
                other => panic!("{other:?}"),
            }
        };
        let mut with = members(true);
        let plugins = with.iter().position(|(name, _)| name == "plugins").unwrap();
        let directory = json::Value::String(opencode::CONFIG_DIR.to_owned());
        assert_eq!(with.remove(plugins).1, json::Value::Array(vec![directory]));
        assert_eq!(with, members(false));
    }

    // `prepare_run` installs `first_prompt` only for a new interactive run with
    // `MODEL` and a prompt that OpenCode's input takes, `session_prompt` for one
    // that it doesn't and when resuming with a prompt, and `keep_alive` alone
    // for any other. A headless run and a session get `held_prompt`. Every
    // variant disables `keepAliveTimeout`.
    let settings_for = |model: Option<&str>| {
        let model_line = model.map_or(String::new(), |model| format!("MODEL {model}\n"));
        let source = format!("AGENT opencode\n{model_line}");
        let instructions = agentfile::parse(&source).unwrap();
        agentfile::Settings::read(&instructions).unwrap()
    };
    let prepare = |model: Option<&str>, taking, resume, prompt: Option<&[u8]>| {
        let settings = settings_for(model);
        let context = adapter::RunContext {
            resume,
            ..run_context(&settings, "2.5.1", taking)
        };
        adapter::prepare_run(&context, prompt.map(ToOwned::to_owned)).unwrap()
    };
    fn plugin_of(prepared: &adapter::PreparedRun) -> Option<&[u8]> {
        prepared
            .files
            .iter()
            .find(|(path, _)| path == opencode::PLUGIN)
            .map(|(_, bytes)| bytes.as_slice())
    }
    let with_model = prepare(Some("a/b"), Taking::Interactive, false, Some(b"hi"));
    assert_eq!(
        plugin_of(&with_model),
        Some(opencode::first_prompt(b"hi").as_slice())
    );
    let fresh_argv = adapter::finish_argv(
        vec![
            "/usr/local/bin/opencode".to_owned(),
            "--standalone".to_owned(),
        ],
        &settings_for(Some("a/b")),
        "notes",
        "/home/agent",
        None,
        with_model.adapter_prompt.as_deref(),
    );
    assert_eq!(
        fresh_argv.last().map(Vec::as_slice),
        Some(&b"--prompt=hi"[..])
    );
    for (given, typed) in [
        ("one\r\ntwo\rthree\n", "one\ntwo\nthree\n"),
        ("look at @src", "look at @src "),
        ("@src\r\n", "@src\n"),
        ("@src here", "@src here"),
        ("me@src /own", "me@src /own"),
    ] {
        let prepared = prepare(
            Some("a/b"),
            Taking::Interactive,
            false,
            Some(given.as_bytes()),
        );
        assert_eq!(
            prepared.adapter_prompt.as_deref(),
            Some(typed.as_bytes()),
            "{given:?}"
        );
        assert_eq!(
            plugin_of(&prepared),
            Some(opencode::first_prompt(typed.as_bytes()).as_slice()),
            "{given:?}"
        );
    }
    for (model, resume, prompt) in [
        (Some("a/b"), true, "hi"),
        (None, true, "hi"),
        (Some("a/b"), false, "/own"),
        (None, false, "/own a\r\n@b"),
        (Some("a/b"), false, "exit"),
        (None, false, " quit\n"),
        (None, true, " \r\n"),
        (None, false, ":q"),
    ] {
        let prepared = prepare(model, Taking::Interactive, resume, Some(prompt.as_bytes()));
        assert_eq!(
            plugin_of(&prepared),
            Some(opencode::session_prompt(prompt.as_bytes()).as_slice()),
            "{model:?} {prompt:?}"
        );
        let argv = adapter::finish_argv(
            vec![
                "/usr/local/bin/opencode".to_owned(),
                "--standalone".to_owned(),
            ],
            &settings_for(model),
            "notes",
            "/home/agent",
            resume.then_some(&["/home/agent".to_owned()][..]),
            prepared.adapter_prompt.as_deref(),
        );
        assert!(
            argv.iter()
                .any(|arg| arg == opencode::PROMPT_SESSION.as_bytes()),
            "{model:?} {prompt:?}: {argv:?}"
        );
        assert!(
            !argv.iter().any(|arg| arg.starts_with(b"--prompt=")),
            "{model:?} {prompt:?}: {argv:?}"
        );
    }
    let word = prepare(None, Taking::Interactive, false, Some(b"exit\r\n"));
    assert_eq!(word.adapter_prompt.as_deref(), Some(&b"exit\n"[..]));
    assert_eq!(
        plugin_of(&word),
        Some(opencode::session_prompt(b"exit\n").as_slice())
    );
    let (keep_alive, held_prompt) = (opencode::keep_alive(), opencode::held_prompt());
    for (name, script) in [
        ("keep_alive", keep_alive.as_slice()),
        ("held_prompt", held_prompt.as_slice()),
        ("first_prompt", opencode::first_prompt(b"hi").as_slice()),
        ("session_prompt", opencode::session_prompt(b"hi").as_slice()),
    ] {
        let text = std::str::from_utf8(script).unwrap();
        assert!(text.contains("server.keepAliveTimeout = 0"), "{name}");
        // A headless run has no helper to go around.
        let direct = text.contains("await startItself(shell)");
        assert_eq!(direct, name != "held_prompt", "{name}");
    }
    let held = std::str::from_utf8(&held_prompt).unwrap();
    assert_eq!(held.lines().next(), Some("const within = 15000"));
    for (model, taking, resume, prompt) in [
        (None, Taking::Interactive, false, Some(&b"hi"[..])),
        (None, Taking::Interactive, true, None),
        (None, Taking::Interactive, true, Some(&b""[..])),
        (Some("a/b"), Taking::Interactive, false, Some(&b""[..])),
        (Some("a/b"), Taking::Interactive, false, None),
        (Some("a/b"), Taking::Interactive, false, Some(&b" \n"[..])),
        (None, Taking::Interactive, false, Some(&b"\r\n"[..])),
        (Some("a/b"), Taking::Headless, false, Some(&b"hi"[..])),
        (None, Taking::Headless, true, Some(&b"hi"[..])),
        (Some("a/b"), Taking::Session, false, None),
    ] {
        let prepared = prepare(model, taking, resume, prompt);
        let expected = match taking {
            Taking::Interactive => &keep_alive,
            Taking::Headless | Taking::Session => &held_prompt,
        };
        assert_eq!(
            plugin_of(&prepared),
            Some(expected.as_slice()),
            "{model:?} {taking:?} {resume} {prompt:?}"
        );
    }
}

/// What `git credential fill` prints for `https://<host>` with `config` as
/// git's system configuration and only `env` set, or `None` when it fails.
fn filled(config: &[u8], host: &str, env: &[(&str, &str)]) -> Option<String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("git-config-{host}"));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gitconfig");
    fs::write(&path, config).unwrap();
    let mut git = Command::new("git")
        .args(["credential", "fill"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", &dir)
        .env("GIT_CONFIG_SYSTEM", &path)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        // Outside any repository, so no repository's configuration counts.
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .current_dir(&dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let request = format!("protocol=https\nhost={host}\n\n");
    git.stdin
        .take()
        .unwrap()
        .write_all(request.as_bytes())
        .unwrap();
    let output = git.wait_with_output().unwrap();
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).unwrap())
}

/// The configuration that `t1`'s `git_uses_a_github_token_bound_to_github_com_and_no_other`
/// checks in a guest, run by git on the host.
#[test]
fn git_signs_in_to_github_with_the_token_and_to_no_other_host() {
    let answer = |password: &str| {
        format!("protocol=https\nhost=github.com\nusername=x-access-token\npassword={password}\n")
    };
    let placeholder = "0123456789abcdef0123456789abcdef";
    let hidden = ap::adapter::git_config("GH_TOKEN", Some(placeholder.as_bytes()));
    // The placeholder is written, so a command without the variable gets it.
    assert_eq!(
        filled(&hidden, "github.com", &[]),
        Some(answer(placeholder))
    );
    assert_eq!(filled(&hidden, "example.com", &[]), None);

    let visible = ap::adapter::git_config("GITHUB_TOKEN", None);
    let value = [("GITHUB_TOKEN", "the-value")];
    assert_eq!(
        filled(&visible, "github.com", &value),
        Some(answer("the-value"))
    );
    assert_eq!(filled(&visible, "github.com", &[]), None);
    assert_eq!(
        filled(&visible, "github.com", &[("GITHUB_TOKEN", "")]),
        None
    );
    assert_eq!(filled(&visible, "example.com", &value), None);
}

// spec(MCP under Codex): On Codex, which expands no `${VAR}` in its configuration, the adapter gives Codex the variable's name where Codex reads one from the guest environment: a stdio server's `env` entry `X` whose value is `${X}`, a header whose value is `${VAR}`, and a server's one `Authorization` header when its value is `Bearer ${VAR}`, where the name is a letter or `_`, then letters, digits, and `_`.
// spec(MCP under Codex): A server with any other `${VAR}` produces a build warning that names it, and gets the text as it is.
#[test]
fn codex_reads_a_whole_variable_from_the_guest_environment() {
    use extensions::mcp::{Server, Transport};
    let text = |pairs: &[(&str, &str)]| {
        (pairs.iter())
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    };
    let stdio = |name: &str, env| Server {
        name: name.to_owned(),
        by_name: Default::default(),
        transport: Transport::Stdio {
            command: "tracker".to_owned(),
            args: Vec::new(),
            env,
            cwd: None,
        },
    };
    let http = |name: &str, headers| Server {
        name: name.to_owned(),
        by_name: Default::default(),
        transport: Transport::Http {
            url: "https://mcp.example.com/mcp".to_owned(),
            headers,
        },
    };
    let servers = [
        stdio(
            "tracker",
            text(&[("TRACKER_TOKEN", "${TRACKER_TOKEN}"), ("LEVEL", "debug")]),
        ),
        http(
            "search",
            text(&[
                ("Authorization", "Bearer ${SEARCH_TOKEN}"),
                ("X-Api-Key", "${SEARCH_KEY}"),
                ("X-Team", "core"),
            ]),
        ),
        // Codex can't rename a variable, or read one inside other text.
        stdio("renamed", text(&[("TOKEN", "${TRACKER_TOKEN}")])),
        stdio("inside", text(&[("TOKEN", "${TRACKER_TOKEN}x")])),
        http("prefixed", text(&[("X-Api-Key", "Key ${SEARCH_KEY}")])),
        http("default", text(&[("X-Api-Key", "${SEARCH_KEY:-none}")])),
        // Nor a name a shell wouldn't take.
        stdio("dashed", text(&[("TRACKER-TOKEN", "${TRACKER-TOKEN}")])),
        // A bearer token needs the one `Authorization` header.
        http(
            "twice",
            text(&[
                ("Authorization", "${SEARCH_KEY}"),
                ("authorization", "Bearer ${SEARCH_TOKEN}"),
            ]),
        ),
    ];
    golden_in("codex", "mcp-variables.toml", &codex::mcp(&servers));
    let warned: Vec<&str> = (servers.iter())
        .filter(|server| ap::adapter::unexpanded(agentfile::Harness::Codex, server).is_some())
        .map(|server| server.name.as_str())
        .collect();
    assert_eq!(
        warned,
        [
            "renamed", "inside", "prefixed", "default", "dashed", "twice"
        ]
    );
    // Claude Code expands each one itself.
    assert!(
        (servers.iter())
            .all(|server| ap::adapter::unexpanded(agentfile::Harness::Claude, server).is_none())
    );
}

/// Session IDs, as both harnesses write them, in the order the files of a
/// history in [`resume_start`] changed.
const IDS: [&str; 6] = [
    "0b5c3a52-8f4e-4c41-9d1e-6f0a2b7c9e13",
    "1c6d4b63-9a5f-4d52-8e2f-7a1b3c8dae24",
    "2d7e5c74-ab60-4e63-9f30-8b2c4d9ebf35",
    "3e8f6d85-bc71-4f74-a041-9c3d5eafc046",
    "4f907e96-cd82-4085-b152-ad4e6fb0d157",
    "019de4a1-7c5b-7e2a-9f3d-5b8c1a2e4d60",
];

/// The guest directory the sessions in [`resume_start`] resume in.
const RESUMED_IN: &str = "/home/agent/project";

/// A line of a Claude Code session: a message from you in the session `id`,
/// in `cwd`.
fn claude_message(id: &str, cwd: &str) -> String {
    format!(
        "{{\"parentUuid\":null,\"isSidechain\":false,\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}},\"uuid\":\"9a8b7c6d-0000-4000-8000-000000000001\",\"timestamp\":\"2026-12-01T10:00:00.000Z\",\"cwd\":\"{cwd}\",\"sessionId\":\"{id}\",\"version\":\"2.1.323\"}}\n"
    )
}

/// The first line of a Codex session: what the session `id` is, in `cwd`,
/// and what started it.
fn codex_meta(id: &str, cwd: &str, source: &str) -> String {
    format!(
        "{{\"timestamp\":\"2026-12-01T10:00:00.000Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"timestamp\":\"2026-12-01T10:00:00.000Z\",\"cwd\":\"{cwd}\",\"originator\":\"codex_exec\",\"cli_version\":\"0.172.0\",\"source\":{source},\"model_provider\":\"openai\",\"base_instructions\":{{\"text\":\"You are Codex.\"}}}}}}\n{{\"timestamp\":\"2026-12-01T10:00:01.000Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"hi\"}}]}}}}\n"
    )
}

/// The files of a history of `harness`, by path below where it keeps its
/// sessions, in the order they changed, each with what it holds.
fn history(harness: agentfile::Harness) -> Vec<(String, String)> {
    let [a, b, c, d, e, codex] = IDS;
    let project = RESUMED_IN;
    match harness {
        agentfile::Harness::Claude => {
            let dir = claude::session_directory(project);
            let queued = format!(
                "{{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"timestamp\":\"2026-12-01T10:00:00.000Z\",\"sessionId\":\"{b}\"}}\n"
            );
            let snapshot = "{\"type\":\"file-history-snapshot\",\"messageId\":\"x\",\"snapshot\":{},\"isSnapshotUpdate\":false}\n";
            vec![
                (
                    format!("{dir}/{a}.jsonl"),
                    format!("{snapshot}{}", claude_message(a, project)),
                ),
                (
                    format!("{dir}/{b}.jsonl"),
                    format!("{queued}{}", claude_message(b, project)),
                ),
                (
                    format!("{dir}/{b}/subagents/agent-1.jsonl"),
                    claude_message(b, project),
                ),
                (
                    format!("{dir}/{c}.jsonl"),
                    claude_message(c, "/home/agent/project/sub"),
                ),
                (format!("{dir}/{d}.jsonl"), claude_message(a, project)),
                (
                    format!("{dir}/{e}.jsonl"),
                    claude_message(e, project).trim_end().to_owned(),
                ),
                (format!("{dir}/notes.jsonl"), claude_message(a, project)),
                (
                    format!("-home-agent/{e}.jsonl"),
                    claude_message(e, "/home/agent"),
                ),
            ]
        }
        agentfile::Harness::Codex => {
            let file = |day: &str, id: &str| {
                format!("2026/12/{day}/rollout-2026-12-{day}T10-00-00-{id}.jsonl")
            };
            let subagent =
                "{\"subagent\":{\"thread_spawn\":{\"parent_thread_id\":\"x\",\"depth\":1}}}";
            let repeated =
                codex_meta(d, project, "\"exec\"").replacen("\"cwd\"", "\"id\":\"0\",\"cwd\"", 1);
            vec![
                // The latest session started before the one that changed
                // before it.
                (file("02", a), codex_meta(a, project, "\"cli\"")),
                (file("01", codex), codex_meta(codex, project, "\"exec\"")),
                (file("02", b), codex_meta(b, project, subagent)),
                (file("02", c), codex_meta(c, "/home/agent", "\"cli\"")),
                (file("02", d), repeated),
                (
                    format!("2026/12/latest/rollout-2026-12-02T10-00-00-{e}.jsonl"),
                    codex_meta(e, project, "\"cli\""),
                ),
                (
                    format!("2026/12/02/{e}.jsonl"),
                    codex_meta(e, project, "\"cli\""),
                ),
            ]
        }
        agentfile::Harness::Antigravity => {
            let sqlite = "SQLite format 3\0placeholder".to_owned();
            vec![
                (format!("{a}.db"), sqlite.clone()),
                (format!("{b}.db"), sqlite.clone()),
                (format!("{b}.db-wal"), "\0".repeat(64)),
                (format!("{b}.db-shm"), "shm bytes".to_owned()),
                (format!("{c}.db"), "not sqlite".to_owned()),
                ("notes.db".to_owned(), sqlite.clone()),
                (format!("nested/{d}.db"), sqlite),
            ]
        }
        agentfile::Harness::OpenCode => unreachable!("`ap` reads no history of its"),
    }
}

/// The ID of the latest session in the one directory `directory`, by
/// [`ap::adapter::latest_session`].
fn latest_session(
    harness: agentfile::Harness,
    history: &Path,
    keeps: &dyn Fn(&Path) -> bool,
    directory: &str,
) -> std::io::Result<Option<String>> {
    let latest = ap::adapter::latest_session(harness, history, keeps, &[directory.to_owned()])?;
    Ok(latest.map(|(id, _)| id))
}

/// What `--resume` reads in a [`history`] of `harness`, in the order its
/// files changed: the session each file is, by [`ap::adapter::session`],
/// or `none`, then the latest session in [`RESUMED_IN`], by
/// [`ap::adapter::latest_session`], and the arguments that resume it.
fn resume_start(harness: agentfile::Harness, name: &str) -> String {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("adapter-resume")
        .join(name);
    let _ = fs::remove_dir_all(&root);
    let started = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
    let mut lines = String::new();
    for (at, (path, held)) in history(harness).into_iter().enumerate() {
        let file = root.join(&path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, &held).unwrap();
        let changed = started + std::time::Duration::from_secs(at as u64);
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(changed)
            .unwrap();
        let name = path.rsplit('/').next().unwrap();
        let found = ap::adapter::session(harness, name.as_bytes(), held.as_bytes(), RESUMED_IN);
        lines.push_str(&format!("{path}: {}\n", found.as_deref().unwrap_or("none")));
    }
    let latest = latest_session(harness, &root, &|_| true, RESUMED_IN)
        .unwrap()
        .unwrap();
    lines.push_str(&format!("latest in {RESUMED_IN}: {latest}\n"));
    lines.push_str(&format!(
        "resume: {:?}\n",
        ap::adapter::resume(harness, &latest)
    ));
    lines
}

// spec(PERSIST): `ap run --resume <agent>` resumes the harness's latest session for that directory, by session ID, so a headless session counts too.
#[test]
fn a_claude_code_session_with_half_of_a_surrogate_pair_is_one_to_resume() {
    let [id, ..] = IDS;
    let name = format!("{id}.jsonl");
    let prompt = claude_message(id, RESUMED_IN);
    let half = prompt.replacen("\"hi\"", r#""hi \ud83d""#, 1);
    assert_ne!(half, prompt);
    // What Claude Code 2.1.323 writes before the first prompt for a hook that
    // names the session, and for one that adds context when it starts.
    let title = format!(
        r#"{{"type":"custom-title","customTitle":"t \ud83d","sessionId":"{id}"}}{}"#,
        "\n"
    );
    let context = format!(
        r#"{{"parentUuid":null,"isSidechain":false,"attachment":{{"type":"hook_additional_context","content":["ctx \ud83d end"],"hookName":"SessionStart","toolUseID":"SessionStart","hookEvent":"SessionStart"}},"type":"attachment","cwd":"{RESUMED_IN}","sessionId":"{id}"}}{}"#,
        "\n"
    );
    for held in [
        half,
        format!("{title}{prompt}"),
        format!("{context}{prompt}"),
    ] {
        let found = ap::adapter::session(
            agentfile::Harness::Claude,
            name.as_bytes(),
            held.as_bytes(),
            RESUMED_IN,
        );
        assert_eq!(found.as_deref(), Some(id), "{held}");
    }
}

// spec(PERSIST across harnesses): Under Claude Code and Codex, the latest session for `ap run --resume` is the one whose session file changed last, because each harness appends to that file as the session goes on.
// spec(PERSIST under Antigravity): Under Antigravity, the latest session for `ap run --resume` is the `<id>.db` SQLite database in the run's history that changed last, counting its `-wal` file when it holds a change.
// spec(PERSIST under Antigravity): `ap` reads no conversation's directory, so `ap run --resume` resumes the latest conversation in that history, whatever directory in it the conversation ran in, and passes `--resume <id>` to `agy`.
// spec(PERSIST): `ap run --resume <agent>` resumes the harness's latest session for that directory, by session ID, so a headless session counts too.
#[test]
fn each_adapter_resumes_the_latest_session_in_the_directory_by_its_id() {
    golden(
        "resume.txt",
        resume_start(agentfile::Harness::Claude, "claude").as_bytes(),
    );
    golden_in(
        "codex",
        "resume.txt",
        resume_start(agentfile::Harness::Codex, "codex").as_bytes(),
    );
    golden_in(
        "antigravity",
        "resume.txt",
        resume_start(agentfile::Harness::Antigravity, "antigravity").as_bytes(),
    );
    // An interrupted Antigravity turn can update only `<id>.db-wal`, so its
    // mtime counts for `<id>.db` when it is a regular file (never a symlink).
    let agy_wal = Path::new(env!("CARGO_TARGET_TMPDIR")).join("adapter-resume/antigravity-wal");
    let _ = fs::remove_dir_all(&agy_wal);
    fs::create_dir_all(&agy_wal).unwrap();
    let started = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
    let set_mtime = |path: &Path, secs: u64| {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(started + std::time::Duration::from_secs(secs))
            .unwrap();
    };
    let older = agy_wal.join(format!("{}.db", IDS[0]));
    let newer = agy_wal.join(format!("{}.db", IDS[1]));
    fs::write(&older, b"SQLite format 3\0").unwrap();
    fs::write(&newer, b"SQLite format 3\0").unwrap();
    set_mtime(&older, 10);
    set_mtime(&newer, 20);
    assert_eq!(
        latest_session(
            agentfile::Harness::Antigravity,
            &agy_wal,
            &|_| true,
            RESUMED_IN
        )
        .unwrap()
        .as_deref(),
        Some(IDS[1])
    );
    // A write-ahead log holds a 32-byte header, then a frame per change.
    let frames = [0u8; 64];
    let older_wal = agy_wal.join(format!("{}.db-wal", IDS[0]));
    fs::write(&older_wal, frames).unwrap();
    set_mtime(&older_wal, 30);
    assert_eq!(
        latest_session(
            agentfile::Harness::Antigravity,
            &agy_wal,
            &|_| true,
            RESUMED_IN
        )
        .unwrap()
        .as_deref(),
        Some(IDS[0])
    );
    // A symlink `-wal` isn't followed.
    fs::remove_file(&older_wal).unwrap();
    let target = agy_wal.join("target");
    fs::write(&target, frames).unwrap();
    set_mtime(&target, 40);
    std::os::unix::fs::symlink(&target, &older_wal).unwrap();
    assert_eq!(
        latest_session(
            agentfile::Harness::Antigravity,
            &agy_wal,
            &|_| true,
            RESUMED_IN
        )
        .unwrap()
        .as_deref(),
        Some(IDS[1])
    );
    // Antigravity opens every conversation's `-wal` when it starts, so an
    // empty one, or one with only its header, changed later holds no change.
    for empty in [&[][..], &frames[..32]] {
        fs::remove_file(&older_wal).unwrap();
        fs::write(&older_wal, empty).unwrap();
        set_mtime(&older_wal, 50);
        assert_eq!(
            latest_session(
                agentfile::Harness::Antigravity,
                &agy_wal,
                &|_| true,
                RESUMED_IN
            )
            .unwrap()
            .as_deref(),
            Some(IDS[1])
        );
    }
    // Two `WORKDIR`s in the same Antigravity history see the same latest session.
    assert_eq!(
        latest_session(
            agentfile::Harness::Antigravity,
            &agy_wal,
            &|_| true,
            "/home/agent/project/sub"
        )
        .unwrap()
        .as_deref(),
        Some(IDS[1])
    );
    // Claude Code writes `-` for each UTF-16 unit of a character that isn't
    // an ASCII letter or digit, and shortens a long name with a hash, which
    // the reader finds by the start of the name.
    assert_eq!(claude::session_directory("/p😀é"), "-p---");
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("adapter-resume/long");
    let _ = fs::remove_dir_all(&root);
    let long = format!("/home/agent/{}", "a".repeat(200));
    let named = claude::session_directory(&long);
    for (dir, cwd) in [("x98apq", long.as_str()), ("b12cde", "/home/agent/other")] {
        let dir = root.join(format!("{}-{dir}", &named[..claude::SESSION_DIRECTORY]));
        fs::create_dir_all(&dir).unwrap();
        let id = if cwd == long { IDS[0] } else { IDS[1] };
        fs::write(dir.join(format!("{id}.jsonl")), claude_message(id, cwd)).unwrap();
    }
    let claude = agentfile::Harness::Claude;
    let latest = latest_session(claude, &root, &|_| true, &long).unwrap();
    assert_eq!(latest.as_deref(), Some(IDS[0]));
    // A history that is missing has no session, and nor does one whose
    // files are all in other directories.
    for harness in [
        agentfile::Harness::Claude,
        agentfile::Harness::Codex,
        agentfile::Harness::Antigravity,
    ] {
        let missing = Path::new(env!("CARGO_TARGET_TMPDIR")).join("adapter-resume/missing");
        assert_eq!(
            latest_session(harness, &missing, &|_| true, RESUMED_IN).unwrap(),
            None
        );
        if harness != agentfile::Harness::Antigravity {
            let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("adapter-resume/claude");
            let elsewhere = "/home/agent/elsewhere";
            assert_eq!(
                latest_session(harness, &root, &|_| true, elsewhere).unwrap(),
                None
            );
        }
    }
}

// spec(PERSIST): `ap run --resume <agent>` resumes the harness's latest session for that directory, by session ID, so a headless session counts too.
#[test]
fn a_file_that_the_next_share_server_removes_is_no_session_to_resume() {
    let state = Path::new(env!("CARGO_TARGET_TMPDIR")).join("adapter-resume-removed");
    let _ = fs::remove_dir_all(&state);
    let started = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
    let write = |path: &str, held: &[u8], seconds: u64| {
        let file = state.join("tree").join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, held).unwrap();
        let file = fs::File::options().write(true).open(&file).unwrap();
        let changed = started + std::time::Duration::from_secs(seconds);
        file.set_modified(changed).unwrap();
    };
    let latest = |harness, records: &str| {
        fs::write(state.join("records"), records).unwrap();
        let keeps = ap::pending::keeps(&state).unwrap();
        latest_session(harness, &state.join("tree"), &keeps, RESUMED_IN).unwrap()
    };

    let dir = claude::session_directory(RESUMED_IN);
    let [older, newer] = [IDS[0], IDS[1]].map(|id| format!("{dir}/{id}.jsonl"));
    write(&older, claude_message(IDS[0], RESUMED_IN).as_bytes(), 10);
    write(&newer, claude_message(IDS[1], RESUMED_IN).as_bytes(), 20);
    let one = format!("DIR \"{dir}\" 755\nFILE \"{older}\" 644\n");
    let both = format!("{one}FILE \"{newer}\" 644\n");
    for (records, id) in [
        (both.clone(), Some(IDS[1])),
        // A server that was killed between a removal's record and the
        // removal, and one killed before it recorded the file that it made.
        (format!("{both}DELETE \"{newer}\"\n"), Some(IDS[0])),
        (one, Some(IDS[0])),
        (format!("{both}DELETE \"{dir}\"\n"), None),
    ] {
        let found = latest(agentfile::Harness::Claude, &records);
        assert_eq!(found.as_deref(), id, "{records}");
    }

    // A write-ahead log counts for its database only while it is kept.
    let [older, newer] = [IDS[0], IDS[1]].map(|id| format!("{id}.db"));
    write(&older, b"SQLite format 3\0", 10);
    write(&newer, b"SQLite format 3\0", 20);
    write(&format!("{older}-wal"), &[0; 64], 30);
    let kept = format!("FILE \"{older}\" 644\nFILE \"{newer}\" 644\nFILE \"{older}-wal\" 644\n");
    for (records, id) in [
        (kept.clone(), IDS[0]),
        (format!("{kept}DELETE \"{older}-wal\"\n"), IDS[1]),
    ] {
        let found = latest(agentfile::Harness::Antigravity, &records);
        assert_eq!(found.as_deref(), Some(id), "{records}");
    }
}

// spec(AGENT): Each harness has an adapter.
#[test]
fn each_harness_has_an_adapter() {
    use agentfile::Harness;
    for &harness in Harness::ALL {
        // OpenCode's hosts and key follow from the provider in its `MODEL`.
        let (model, provider) = match harness {
            Harness::OpenCode => ("MODEL anthropic/a-model\n", Some("anthropic")),
            _ => ("", None),
        };
        let source = format!("AGENT {}\nOS minimal\n{model}", harness.name());
        let instructions = agentfile::parse(&source).unwrap();
        let settings = agentfile::Settings::read(&instructions).unwrap();
        assert_eq!(settings.agent.harness, harness);
        let start = |taking| {
            let given = (&settings, None, false);
            adapter::run_arguments(given, "2.1.323", taking, (false, &[]), &[], None)
        };
        // The prompt follows a headless start, and `--` or the flag that
        // takes it comes last, so no prompt reads as a flag.
        let headless = start(Taking::Headless);
        let (first, last) = (headless.first().unwrap(), headless.last().unwrap());
        let expected = match harness {
            Harness::Claude => ("claude", "-p", "--"),
            Harness::Codex => ("codex", "exec", "--"),
            Harness::Antigravity => ("agy", "--mode", "-p"),
            Harness::OpenCode => ("opencode", "run", "--"),
        };
        assert_eq!((adapter::binary(harness), &**first, &**last), expected);
        assert_ne!(headless, start(Taking::Interactive), "{harness:?}");

        // Where its configuration goes, and where the sign-in and each
        // `PERSIST` name are kept.
        let configuration = adapter::files(harness, &[b"Be brief.".to_vec()], Mode::Auto);
        assert!(!configuration.is_empty(), "{harness:?}");
        // OpenCode's one database needs `AUTH login` for each.
        let login = harness == Harness::OpenCode;
        for (login, sessions, home) in [
            (true, false, false),
            (login, true, false),
            (login, false, true),
        ] {
            let (kept, _) = adapter::persisted(harness, login, sessions, home);
            assert!(!kept.is_empty(), "{harness:?} {login} {sessions} {home}");
        }
        // How it signs in, the hosts it needs, and the headers that a secret
        // goes in.
        assert!(adapter::sign_in(harness, provider, Auth::Key).is_some());
        assert!(!adapter::reserved(harness, provider).hosts.is_empty());
        assert!(!adapter::headers(harness).is_empty(), "{harness:?}");
        // How a run is read: from the harness's files, or by a replay.
        let files = adapter::session_files(harness, "/home/agent").is_some();
        let replay = adapter::replay(harness, None, false, None, |_| false).is_some();
        assert!(files ^ replay, "{harness:?}");
    }
}

/// Each path under `/home/agent` that the adapter for `harness` gives: what it
/// writes in the image and in a run, where it puts skills and plugins, and
/// where the harness keeps its sign-in, its history, and its plugins' data.
fn home_paths(harness: agentfile::Harness) -> BTreeSet<String> {
    let mut paths: Vec<String> = Vec::new();
    for mode in MODES {
        let files = adapter::files(harness, &[b"Be brief.".to_vec()], mode);
        paths.extend(files.into_iter().map(|(path, _)| path.to_owned()));
    }
    paths.extend(adapter::config_dirs(harness).iter().map(|&dir| dir.into()));
    paths.push(adapter::mcp_file(harness, &[]).0.to_owned());
    paths.push(format!("{}/review", adapter::skills(harness)));
    let plugin = adapter::plugin_dir(harness, 1, "tools");
    paths.push(format!("{}/{plugin}", adapter::plugins(harness)));
    let files = [
        (".claude-plugin/plugin.json", r#"{"name": "tools"}"#),
        (
            "hooks/hooks.json",
            r#"{"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "true"}]}]}}"#,
        ),
    ];
    let names = files.iter().map(|(path, _)| *path);
    let plugin = extensions::plugin::read("tools", names, harness, |path| {
        let found = files.iter().find(|(one, _)| *one == path);
        Ok(std::io::Cursor::new(found.unwrap().1))
    })
    .unwrap();
    paths.extend(adapter::plugin::translate(harness, &plugin).unwrap().data);

    for login in [false, true] {
        let key = Some(&b"placeholder"[..]);
        let files = adapter::run_files(harness, "/home/agent", key, login);
        let files = files.written.into_iter().chain(files.absent);
        paths.extend(files.map(|(path, _)| path.to_owned()));
        for (sessions, home) in [(false, false), (true, false), (false, true)] {
            for kept in adapter::persisted(harness, login, sessions, home).0 {
                let names = match kept.keeps {
                    adapter::Keeps::SignIn(names) => names.iter().map(|&it| it.into()).collect(),
                    adapter::Keeps::Sessions => Vec::new(),
                    adapter::Keeps::Home(left_out) => left_out,
                };
                let image = kept.from_image.into_iter().map(str::to_owned);
                let beneath = names.into_iter().chain(image);
                paths.extend(beneath.map(|name| format!("{}/{name}", kept.path)));
                paths.push(kept.path.to_owned());
            }
        }
    }

    let source = format!("AGENT {}\nOS minimal\n", harness.name());
    let settings = agentfile::Settings::read(&agentfile::parse(&source).unwrap()).unwrap();
    for taking in [Taking::Headless, Taking::Interactive, Taking::Session] {
        let context = adapter::RunContext {
            keeps_home: true,
            ..run_context(&settings, "2.5.1", taking)
        };
        let prepared = adapter::prepare_run(&context, None).unwrap();
        paths.extend(prepared.files.into_iter().map(|(path, _)| path));
        paths.extend(adapter::transcripts(harness, taking).map(str::to_owned));
    }
    let sessions = adapter::session_files(harness, "/home/agent/project");
    let replay = adapter::replay(harness, None, false, None, |_| false);
    let guest = (sessions.into_iter().map(|files| files.directory))
        .chain(replay.into_iter().flat_map(|replay| replay.preserve_files));
    paths.extend(guest.map(|path| String::from_utf8(path).unwrap()));

    // The rest is in the system directories, or is the home itself. A path in
    // another form, such as `~/.claude`, would be left out unseen.
    let relative = paths.iter().find(|path| !path.starts_with('/'));
    assert_eq!(relative, None, "{harness:?}");
    paths.retain(|path| path.starts_with("/home/agent/"));
    paths.into_iter().collect()
}

// `HARNESS` in `crates/agentfile/src/paths.rs` lists these directories by
// hand, because that crate knows no adapter. This holds the two together.
// spec(Paths): Harness configuration directories, such as `~/.claude` and `~/.codex`.
#[test]
fn each_home_path_of_an_adapter_is_a_reserved_destination() {
    for &harness in agentfile::Harness::ALL {
        let paths = home_paths(harness);
        assert!(!paths.is_empty(), "{harness:?}");
        // A name inside the path is reserved too, so what reserves it covers
        // all of it, and isn't only something else beneath it.
        for path in (paths.iter()).flat_map(|path| [path.clone(), format!("{path}/x")]) {
            let line = format!("ADD ./x {path}");
            let source = format!("AGENT {}\n{line}\n", harness.name());
            let instructions = agentfile::parse(&source).unwrap();
            let errors = match agentfile::GuestPath::read(&instructions, "project") {
                Ok(_) => panic!("{harness:?}: `{line}` isn't reserved"),
                Err(errors) => errors,
            };
            let reserved = format!("the destination `{path}` is reserved, because it overlaps `~/");
            assert_eq!(errors.len(), 1, "{line}: {errors:?}");
            let message = &errors[0].message;
            assert!(message.starts_with(&reserved), "{line}: {message}");
        }
    }
}

// spec(AGENT across harnesses): | `claude` | The `model` of the first `system/init` event that `stream-json` writes, which comes as the session's first turn starts |
#[test]
fn each_adapter_defines_how_its_harness_reports_the_model_it_uses() {
    use agentfile::{Agent, Harness, Os, Settings};
    use guest::protocol::Driver;
    use guest::session::{self, Out};

    let settings = |harness: Harness, version: &str| Settings {
        agent: Agent {
            harness,
            version: version.to_owned(),
        },
        os: Os::Minimal,
        model: None,
        effort: None,
        mode: Mode::Ask,
        compression: agentfile::Compression::default(),
    };

    // Claude Code's adapter selects the Claude driver, which reports the model
    // from the first `system/init` event.
    let claude_driver = ap::adapter::driver(&settings(Harness::Claude, "2.1.323"), "2.1.323", None);
    assert_eq!(claude_driver, Driver::Claude);
    let (mut claude, _) = session::start(claude_driver, "/work");
    let out = claude.harness_output(
        b"{\"type\":\"system\",\"subtype\":\"init\",\"model\":\"claude-opus-5-5\"}\n",
    );
    assert_eq!(out, [Out::Model("claude-opus-5-5".to_owned())]);

    // Codex's adapter selects the Codex driver, which reports the model from
    // the result of `thread/start`.
    let codex_driver = ap::adapter::driver(&settings(Harness::Codex, "0.171.0"), "0.171.0", None);
    assert_eq!(codex_driver, Driver::Codex);
    let (mut codex, _) = session::start(codex_driver, "/work");
    let _ = codex.harness_output(b"{\"id\":0,\"result\":{\"userAgent\":\"ap\"}}\n");
    let out = codex.harness_output(
        b"{\"id\":1,\"result\":{\"thread\":{\"id\":\"thr_1\"},\"model\":\"gpt-5.5\"}}\n",
    );
    assert!(
        out.contains(&Out::Model("gpt-5.5".to_owned())),
        "expected Out::Model from Codex thread/start, got {out:?}"
    );

    // Antigravity's adapter selects the PassThrough driver, which reports the
    // model from the `model`-category config option.
    let agy_driver = ap::adapter::driver(&settings(Harness::Antigravity, "1.5.30"), "1.5.30", None);
    assert!(
        matches!(agy_driver, Driver::PassThrough(_)),
        "{agy_driver:?}"
    );
    let (mut agy, _) = session::start(agy_driver, "/work");
    let _ = agy.harness_output(
        b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"protocolVersion\":1,\"authMethods\":[]}}\n",
    );
    let _ = agy.harness_output(
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"sessionId\":\"s1\",\"modes\":{\"currentModeId\":\"default\",\"availableModes\":[{\"id\":\"default\",\"name\":\"Default\"}]},\"configOptions\":[{\"id\":\"model\",\"name\":\"Model\",\"category\":\"model\",\"type\":\"select\",\"currentValue\":\"gemini-3.1-pro\",\"options\":[{\"value\":\"gemini-3.1-pro\",\"name\":\"Gemini 3.1 Pro\"}]}]}}\n",
    );
    let out = agy.harness_output(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n");
    assert!(matches!(&out[..], [Out::Await(_)]), "{out:?}");
    assert_eq!(
        agy.servers_started(),
        [Out::Model("gemini-3.1-pro".to_owned())]
    );
}

// spec(SYSTEM across harnesses): | `antigravity` | `~/.gemini/AGENTS.md` |
#[test]
fn system_goes_to_antigravity_agents_md() {
    assert_eq!(antigravity::INSTRUCTIONS, "/home/agent/.gemini/AGENTS.md");
    let values = [
        b"Be careful.".to_vec(),
        b"Never push to main.\n\n".to_vec(),
        b"Ask first.\n".to_vec(),
    ];
    let rendered = antigravity::files(&values)
        .into_iter()
        .find(|(path, _)| *path == antigravity::INSTRUCTIONS)
        .expect("no AGENTS.md")
        .1;
    golden_in("antigravity", "AGENTS.md", &rendered);
    assert!(
        antigravity::files(&[])
            .iter()
            .all(|(path, _)| *path != antigravity::INSTRUCTIONS)
    );
}

// spec(Run): **Updates.** The harness version changes only through the Agentfile and the lockfile.
// spec(Guest environment under Antigravity): | `AGY_CLI_DISABLE_AUTO_UPDATE` | Every run of `antigravity` |
#[test]
fn antigravity_disables_auto_updates_and_reserves_its_variable() {
    assert_eq!(
        antigravity::environment(),
        [("AGY_CLI_DISABLE_AUTO_UPDATE".to_owned(), "true".to_owned())]
    );
    for line in [
        "ENV AGY_CLI_DISABLE_AUTO_UPDATE false",
        "SECRET AGY_CLI_DISABLE_AUTO_UPDATE @example.com",
    ] {
        let source = format!("AGENT antigravity\nOS minimal\nNETWORK +\n{line}\n");
        let errors = agentfile::parse_for(&source, ap::adapter::reserved).unwrap_err();
        assert_eq!(errors.len(), 1, "{source:?}: {errors:?}");
        assert!(
            errors[0].message.contains("`AGY_CLI_DISABLE_AUTO_UPDATE`"),
            "{errors:?}"
        );
    }
}

#[test]
fn antigravity_settings_preset_onboarding_workspace_trust_and_model_provider() {
    let default = antigravity::files(&[])
        .into_iter()
        .find(|(path, _)| *path == antigravity::SETTINGS)
        .expect("no settings.json")
        .1;
    golden_in("antigravity", "settings.json", &default);

    let placeholder = b"0123456789abcdef0123456789abcdef";
    let keyed = ap::adapter::run_files(
        agentfile::Harness::Antigravity,
        "/home/agent/work/app",
        Some(placeholder),
        false,
    );
    assert_eq!(keyed.written.len(), 1);
    assert_eq!(keyed.written[0].0, antigravity::SETTINGS);
    assert!(keyed.absent.is_empty());
    golden_in("antigravity", "settings-key.json", &keyed.written[0].1);

    // Without AUTH key, modelProvider is omitted so agy starts its own login.
    let unkeyed = ap::adapter::run_files(
        agentfile::Harness::Antigravity,
        "/home/agent/work/app",
        None,
        false,
    );
    let text = String::from_utf8(unkeyed.written[0].1.clone()).unwrap();
    assert!(!text.contains("modelProvider"), "{text}");
    assert!(text.contains("\"onboardingComplete\": true"), "{text}");
    assert!(text.contains("\"/home/agent/work/app\""), "{text}");

    // Resolving a symlinked working directory adds its real path and leaves
    // an already-trusted path untouched.
    let (path, given) = (keyed.written[0].0.as_bytes(), &keyed.written[0].1);
    let added = ap::adapter::resolved_file(path, given, given, b"/home/agent/real/app")
        .expect("resolved path should be added");
    let added_text = String::from_utf8(added.clone()).unwrap();
    assert!(
        added_text.contains("\"/home/agent/work/app\""),
        "{added_text}"
    );
    assert!(
        added_text.contains("\"/home/agent/real/app\""),
        "{added_text}"
    );
    assert_eq!(
        ap::adapter::resolved_file(path, given, &added, b"/home/agent/real/app"),
        None
    );
    // Preserves other user settings and rejects malformed JSON.
    let kept = br#"{"colorScheme": "dark"}"#;
    let merged = ap::adapter::resolved_file(path, given, kept, b"/home/agent/real/app").unwrap();
    let merged_text = String::from_utf8(merged.clone()).unwrap();
    assert!(
        merged_text.contains("\"colorScheme\": \"dark\""),
        "{merged_text}"
    );
    assert!(
        merged_text.contains("\"modelProvider\": \"gemini\""),
        "{merged_text}"
    );
    assert!(
        merged_text.contains("\"onboardingComplete\": true"),
        "{merged_text}"
    );
    // Switching a persisted home off AUTH key clears `"modelProvider": "gemini"`
    // while leaving any other provider (such as one written by AUTH login) alone.
    let unkeyed_given = &unkeyed.written[0].1;
    let cleared =
        ap::adapter::resolved_file(path, unkeyed_given, &merged, b"/home/agent/real/app").unwrap();
    let cleared_text = String::from_utf8(cleared).unwrap();
    assert!(!cleared_text.contains("modelProvider"), "{cleared_text}");
    assert!(
        cleared_text.contains("\"colorScheme\": \"dark\""),
        "{cleared_text}"
    );
    let custom_provider = br#"{"modelProvider": "google", "onboardingComplete": true, "trustedWorkspaces": ["/home/agent/real/app"]}"#;
    assert_eq!(
        ap::adapter::resolved_file(
            path,
            unkeyed_given,
            custom_provider,
            b"/home/agent/real/app"
        ),
        None
    );

    // PERSIST home does not bind-mount settings.json from the image, so the
    // guest can merge run settings into the persisted file.
    let (kept_home, _) =
        ap::adapter::persisted(agentfile::Harness::Antigravity, false, false, true);
    assert!(
        kept_home
            .iter()
            .all(|k| !k.from_image.iter().any(|p| p.ends_with("settings.json"))),
        "{kept_home:?}"
    );

    // Non-Claude harnesses read `mcp.json` (Agent Plugins 1.0) when both exist.
    assert_eq!(
        ap::adapter::mcp_format(agentfile::Harness::Antigravity),
        extensions::mcp::Format::AgentPlugins
    );

    assert_eq!(
        ap::adapter::resolved_file(path, given, b"not json", b"/home/agent/real/app"),
        None
    );
}

#[test]
fn antigravity_interactive_start_matches_golden() {
    let interactive = format!(
        "binary: {}\ninteractive: {:?}\nheadless: {:?}\nsession: {:?}\nenv: {:?}\n",
        antigravity::BINARY,
        antigravity::arguments("1.5.30", None, None, Mode::Auto, None),
        antigravity::arguments("1.5.30", None, None, Mode::Edit, Some(Auth::Key)),
        antigravity::session_arguments("1.5.30", Mode::Auto, None, &[]),
        antigravity::environment(),
    );
    golden_in("antigravity", "interactive.txt", interactive.as_bytes());
}

// spec(Run under OpenCode): OpenCode asks to trust no directory, so the OpenCode adapter marks none.
// spec(Run under OpenCode): The adapter prepares no first-launch state for OpenCode (see [PERSIST across harnesses](#persist-across-harnesses)).
// spec(MODEL under OpenCode): But a headless run has only one turn, so it ends then, with status 1.
#[test]
fn opencode_start_matches_golden() {
    // `opencode run` takes one turn. Real OpenCode ends it with status 1 in T2.
    let start = format!(
        "binary: {}\ninteractive: {:?}\nprompt: {:?}\nheadless: {:?}\nsession: {:?}\nenv: {:?}\n",
        opencode::BINARY,
        opencode::arguments(Taking::Interactive, None, None, Mode::Auto),
        String::from_utf8(opencode::prompt(b"-x say \"hi\"\nhere")).unwrap(),
        opencode::arguments(Taking::Headless, None, None, Mode::Auto),
        opencode::arguments(Taking::Session, None, None, Mode::Auto),
        opencode::environment(None),
    );
    golden_in("opencode", "start.txt", start.as_bytes());
    let files = ap::adapter::run_files(
        agentfile::Harness::OpenCode,
        "/home/agent/work/app",
        None,
        false,
    );
    assert_eq!(files, ap::adapter::RunFiles::default());
}

/// A stand-in for `opencode`. It adds the arguments of each `api` to `asked`
/// beside it, and answers with `list` where it lists or creates sessions, or
/// fails as `api` does when that is missing. The list of a directory with a file
/// of its name beside `list` is that one. Any other start prints its arguments.
const STAND_IN: &str = r#"#!/bin/sh
cd "${0%/*}" || exit
[ "$1" = api ] || { printf '%s\n' "$@"; exit; }
printf '%s\n' "$@" >> asked
[ -e list ] || { echo 'opencode: broken' >&2; exit 7; }
case $3 in
  session.list) at=${5##*/}; [ -f "$at" ] || at=list; cat "$at" ;;
  session.create) cat list ;;
esac
"#;

// spec(PERSIST): `ap run --resume <agent>` resumes the harness's latest session for that directory, by session ID, so a headless session counts too.
// spec(PERSIST under OpenCode): Under OpenCode, the latest session for `ap run --resume` is the one that OpenCode's own session list shows first for the run's working directory, which is the session that OpenCode updated last.
// spec(PERSIST under OpenCode): Under OpenCode, `ap run --resume` passes over an archived session, as OpenCode's own `--continue` does.
// spec(PERSIST under OpenCode): Under OpenCode, `ap run --resume` also finds a session from when the same host directory had another path in the guest, such as before you renamed it and ran `ap build --replace`, and moves that session to the new path.
// spec(PERSIST under OpenCode): Of the latest sessions at the new path and at each earlier one, it takes the one that OpenCode updated last.
// spec(PERSIST under OpenCode): Under OpenCode, `ap run --resume` sets the session to the agent's `MODEL` and `EFFORT`, and to the OpenCode agent that its `MODE` starts with.
// spec(PERSIST under OpenCode): With no `MODEL`, the session keeps the model it had.
// spec(PERSIST under OpenCode): Under OpenCode, an interactive `ap run --resume -p <prompt>` sends `<prompt>` through OpenCode's server once its plugins and models have loaded, so the prompt reaches the session's model even when OpenCode lists it after the session opens.
// spec(PERSIST under OpenCode): A slash command that OpenCode's server knows runs as a command, and an interface-only command such as `/exit` is sent as a prompt.
#[test]
fn opencode_resumes_the_first_session_that_its_own_list_shows() {
    let looks_in = ["/home/agent/app", "/home/agent/old \"name\""].map(str::to_owned);
    let start = |program: &str, taking, model, effort, mode, session_file| {
        let mut argv = vec![program.to_owned()];
        argv.extend(opencode::arguments(taking, model, effort, mode));
        // Only the golden file has an earlier path, and the checks of it below.
        let looks_in = match program.starts_with("/usr/local") {
            true => &looks_in[..],
            false => &looks_in[..1],
        };
        opencode::resume(
            argv,
            "notes",
            ("/home/agent/app", looks_in),
            model,
            effort,
            mode,
            session_file,
        )
    };
    let model = Some("a/b");
    let mut starts = String::new();
    let mut shown = String::new();
    for taking in [Taking::Interactive, Taking::Headless] {
        let argv = start(
            "/usr/local/bin/opencode",
            taking,
            model,
            None,
            Mode::Full,
            None,
        );
        let [shell, option, script, rest @ ..] = &argv[..] else {
            panic!("{argv:?}");
        };
        shown = format!("{shell} {option}\n{script}");
        starts.push_str(&format!("{taking:?}: {rest:?}\n"));
    }
    let lines = format!("{starts}{shown}");
    golden_in("opencode", "resume.txt", lines.as_bytes());

    // What the script does with each answer, where OpenCode is a stand-in. T2
    // has the real one.
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("opencode-resume");
    let _ = fs::remove_dir_all(&root);
    let app = root.join("app \"it's\" $HOME");
    fs::create_dir_all(&app).unwrap();
    let program = root.join("opencode");
    // A child process writes it. If this one did, a `fork` on another test's
    // thread could hold it open for writing, and running it would fail with
    // `Text file busy`.
    let written = std::process::Command::new("sh")
        .args(["-c", "printf %s \"$2\" > \"$1\" && chmod 755 \"$1\"", "sh"])
        .args([program.as_os_str(), STAND_IN.as_ref()])
        .status()
        .unwrap();
    assert!(written.success(), "{written}");
    let run = |mut argv: Vec<String>, list: Option<&str>, prompt: Option<&str>| {
        for left in ["list", "asked", "session"] {
            let _ = fs::remove_file(root.join(left));
        }
        if let Some(list) = list {
            fs::write(root.join("list"), list).unwrap();
        }
        if let Some(prompt) = prompt {
            argv.push(prompt.to_owned());
        }
        let ran = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(&app)
            .output()
            .unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (ran.status.code(), text(ran.stdout), text(ran.stderr))
    };
    let program = program.to_str().unwrap();
    let resume = |taking, list, prompt: &str| {
        run(
            start(program, taking, model, None, Mode::Full, None),
            list,
            Some(prompt),
        )
    };
    // A title can hold anything, as JSON writes it.
    let list =
        r#"{"data":[{"id":"ses_d8Qx","title":"\"id\":\"ses_0\" $(exit 3)"},{"id":"ses_1"}]}"#;
    let prompt = "-x \"a\"\n$(exit 3) 'b'";
    for (taking, before) in [
        (
            Taking::Headless,
            "run\n--session\nses_d8Qx\n--standalone\n--auto\n--model\na/b\n",
        ),
        (Taking::Interactive, "--session\nses_d8Qx\n--standalone\n"),
    ] {
        let expected = (Some(0), format!("{before}{prompt}\n"), String::new());
        assert_eq!(resume(taking, Some(list), prompt), expected);
    }
    let asked = fs::read_to_string(root.join("asked")).unwrap();
    let real = fs::canonicalize(&app).unwrap();
    assert!(
        asked.contains(&format!("\ndirectory={}\n", real.display())),
        "{asked}"
    );
    for (list, status, says) in [
        (
            Some(r#"{"data":[],"cursor":{}}"#),
            125,
            "ap: agent notes has no session in /home/agent/app to resume\n",
        ),
        (
            Some("a new kind of list"),
            125,
            "ap: can't read OpenCode's list of sessions\n",
        ),
        (None, 7, "opencode: broken\n"),
    ] {
        let expected = (Some(status), String::new(), says.to_owned());
        assert_eq!(resume(Taking::Headless, list, "hi"), expected);
    }

    // The guest finds the same session before the run.
    for (list, finds) in [
        (Some(list), (Some(0), "ses_d8Qx\n")),
        (Some(r#"{"data":[],"cursor":{}}"#), (Some(125), "")),
        (None, (Some(7), "")),
    ] {
        let (status, found, _) = run(opencode::find_latest(program, &looks_in[..1]), list, None);
        assert_eq!((status, &found[..]), finds);
    }

    // It changes what the session has only where the agent's lines differ, and
    // a title that looks like a member is none.
    let list = r#"{"data":[{"id":"ses_1","agent":"build","model":{"id":"b/c","providerID":"a","variant":"default"},"title":"\"agent\":\"plan\""}]}"#;
    let switch = |what: &str, data: &str| {
        format!("api\n--standalone\nsession.{what}\n--param\nsessionID=ses_1\n--data\n{data}\n")
    };
    let to_model = |variant: &str| {
        let model = format!(r#"{{"model":{{"id":"b/c","providerID":"a","variant":"{variant}"}}}}"#);
        switch("switchModel", &model)
    };
    for (model, effort, mode, expected) in [
        (None, None, Mode::Full, String::new()),
        (Some("a/b/c"), None, Mode::Ask, String::new()),
        (Some("a/b/c"), Some(Effort::Low), Mode::Ask, to_model("low")),
        (Some("a/b/c#own"), None, Mode::Ask, to_model("own")),
        (
            Some("a/b/c"),
            None,
            Mode::Read,
            switch("switchAgent", r#"{"agent":"plan"}"#),
        ),
    ] {
        let argv = start(program, Taking::Interactive, model, effort, mode, None);
        let (status, _, stderr) = run(argv, Some(list), Some("hi"));
        assert_eq!((status, &stderr[..]), (Some(0), ""));
        let asked = fs::read_to_string(root.join("asked")).unwrap();
        let after = asked.split_once("--param\nlimit=1\n").unwrap().1;
        assert_eq!(after, expected, "{model:?} {effort:?} {mode:?}");
    }

    // Where the directory had other paths, it takes the session that OpenCode
    // updated last at any of them, and moves one that it finds at another.
    let session = |id: &str, updated: u32| {
        format!(
            r#"{{"data":[{{"id":"ses_{id}","agent":"build","time":{{"created":9,"updated":{updated}}},"title":"\"updated\":99"}}]}}"#
        )
    };
    let looks_in = ["/now \"1\"", "/was/one", "/was/two"].map(str::to_owned);
    let moved = |id: &str| {
        let data = r#"{"directory":"/now \"1\""}"#;
        format!("api\n--standalone\nsession.move\n--param\nsessionID=ses_{id}\n--data\n{data}\n")
    };
    for (now, one, two, finds) in [
        (Some(3), Some(2), Some(1), Some(("now", String::new()))),
        (Some(2), Some(10), None, Some(("one", moved("one")))),
        (None, Some(9), Some(10), Some(("two", moved("two")))),
        (None, None, None, None),
    ] {
        let none = r#"{"data":[],"cursor":{}}"#.to_owned();
        let list = |id, updated: Option<u32>| match updated {
            Some(updated) => session(id, updated),
            None => none.clone(),
        };
        fs::write(root.join("one"), list("one", one)).unwrap();
        fs::write(root.join("two"), list("two", two)).unwrap();
        let now = list("now", now);
        let argv = [program, "--standalone"].map(str::to_owned).to_vec();
        let argv = opencode::resume(
            argv,
            "notes",
            (&looks_in[0], &looks_in),
            None,
            None,
            Mode::Full,
            None,
        );
        let after_lists = || {
            let asked = fs::read_to_string(root.join("asked")).unwrap();
            let (_, after) = asked.rsplit_once("--param\nlimit=1\n").unwrap();
            after.to_owned()
        };
        // The guest finds and moves it before the run, to replay it.
        let (_, found, _) = run(opencode::find_latest(program, &looks_in), Some(&now), None);
        let moved_first = after_lists();
        let (status, stdout, stderr) = run(argv, Some(&now), None);
        let Some((id, after)) = finds else {
            let says = "ap: agent notes has no session in /now \"1\" to resume\n";
            assert_eq!((status, &stderr[..], &found[..]), (Some(125), says, ""));
            continue;
        };
        assert_eq!(found, format!("ses_{id}\n"));
        let started = format!("--session\nses_{id}\n--standalone\n");
        assert_eq!((status, stdout, &stderr[..]), (Some(0), started, ""));
        assert_eq!([moved_first, after_lists()], [after.clone(), after]);
    }

    // An interactive resume with a prompt writes the session ID only after
    // `session.list` succeeds, and enables the server plugin in `CONFIG`. Real
    // OpenCode proves what follows from that in T2.
    let session_file = root.join("session");
    let with_file = || {
        start(
            program,
            Taking::Interactive,
            model,
            None,
            Mode::Full,
            Some(session_file.to_str().unwrap()),
        )
    };
    let (status, _, _) = run(with_file(), Some(r#"{"data":[]}"#), None);
    assert_eq!(status, Some(125));
    assert!(!session_file.exists());

    let (status, stdout, stderr) = run(with_file(), Some(r#"{"data":[{"id":"ses_late"}]}"#), None);
    assert_eq!(
        (status, stdout.as_str(), stderr.as_str()),
        (Some(0), "--session\nses_late\n--standalone\n", "")
    );
    assert_eq!(fs::read_to_string(&session_file).unwrap(), "ses_late\n");

    // A new session gets its agent as OpenCode creates it, and nothing after.
    let created = r#"{"data":{"id":"ses_new","agent":"plan","title":"\"id\":\"ses_0\""}}"#;
    let create = |list| {
        let argv = [program, "--standalone"].map(str::to_owned).to_vec();
        let mut argv = opencode::create(argv, Mode::Read);
        let file = argv.iter_mut().find(|one| *one == opencode::PROMPT_SESSION);
        *file.unwrap() = session_file.to_str().unwrap().to_owned();
        let ran = run(argv, list, None);
        let asked = fs::read_to_string(root.join("asked")).unwrap();
        assert_eq!(
            asked,
            "api\n--standalone\nsession.create\n--data\n{\"agent\":\"plan\"}\n"
        );
        ran
    };
    let started = "--session\nses_new\n--standalone\n".to_owned();
    assert_eq!(create(Some(created)), (Some(0), started, String::new()));
    assert_eq!(fs::read_to_string(&session_file).unwrap(), "ses_new\n");
    for (list, status, says) in [
        (
            Some("a new kind of answer"),
            125,
            "ap: can't read OpenCode's new session\n",
        ),
        (None, 7, "opencode: broken\n"),
    ] {
        let expected = (Some(status), String::new(), says.to_owned());
        assert_eq!(create(list), expected);
        assert!(!session_file.exists());
    }

    let prompt = "/greet \"hi\"\nexit";
    let plugin = String::from_utf8(opencode::session_prompt(prompt.as_bytes())).unwrap();
    let mut lines = plugin.lines();
    let given = lines
        .next()
        .unwrap()
        .strip_prefix("const given = ")
        .unwrap();
    assert_eq!(
        json::parse(given),
        Some(json::Value::String(prompt.to_owned()))
    );
    let file = lines.next().unwrap().strip_prefix("const file = ").unwrap();
    assert_eq!(
        json::parse(file),
        Some(json::Value::String(opencode::PROMPT_SESSION.to_owned()))
    );
}

// spec(Run): **Updates.** The harness version changes only through the Agentfile and the lockfile.
// spec(Guest environment under OpenCode): | `OPENCODE_DISABLE_AUTOUPDATE` | Every run of `opencode` |
// spec(Guest environment under OpenCode): | `OPENCODE_DISABLE_FREE_MODELS` | A run of `opencode` with a `MODEL` of any provider but `opencode` and `opencode-go` |
// spec(MODEL under OpenCode): With a `MODEL` of any provider but `opencode` and `opencode-go`, the adapter turns OpenCode's free models off, because an interactive OpenCode could otherwise send its first prompt to one of them, when the provider that `MODEL` names loads late.
// spec(MODEL under OpenCode): The provider is the part before the first `/`, so `openrouter/anthropic/claude-haiku-5-5` names the `openrouter` provider.
#[test]
fn opencode_sets_and_reserves_its_variables() {
    let updates = "OPENCODE_DISABLE_AUTOUPDATE";
    let free = "OPENCODE_DISABLE_FREE_MODELS";
    for (model, names) in [
        (None, &[updates][..]),
        (Some("opencode/big-pickle"), &[updates]),
        (Some("opencode-go/glm-5"), &[updates]),
        (Some("anthropic/claude-haiku-5-5"), &[updates, free]),
        (Some("opencode/anthropic/any"), &[updates]),
        (
            Some("openrouter/anthropic/claude-haiku-5-5"),
            &[updates, free],
        ),
        (Some("openrouter/opencode/any"), &[updates, free]),
    ] {
        let expected: Vec<_> = (names.iter())
            .map(|name| ((*name).to_owned(), "1".to_owned()))
            .collect();
        let line = model.map_or(String::new(), |model| format!("MODEL {model}\n"));
        let instructions = agentfile::parse(&format!("AGENT opencode\n{line}")).unwrap();
        let settings = agentfile::Settings::read(&instructions).unwrap();
        assert_eq!(
            opencode::environment(settings.provider()),
            expected,
            "{model:?}"
        );
    }
    for name in [updates, free, "OPENCODE_PTY_BIN", opencode::REPLAY_POLICIES] {
        for line in [
            format!("ENV {name} 0"),
            format!("SECRET {name} @example.com"),
        ] {
            let source = format!("AGENT opencode\nOS minimal\nNETWORK +\n{line}\n");
            let errors = agentfile::parse_for(&source, ap::adapter::reserved).unwrap_err();
            assert_eq!(errors.len(), 1, "{source:?}: {errors:?}");
            let message = &errors[0].message;
            assert!(message.contains(&format!("`{name}`")), "{message}");
        }
    }
}

// spec(SYSTEM across harnesses): | `opencode` | `~/.config/opencode/AGENTS.md` |
#[test]
fn system_goes_to_opencode_agents_md() {
    assert_eq!(
        opencode::INSTRUCTIONS,
        "/home/agent/.config/opencode/AGENTS.md"
    );
    let values = [
        b"Be careful.".to_vec(),
        b"Never push to main.\n\n".to_vec(),
        b"Ask first.\n".to_vec(),
    ];
    let files = opencode::files(&values);
    let [(path, rendered)] = &files[..] else {
        panic!("{files:?}");
    };
    assert_eq!(*path, opencode::INSTRUCTIONS);
    golden_in("opencode", "AGENTS.md", rendered);
    assert_eq!(opencode::files(&[]), []);
}

/// `config`, the adapter's file for OpenCode, with each permission rule and
/// policy on a line of its own, and each agent.
fn opencode_lines(config: Vec<u8>) -> String {
    (String::from_utf8(config).unwrap())
        .replace(" {\"action\"", "\n  {\"action\"")
        .replace("[{\"action\"", "[\n  {\"action\"")
        .replace("\"agents\": {", "\"agents\": {\n")
        .replace("]}, ", "]},\n")
}

/// The adapter's file for OpenCode, without its permission rules, and the
/// arguments each start gets, with `model` and `effort`.
fn opencode_with(model: Option<&str>, effort: Option<Effort>) -> String {
    let mut lines = format!("{model:?} {:?}\n", effort.map(Effort::name));
    for taking in [Taking::Interactive, Taking::Headless, Taking::Session] {
        let arguments = opencode::arguments(taking, model, effort, Mode::Auto);
        lines.push_str(&format!("{taking:?}: {arguments:?}\n"));
    }
    let config = opencode_lines(opencode::config(
        model,
        effort,
        Mode::Auto,
        &[],
        false,
        None,
    ));
    for line in config.lines().filter(|line| !line.starts_with("  ")) {
        lines.push_str(&format!("{line}\n"));
    }
    lines
}

// spec(MODE across harnesses): | `read` | reads and explores, and doesn't edit. In an interactive Claude Code run, approving its plan lets it start editing, and in an interactive Antigravity run, approving a command outside its sandbox lets that command edit. In an Antigravity session, `ap` refuses each tool call that Antigravity asks about, such as an edit, a command, or a read outside its workspace, which ends the turn. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so that session can still change a share there | `plan` | `read-only` sandbox, approval `never` | `default`, the sandbox, `proceed-in-sandbox`, and a deny rule `write_file(*)`. In a session, only `default` | The `plan` agent. `read`, `glob`, `grep`, and `question` are allowed, a policy denies `edit`, and every other action asks |
// spec(MODE across harnesses): | `ask` | reads, and asks before anything else. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so it can change a share there | `default` | `read-only` sandbox, approval `on-request` | `default` | The `build` agent. `read`, `glob`, `grep`, and `question` are allowed, and every other action asks |
// spec(MODE across harnesses): | `edit` | also edits files in its workspace. Claude Code asks before commands other than common file operations. Codex runs commands inside its sandbox and asks before leaving it. So does Antigravity, except in a session, where it asks before each command. OpenCode asks before every command | `acceptEdits` | `workspace-write` sandbox, approval `on-request` | `accept-edits`, the sandbox, `proceed-in-sandbox`, and an allow rule `write_file(<directory>)` for each directory of the workspace. In a session, `accept-edits`, with no sandbox | As `ask`, with `edit` allowed in the workspace |
// spec(MODE across harnesses): | `auto` | runs without routine prompts. The harness's own reviewer checks actions beyond reads and workspace edits (Claude Code) or beyond the sandbox (Codex and Antigravity). OpenCode has no reviewer and no sandbox, so it is close to `full`, and the VM is the boundary | `auto` | `workspace-write` sandbox, approval `on-request`, reviewer `auto_review` | `auto`. Where the locked version refuses it with the `AUTH` method, `edit`'s settings, with a build warning | The `build` agent, with OpenCode's own default rules, which allow every action, except that reading a `.env` file asks |
// spec(MODE across harnesses): | `full` | skips permission prompts and the harness's checks, except the few actions the harness never auto-approves. The VM is the boundary | `bypassPermissions` | `--dangerously-bypass-approvals-and-sandbox` | `--dangerously-skip-permissions` | Every action allowed, `.env` files included, and `--auto` on a headless run |
// spec(MODE under OpenCode): The OpenCode adapter adds the harness's workspace as rules in its file, in the same way as [MODE](#mode) says for the command line.
// spec(MODE under OpenCode): In a git repository, OpenCode takes the whole repository as its workspace, and not only the working directory.
// spec(MODE under OpenCode): With `read`, `ask`, and `edit`, OpenCode reads a `.env` file in its workspace without asking.
// spec(MODE under OpenCode): OpenCode doesn't ask before it changes only its own state, such as a session's title, or asks another model.
// spec(MODE under OpenCode): With `edit`, OpenCode asks before it edits its own configuration, such as an `opencode.json` or a file in `.opencode`, and before it edits `.git` or a file in it, because it runs the commands and the plugins that those name.
// spec(MODE under OpenCode): It doesn't ask before it edits another file in its workspace that its configuration names, such as a formatter's script.
// spec(MODE under OpenCode): With those modes, the adapter turns off OpenCode's own tools for creating a git worktree and for moving a session to another directory, because OpenCode can use them without asking.
// spec(MODE under OpenCode): The OpenCode adapter sets the mode in its file, `/etc/opencode/opencode.json`, which wins over a project's configuration, every time it starts OpenCode.
// spec(MODE under OpenCode): It writes the mode's permission rules at the top level and for each of OpenCode's own agents, `build`, `plan`, `general`, and `explore`, and picks the agent with `default_agent`.
// spec(MODE under OpenCode): A policy denies what no rule can allow, so with `read`, no project's rule allows an edit.
// spec(MODE under OpenCode): A project can't turn off or hide any of OpenCode's own agents `build`, `plan`, `general`, and `explore`, or change which of them are subagents.
// spec(MODE under OpenCode): One that it turned off comes back without OpenCode's own prompt and description for it.
// spec(MODE under OpenCode): In every mode, the edit tools of `plan` change nothing but its plans in `~/.opencode/plan`, `explore` has no edit tools, and neither `general` nor `explore` starts a subagent.
// spec(MODE under OpenCode): A project's own agent, which its `opencode.json` or `.opencode/agents` defines, carries permission rules of its own, and OpenCode applies them after the adapter's.
// spec(MODE under OpenCode): So a subagent that a project defines can run with a looser mode than the agent's.
// spec(MODE under OpenCode): With `read`, `ask`, and `edit`, starting a subagent asks first.
// spec(MODE under OpenCode): Under OpenCode, a command that you approve with `read`, `ask`, or `edit` runs with everything that the agent can reach, because OpenCode has no sandbox.
// spec(MODE under OpenCode): In a headless OpenCode run, the adapter passes `--auto` only with `full`.
// spec(MODE under OpenCode): With any other mode, OpenCode refuses a request that asks, tells the model so, and goes on.
#[test]
fn each_opencode_mode_is_set_in_its_file() {
    // This is the adapter's share: the rules that it writes, and the arguments
    // that it passes. Real OpenCode proves what follows from them in T2.
    assert_eq!(opencode::CONFIG, "/etc/opencode/opencode.json");
    // A `SHARE` of a directory, one of a file, and a `REPO`.
    let shared = [
        ("/home/agent/lib", true),
        ("/srv/data/list.txt", false),
        ("/home/agent/git/notes", true),
    ];
    let directories = ap::adapter::workspace(shared);
    let mut lines = String::new();
    for mode in MODES {
        lines.push_str(&format!("{}\n", mode.name()));
        for taking in [Taking::Interactive, Taking::Headless, Taking::Session] {
            let arguments = opencode::arguments(taking, None, None, mode);
            lines.push_str(&format!("{taking:?}: {arguments:?}\n"));
        }
        lines.push_str(&opencode_lines(opencode::config(
            None,
            None,
            mode,
            &directories,
            false,
            None,
        )));
    }
    golden_in("opencode", "mode.txt", lines.as_bytes());
}

// spec(MODE under OpenCode): In the path of a `SHARE` or a `REPO`, OpenCode takes a `*` or a `?` for any one character.
#[test]
fn no_opencode_rule_covers_more_than_a_shares_own_path() {
    let config = opencode::config(None, None, Mode::Edit, &["/home/agent/a*b?"], false, None);
    let config = String::from_utf8(config).unwrap();
    assert!(config.contains(r#""/home/agent/a?b?/*""#), "{config}");
    assert!(!config.contains("a*"), "{config}");
}

// spec(MODEL under OpenCode): With `MODE read`, OpenCode starts with `plan`, so `MODEL` wins for `plan` too.
#[test]
fn opencode_read_gives_plan_the_model() {
    for mode in MODES {
        let config = opencode::config(Some("anthropic/any"), None, mode, &[], false, None);
        let config = json::parse(&String::from_utf8(config).unwrap()).unwrap();
        let agents = config.get("agents").unwrap();
        for agent in ["build", "plan", "general", "explore"] {
            let model = agents.get(agent).unwrap().get("model");
            let given = agent == "build" || (agent == "plan" && mode == Mode::Read);
            assert_eq!(model.is_some(), given, "{agent} {mode:?}");
        }
    }
}

// spec(MODEL): Without `MODEL`, the harness uses its default model.
// spec(EFFORT): Without `EFFORT`, the harness uses its default effort.
// spec(MODEL under OpenCode): Under OpenCode, `<model>` names a provider and a model, as `<provider>/<model>`, such as `anthropic/claude-haiku-5-5`.
// spec(MODEL under OpenCode): `MODEL` wins over the model that a project's `opencode.json` names, at its top level or for `build`, the agent that OpenCode starts with.
// spec(MODEL under OpenCode): With a `MODEL`, a project can't turn `build` off.
// spec(Run under OpenCode): OpenCode loads a project's configuration, agents, commands, and skills from its working directory and every directory above it.
// spec(MODEL under OpenCode): Under OpenCode, with no `MODEL` and no provider signed in, the default is a free model of OpenCode's own `opencode` provider, at `opencode.ai`, which needs no sign-in.
// spec(MODEL under OpenCode): Any other agent that a project gives a model keeps it, but a headless run always starts with `MODEL`.
// spec(MODEL under OpenCode): In a headless run, a `MODEL` that OpenCode doesn't offer is OpenCode's error, at run time.
// spec(MODEL under OpenCode): An interactive OpenCode shows no error for it, and uses another model.
// spec(EFFORT under OpenCode): A variant that the model doesn't have is OpenCode's error, at run time.
// spec(EFFORT under OpenCode): An interactive OpenCode shows no error for it, and uses the model with no variant.
#[test]
fn opencode_model_passes_unchanged() {
    // This is the adapter's share: with no `MODEL` it names no model, it changes
    // no name that it doesn't know, and it names a model for no agent but
    // `build`, which each mode but `read` starts with. Real OpenCode proves
    // what follows from that in T2.
    assert_eq!(opencode::CONFIG, "/etc/opencode/opencode.json");
    let lines: String = [
        None,
        Some("anthropic/claude-haiku-5-5"),
        Some("openrouter/anthropic/claude-haiku-5-5"),
        Some("anthropic/claude-haiku-5-5#high"),
        Some("my own/-weird \"name\""),
    ]
    .into_iter()
    .map(|model| opencode_with(model, None))
    .collect();
    golden_in("opencode", "model.txt", lines.as_bytes());
}

// spec(EFFORT under OpenCode): Under OpenCode, `EFFORT` becomes the variant of the model that `MODEL` names, as `<provider>/<model>#<level>`.
#[test]
fn opencode_effort_is_the_variant_of_its_model() {
    let lines: String = (EFFORTS.into_iter())
        .map(|effort| opencode_with(Some("anthropic/claude-haiku-5-5"), Some(effort)))
        .collect();
    golden_in("opencode", "effort.txt", lines.as_bytes());
}

// spec(MODEL): `<model>` is passed to the harness unchanged, so it accepts whatever names or aliases the harness accepts.
// spec(MODEL): Without `MODEL`, the harness uses its default model.
// spec(EFFORT): Without `EFFORT`, the harness uses its default effort.
#[test]
fn antigravity_model_passes_unchanged() {
    let mut lines = String::new();
    for model in [
        None,
        Some("gemini-3.8-flash-low"),
        Some("gemini-4-neon"),
        Some("-weird name"),
    ] {
        let arguments = antigravity::arguments("1.5.30", model, None, Mode::Auto, None);
        lines.push_str(&format!("{model:?}: {arguments:?}\n"));
    }
    golden_in("antigravity", "model.txt", lines.as_bytes());
}

// spec(EFFORT): `EFFORT` works with or without `MODEL`.
#[test]
fn antigravity_effort_works_with_or_without_model() {
    let mut lines = String::new();
    for model in [None, Some("gemini-4-neon")] {
        for effort in EFFORTS {
            let (level, warning) = antigravity::effort("1.5.30", effort);
            assert_eq!(warning, None);
            let arguments = antigravity::arguments("1.5.30", model, Some(effort), Mode::Auto, None);
            lines.push_str(&format!(
                "{model:?} {}: {level} {arguments:?}\n",
                effort.name(),
            ));
        }
    }
    golden_in("antigravity", "effort.txt", lines.as_bytes());
}

// spec(MODE across harnesses): | `read` | reads and explores, and doesn't edit. In an interactive Claude Code run, approving its plan lets it start editing, and in an interactive Antigravity run, approving a command outside its sandbox lets that command edit. In an Antigravity session, `ap` refuses each tool call that Antigravity asks about, such as an edit, a command, or a read outside its workspace, which ends the turn. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so that session can still change a share there | `plan` | `read-only` sandbox, approval `never` | `default`, the sandbox, `proceed-in-sandbox`, and a deny rule `write_file(*)`. In a session, only `default` | The `plan` agent. `read`, `glob`, `grep`, and `question` are allowed, a policy denies `edit`, and every other action asks |
// spec(MODE across harnesses): | `ask` | reads, and asks before anything else. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so it can change a share there | `default` | `read-only` sandbox, approval `on-request` | `default` | The `build` agent. `read`, `glob`, `grep`, and `question` are allowed, and every other action asks |
// spec(MODE across harnesses): | `edit` | also edits files in its workspace. Claude Code asks before commands other than common file operations. Codex runs commands inside its sandbox and asks before leaving it. So does Antigravity, except in a session, where it asks before each command. OpenCode asks before every command | `acceptEdits` | `workspace-write` sandbox, approval `on-request` | `accept-edits`, the sandbox, `proceed-in-sandbox`, and an allow rule `write_file(<directory>)` for each directory of the workspace. In a session, `accept-edits`, with no sandbox | As `ask`, with `edit` allowed in the workspace |
// spec(MODE across harnesses): | `auto` | runs without routine prompts. The harness's own reviewer checks actions beyond reads and workspace edits (Claude Code) or beyond the sandbox (Codex and Antigravity). OpenCode has no reviewer and no sandbox, so it is close to `full`, and the VM is the boundary | `auto` | `workspace-write` sandbox, approval `on-request`, reviewer `auto_review` | `auto`. Where the locked version refuses it with the `AUTH` method, `edit`'s settings, with a build warning | The `build` agent, with OpenCode's own default rules, which allow every action, except that reading a `.env` file asks |
// spec(MODE across harnesses): | `full` | skips permission prompts and the harness's checks, except the few actions the harness never auto-approves. The VM is the boundary | `bypassPermissions` | `--dangerously-bypass-approvals-and-sandbox` | `--dangerously-skip-permissions` | Every action allowed, `.env` files included, and `--auto` on a headless run |
// spec(MODE across harnesses): Except under OpenCode, the adapter sets the mode on the harness's command line, with flags, Codex's `-c` overrides, or a settings file it writes, or with `session/set_mode` in an Antigravity session, every time it starts the harness, including on `--resume`, so a project's settings or an earlier session can't pick a different one.
#[test]
fn antigravity_modes_settings_and_auto_fallback_match_golden() {
    let mut lines = String::new();
    for auth in [None, Some(Auth::Login), Some(Auth::Key)] {
        for mode in MODES {
            let (effective, warning) = antigravity::mode("1.5.30", mode, auth);
            let arguments =
                antigravity::arguments("1.5.30", Some("gemini-3.8-flash-low"), None, mode, auth);
            lines.push_str(&format!(
                "{auth:?} {}: {} {arguments:?}{}\n",
                mode.name(),
                effective.name(),
                warning.map_or(String::new(), |w| format!(", warning: {w}"))
            ));
        }
    }
    golden_in("antigravity", "mode.txt", lines.as_bytes());

    let dirs = ["/home/agent/work", "/srv/extra"];
    for (name, mode, auth) in [
        ("mode-read.json", Mode::Read, None),
        ("mode-ask.json", Mode::Ask, None),
        ("mode-edit.json", Mode::Edit, None),
        ("mode-auto.json", Mode::Auto, None),
        ("mode-auto-key.json", Mode::Auto, Some(Auth::Key)),
        ("mode-full.json", Mode::Full, None),
    ] {
        let rendered = antigravity::mode_settings("1.5.30", mode, auth, "/home/agent/work", &dirs);
        golden_in("antigravity", name, &rendered);
    }

    // Resolving a symlinked working directory adds its real path to edit mode's allow list.
    let edit_settings =
        antigravity::mode_settings("1.5.30", Mode::Edit, None, "/home/agent/work", &dirs);
    let path = antigravity::MODE_SETTINGS.as_bytes();
    let added =
        ap::adapter::resolved_file(path, &edit_settings, &edit_settings, b"/home/agent/real")
            .expect("resolved path should be added in edit mode");
    let added_text = String::from_utf8(added.clone()).unwrap();
    assert!(
        added_text.contains("\"write_file(/home/agent/real)\""),
        "{added_text}"
    );
    assert_eq!(
        ap::adapter::resolved_file(path, &edit_settings, &added, b"/home/agent/real"),
        None
    );
    let read_settings =
        antigravity::mode_settings("1.5.30", Mode::Read, None, "/home/agent/work", &dirs);
    assert_eq!(
        ap::adapter::resolved_file(path, &read_settings, &read_settings, b"/home/agent/real"),
        None
    );
}

// spec(MODE): The harness's workspace is the working directory plus every `SHARE` and `REPO`.
// spec(MODE): The adapter adds those on the harness's command line, with `--add-dir` or a configuration override.
#[test]
fn antigravity_workspace_adds_shares_and_repos_with_add_dir() {
    let shares = [
        ("/home/agent/project", true),
        ("/srv/data/file.txt", false),
        ("/home/agent/note.txt", false),
        ("/home/agent/git/repo", true),
    ];
    let directories = ap::adapter::workspace(shares);
    let arguments = antigravity::workspace(&directories);
    let text = format!("directories: {directories:?}\narguments: {arguments:?}\n");
    golden_in("antigravity", "workspace.txt", text.as_bytes());
}

// spec(EFFORT under Antigravity): Under Antigravity, some model names end in a hyphen and a level, in any case, such as `gemini-3.8-flash-medium`.
#[test]
fn antigravity_reads_the_level_a_model_name_ends_in() {
    for effort in EFFORTS {
        for named in EFFORTS {
            let other = (named != effort).then(|| named.name());
            let model = format!("gemini-4-neon-{}", named.name());
            // Antigravity reads the name in any case.
            for model in [model.to_uppercase(), model] {
                let found = antigravity::other_level(&model, effort);
                assert_eq!(found, other, "{model} {effort:?}");
            }
        }
        for model in [
            "gemini-4-neon",
            "gemini-medium-4",
            "gemini-4-supermax",
            "gemini-4-neon-medium-",
            "medium",
        ] {
            assert_eq!(antigravity::other_level(model, effort), None, "{model}");
        }
    }
}

// spec(EFFORT under Antigravity): When the two levels are the same, every run and session uses that level, if the model has it.
#[test]
fn an_antigravity_run_gets_the_level_that_the_model_name_ends_in_too() {
    // Real Antigravity asks the model at that level in T2. This checks the
    // adapter's part for a run, and the session's golden file checks it for a
    // session.
    let (model, effort) = ("gemini-3.8-flash-medium", Effort::Medium);
    let arguments = antigravity::arguments("1.5.30", Some(model), Some(effort), Mode::Full, None);
    assert_eq!(arguments[..4], ["--model", model, "--effort", "medium"]);
}

// spec(MODE under Antigravity): In a headless Antigravity run, a tool call that needs approval is denied, and the run exits 0 with no answer.
// spec(MODE under Antigravity): Antigravity's `read`, `edit`, and `auto` modes rely on Antigravity's own sandbox, so the guest kernel has to support that sandbox.
// spec(Run under Antigravity): Under Antigravity, a project's `.agents/hooks.json` hooks and its `.agents/mcp_config.json` MCP servers run without a trust question.
#[test]
fn antigravity_adapter_leaves_headless_approvals_sandbox_and_project_hooks_to_agy() {
    // Real Antigravity proves each runtime behavior in T2. This checks the
    // adapter's part: non-full modes keep approvals and sandbox settings
    // instead of skipping permissions, and neither settings file disables
    // project hooks or project MCP servers.
    let dirs = ["/home/agent/work"];
    for auth in [None, Some(Auth::Login), Some(Auth::Key)] {
        for mode in [Mode::Read, Mode::Ask, Mode::Edit, Mode::Auto] {
            let args = antigravity::arguments("1.5.30", None, None, mode, auth);
            assert!(
                !args
                    .iter()
                    .any(|arg| arg == "--dangerously-skip-permissions"),
                "{auth:?} {mode:?}: {args:?}"
            );
            let settings = String::from_utf8(antigravity::mode_settings(
                "1.5.30",
                mode,
                auth,
                "/home/agent/work",
                &dirs,
            ))
            .unwrap();
            assert!(
                settings.contains("\"toolPermission\": \"request-review\"")
                    || settings.contains("\"toolPermission\": \"proceed-in-sandbox\""),
                "{auth:?} {mode:?}: {settings}"
            );
            assert!(
                !settings.contains("hooks") && !settings.contains("mcp"),
                "{auth:?} {mode:?}: {settings}"
            );
            let uses_explicit_sandbox = matches!(mode, Mode::Read | Mode::Edit)
                || (mode == Mode::Auto && auth == Some(Auth::Key));
            if uses_explicit_sandbox {
                assert!(
                    args.iter().any(|arg| arg == "--sandbox"),
                    "{auth:?} {mode:?}: {args:?}"
                );
                assert!(
                    settings.contains("\"enableTerminalSandbox\": true"),
                    "{auth:?} {mode:?}: {settings}"
                );
            } else if mode == Mode::Auto {
                assert!(
                    args.windows(2).any(|pair| pair == ["--mode", "auto"]),
                    "{auth:?} {mode:?}: {args:?}"
                );
            }
        }
    }

    let user_settings =
        String::from_utf8(antigravity::settings("/home/agent/work", false)).unwrap();
    assert!(
        !user_settings.contains("hooks") && !user_settings.contains("mcp"),
        "{user_settings}"
    );
}

// spec(ap acp under Antigravity): For Antigravity, `ap acp` runs `agy acp`, which speaks ACP itself.
// spec(MODE across harnesses): | `read` | reads and explores, and doesn't edit. In an interactive Claude Code run, approving its plan lets it start editing, and in an interactive Antigravity run, approving a command outside its sandbox lets that command edit. In an Antigravity session, `ap` refuses each tool call that Antigravity asks about, such as an edit, a command, or a read outside its workspace, which ends the turn. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so that session can still change a share there | `plan` | `read-only` sandbox, approval `never` | `default`, the sandbox, `proceed-in-sandbox`, and a deny rule `write_file(*)`. In a session, only `default` | The `plan` agent. `read`, `glob`, `grep`, and `question` are allowed, a policy denies `edit`, and every other action asks |
// spec(MODE across harnesses): | `ask` | reads, and asks before anything else. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so it can change a share there | `default` | `read-only` sandbox, approval `on-request` | `default` | The `build` agent. `read`, `glob`, `grep`, and `question` are allowed, and every other action asks |
// spec(MODE across harnesses): | `edit` | also edits files in its workspace. Claude Code asks before commands other than common file operations. Codex runs commands inside its sandbox and asks before leaving it. So does Antigravity, except in a session, where it asks before each command. OpenCode asks before every command | `acceptEdits` | `workspace-write` sandbox, approval `on-request` | `accept-edits`, the sandbox, `proceed-in-sandbox`, and an allow rule `write_file(<directory>)` for each directory of the workspace. In a session, `accept-edits`, with no sandbox | As `ask`, with `edit` allowed in the workspace |
// spec(MODE across harnesses): | `auto` | runs without routine prompts. The harness's own reviewer checks actions beyond reads and workspace edits (Claude Code) or beyond the sandbox (Codex and Antigravity). OpenCode has no reviewer and no sandbox, so it is close to `full`, and the VM is the boundary | `auto` | `workspace-write` sandbox, approval `on-request`, reviewer `auto_review` | `auto`. Where the locked version refuses it with the `AUTH` method, `edit`'s settings, with a build warning | The `build` agent, with OpenCode's own default rules, which allow every action, except that reading a `.env` file asks |
// spec(MODE across harnesses): | `full` | skips permission prompts and the harness's checks, except the few actions the harness never auto-approves. The VM is the boundary | `bypassPermissions` | `--dangerously-bypass-approvals-and-sandbox` | `--dangerously-skip-permissions` | Every action allowed, `.env` files included, and `--auto` on a headless run |
// spec(MODE across harnesses): Except under OpenCode, the adapter sets the mode on the harness's command line, with flags, Codex's `-c` overrides, or a settings file it writes, or with `session/set_mode` in an Antigravity session, every time it starts the harness, including on `--resume`, so a project's settings or an earlier session can't pick a different one.
#[test]
fn antigravity_session_start_and_driver_match_golden() {
    let dirs = ["/home/agent/work", "/srv/extra"];
    let mut lines = String::new();
    for auth in [None, Some(Auth::Login), Some(Auth::Key)] {
        for mode in MODES {
            let args = antigravity::session_arguments("1.5.30", mode, auth, &dirs);
            let config = antigravity::session_driver(
                "1.5.30",
                Some("gemini-3.8-flash"),
                Some(Effort::Low),
                mode,
                auth,
            );
            lines.push_str(&format!(
                "{auth:?} {}: argv={args:?} driver={config:?}\n",
                mode.name(),
            ));
        }
    }
    golden_in("antigravity", "session.txt", lines.as_bytes());
}

/// Formats driver outputs as one line per event for session golden transcripts.
fn format_driver_outs(outs: &[guest::session::Out]) -> Vec<String> {
    use guest::session::Out;
    outs.iter()
        .map(|out| match out {
            Out::Harness(line) => {
                format!("harness: {}", String::from_utf8_lossy(line).trim_end())
            }
            Out::Host(line) => format!("host: {}", String::from_utf8_lossy(line)),
            Out::Model(model) => format!("model: {model}"),
            Out::Failed(why) => format!("failed: {why}"),
            Out::End => "end".to_owned(),
            Out::Await(servers) => format!("await: {} {}", servers.config, servers.started),
        })
        .collect()
}

// spec(AGENT across harnesses): | `antigravity` | As a harness that speaks ACP itself, through `agy acp` |
// spec(Questions under Antigravity): In a session of an `antigravity` agent under `MODE read`, `ap` answers each request by the harness with `reject_once` itself, and none reaches the client (see [MODE](#mode)).
// spec(EFFORT under Antigravity): When the two levels are the same, every run and session uses that level, if the model has it.
#[test]
fn antigravity_session_model_report_and_read_refusal_match_golden() {
    use agentfile::{Agent, Harness, Os, Settings};
    use guest::session::{self, Out};

    // What `outs` sends, with what the end of the wait for servers sends
    // after it, when `outs` asks for one.
    let started = |session: &mut Box<dyn session::Drive>, mut outs: Vec<Out>| {
        if outs.iter().any(|out| matches!(out, Out::Await(_))) {
            outs.extend(session.servers_started());
        }
        outs
    };

    let mut transcript = String::new();

    // 1. AUTH key with level-suffixed MODEL + the same EFFORT, which is set last, + MODE auto
    // (falls back to edit).
    let settings = Settings {
        agent: Agent {
            harness: Harness::Antigravity,
            version: "1.5.30".to_owned(),
        },
        os: Os::Minimal,
        model: Some("gemini-3.8-flash-medium".to_owned()),
        effort: Some(Effort::Medium),
        mode: Mode::Auto,
        compression: agentfile::Compression::default(),
    };
    let driver = ap::adapter::driver(&settings, "1.5.30", Some(Auth::Key));
    let (mut session, first) = session::start(driver, "/home/agent/work");
    transcript.push_str("=== configured model and effort ===\n");
    for line in format_driver_outs(&first) {
        transcript.push_str(&format!("{line}\n"));
    }
    let steps: &[&[u8]] = &[
        br#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"authMethods":[{"id":"oauth-personal","name":"Continue with Google"},{"id":"gemini-api-key","name":"Gemini API key"}]}}"#,
        br#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
        br#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"conv-1","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"},{"id":"accept-edits","name":"Accept edits"}]},"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-3.1-pro","options":[{"value":"gemini-3.1-pro","name":"Gemini 3.1 Pro"},{"value":"gemini-3.8-flash","name":"Gemini 3.8 Flash"}]},{"id":"thought_level","name":"Thinking Level","category":"thought_level","type":"select","currentValue":"low","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}]}}"#,
        br#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
        br#"{"jsonrpc":"2.0","id":4,"result":{"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-3.8-flash","options":[{"value":"gemini-3.8-flash","name":"Gemini 3.8 Flash"}]},{"id":"thought_level","name":"Thinking Level","category":"thought_level","type":"select","currentValue":"medium","options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}]}}"#,
        br#"{"jsonrpc":"2.0","id":5,"result":{"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-3.8-flash","options":[{"value":"gemini-3.8-flash","name":"Gemini 3.8 Flash"}]},{"id":"thought_level","name":"Thinking Level","category":"thought_level","type":"select","currentValue":"medium","options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}]}}"#,
    ];
    let mut reported = None;
    for reply in steps {
        let mut line = reply.to_vec();
        line.push(b'\n');
        let outs = session.harness_output(&line);
        let outs = started(&mut session, outs);
        for out in &outs {
            if let Out::Model(model) = out {
                reported = Some(model.clone());
            }
        }
        for line in format_driver_outs(&outs) {
            transcript.push_str(&format!("{line}\n"));
        }
    }
    assert_eq!(reported.as_deref(), Some("gemini-3.8-flash"));

    // 2. MODE read: permission request is answered with reject_once inside the
    // driver and never reaches the host.
    let read_settings = Settings {
        agent: Agent {
            harness: Harness::Antigravity,
            version: "1.5.30".to_owned(),
        },
        os: Os::Minimal,
        model: None,
        effort: None,
        mode: Mode::Read,
        compression: agentfile::Compression::default(),
    };
    let read_driver = ap::adapter::driver(&read_settings, "1.5.30", Some(Auth::Key));
    let (mut read_session, _) = session::start(read_driver, "/home/agent/work");
    let read_setup: &[&[u8]] = &[
        br#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"authMethods":[{"id":"gemini-api-key","name":"Gemini API key"}]}}"#,
        br#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
        br#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"conv-2","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"}]},"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gemini-3.1-pro","options":[{"value":"gemini-3.1-pro","name":"Gemini 3.1 Pro"}]}]}}"#,
        br#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
    ];
    transcript.push_str("=== read mode refusal ===\n");
    for reply in read_setup {
        let mut line = reply.to_vec();
        line.push(b'\n');
        let outs = read_session.harness_output(&line);
        for line in format_driver_outs(&started(&mut read_session, outs)) {
            if line.starts_with("model:") {
                transcript.push_str(&format!("{line}\n"));
            }
        }
    }
    let ask = br#"{"jsonrpc":"2.0","id":"1","method":"session/request_permission","params":{"sessionId":"conv-2","toolCall":{"toolCallId":"call-1","title":"echo ok","kind":"execute","status":"pending"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"},{"optionId":"deny","name":"Deny","kind":"reject_once"}]}}"#;
    let mut ask_line = ask.to_vec();
    ask_line.push(b'\n');
    let outs = read_session.harness_output(&ask_line);
    assert!(
        outs.iter().all(|out| !matches!(out, Out::Host(_))),
        "MODE read must not forward permission requests to host: {outs:?}"
    );
    for line in format_driver_outs(&outs) {
        transcript.push_str(&format!("{line}\n"));
    }

    golden_in("antigravity", "model-report.txt", transcript.as_bytes());
}

// spec(ap acp under OpenCode): For OpenCode, `ap acp` runs `opencode acp`, which speaks ACP itself, and starts a private OpenCode server for the session.
// spec(Run under OpenCode): A session starts `opencode acp` (see [ap acp under OpenCode](#ap-acp-under-opencode)).
// spec(MODE under OpenCode): In a session, OpenCode takes its mode from the adapter's file, and never from its own session modes.
#[test]
fn opencode_session_start_and_driver_match_golden() {
    use agentfile::{Agent, Harness, Os, Settings};
    use guest::protocol::Driver;

    let mut lines = String::new();
    for model in [
        None,
        Some("opencode/big-pickle"),
        Some("anthropic/claude-haiku-5-5"),
    ] {
        for mode in MODES {
            let settings = Settings {
                agent: Agent {
                    harness: Harness::OpenCode,
                    version: "2.5.1".to_owned(),
                },
                os: Os::Minimal,
                model: model.map(str::to_owned),
                effort: Some(Effort::Low),
                mode,
                compression: agentfile::Compression::default(),
            };
            let args = opencode::arguments(Taking::Session, model, Some(Effort::Low), mode);
            let Driver::PassThrough(config) = ap::adapter::driver(&settings, "2.5.1", None) else {
                panic!("expected PassThrough driver for OpenCode");
            };
            assert_eq!(args, ["acp"]);
            assert_eq!(config.mode, None);
            assert!(config.config_options.is_empty());
            lines.push_str(&format!(
                "{model:?} {}: argv={args:?} driver={config:?}\n",
                mode.name(),
            ));
        }
    }
    golden_in("opencode", "session.txt", lines.as_bytes());
}

// spec(AGENT across harnesses): | `opencode` | As a harness that speaks ACP itself, through `opencode acp` |
// spec(Sessions under OpenCode): OpenCode answers a prompt whose provider refuses the credentials with ACP's `auth_required` error, and goes on, so the OpenCode adapter ends the run then.
// spec(Sessions under OpenCode): When no provider has credentials and OpenCode's free models are off, `opencode acp` refuses `session/new` with `CatalogNotReady` (`Internal error: No models are available`); the OpenCode adapter treats any `CatalogNotReady` on `session/new` when free models are off as `auth_required` so the session still reports that the agent isn't signed in.
#[test]
fn opencode_session_model_report_and_signed_out_match_golden() {
    use agentfile::{Agent, Harness, Os, Settings};
    use guest::session::{self, Out};

    let mut transcript = String::new();
    let settings = Settings {
        agent: Agent {
            harness: Harness::OpenCode,
            version: "2.5.1".to_owned(),
        },
        os: Os::Minimal,
        model: Some("anthropic/claude-haiku-5-5".to_owned()),
        effort: Some(Effort::Low),
        mode: Mode::Read,
        compression: agentfile::Compression::default(),
    };

    // 1. Session start: model, effort, and mode come from `/etc/opencode/opencode.json`,
    // so the driver sends no `session/set_mode` or `session/set_config_option` and
    // reports the `model` option's current value before any prompt.
    let driver = ap::adapter::driver(&settings, "2.5.1", None);
    let (mut session, first) = session::start(driver, "/home/agent/work");
    transcript.push_str("=== session start and model report ===\n");
    for line in format_driver_outs(&first) {
        transcript.push_str(&format!("{line}\n"));
    }
    let init = br#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"authMethods":[{"id":"opencode-login","name":"Login with opencode","description":"Run `opencode auth login` in the terminal"}]}}"#;
    let new_session = br#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses_1","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"anthropic/claude-haiku-5-5-20260501","options":[{"value":"anthropic/claude-haiku-5-5-20260501","name":"Anthropic / Claude Haiku 5.5"}]},{"id":"effort","name":"Effort","category":"thought_level","type":"select","currentValue":"default","options":[{"value":"low","name":"Low"},{"value":"default","name":"Default"}]},{"id":"mode","name":"Session Mode","category":"mode","type":"select","currentValue":"plan","options":[{"value":"plan","name":"Plan"},{"value":"build","name":"Build"}]}]}}"#;
    let mut reported = None;
    for reply in [&init[..], &new_session[..]] {
        let mut line = reply.to_vec();
        line.push(b'\n');
        let outs = session.harness_output(&line);
        for out in &outs {
            if let Out::Model(model) = out {
                reported = Some(model.clone());
            }
        }
        for line in format_driver_outs(&outs) {
            transcript.push_str(&format!("{line}\n"));
        }
    }
    assert_eq!(
        reported.as_deref(),
        Some("anthropic/claude-haiku-5-5-20260501")
    );

    // 2. Prompt in open session refused with `auth_required` passes straight
    // through to the host.
    transcript.push_str("=== prompt auth_required ===\n");
    let prompt = br#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"run","prompt":[{"type":"text","text":"Say hi."}]}}"#;
    for line in format_driver_outs(&session.host_message(prompt)) {
        transcript.push_str(&format!("{line}\n"));
    }
    let refused = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32000,\"message\":\"Authentication required: provider authentication required\",\"data\":{}}}\n";
    for line in format_driver_outs(&session.harness_output(refused)) {
        transcript.push_str(&format!("{line}\n"));
    }

    // 3. `session/new` refused with `CatalogNotReady` when free models are off
    // and no provider has credentials reports `AUTH_REQUIRED` to the prompt.
    transcript.push_str("=== catalog not ready ===\n");
    let driver = ap::adapter::driver(&settings, "2.5.1", None);
    let (mut session, _) = session::start(driver, "/home/agent/work");
    let mut init_line = init.to_vec();
    init_line.push(b'\n');
    let _ = session.harness_output(&init_line);
    let catalog_err = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32603,\"message\":\"Internal error: No models are available\",\"data\":{\"errorName\":\"CatalogNotReady\"}}}\n";
    assert_eq!(session.harness_output(catalog_err), []);
    for line in format_driver_outs(&session.host_message(prompt)) {
        transcript.push_str(&format!("{line}\n"));
    }

    golden_in("opencode", "model-report.txt", transcript.as_bytes());
}

// spec(MCP): `${VAR}` references in server configuration resolve against the guest environment, which includes `ENV` values and `SECRET` placeholders.
// spec(MCP under Antigravity): Because Antigravity reads that file in every run and expands no `${VAR}` there, the adapter expands `${VAR}` and `${VAR:-default}` against the guest environment and places the file at every run's start, over any persisted home, for interactive, headless, and session runs, and passes no servers in `session/new`.
// spec(MCP under Antigravity): Under `AGENT antigravity`, a `${VAR}` whose variable isn't set expands to nothing, `${VAR:-default}` expands to the default when the variable isn't set or is empty, any other `${` stays as written, and what a variable expands to isn't expanded again.
// spec(Agents calling agents under Antigravity): Under `antigravity`, the adapter adds no allow rule for `ap`'s own MCP server in any mode, so its tools ask in `read`, `ask`, and `edit` (and are refused in headless runs and `read` sessions), stay under Antigravity's reviewer in `auto` (or ask, as in `edit`, when `auto` falls back), and run without asking in `full`.
// spec(PLUGIN under Antigravity): In the `mcp_config.json` of each plugin from `PLUGIN`, Antigravity expands only `${PLUGIN_ROOT}` and `${PLUGIN_DATA}`, so the adapter leaves those two as written, and expands any other `${VAR}` and `${VAR:-default}` at every run's start, as [MCP under Antigravity](#mcp-under-antigravity) says.
// spec(MCP under Antigravity): There, a variable whose value isn't UTF-8 counts as one that isn't set.
#[test]
fn antigravity_mcp_expands_variables_keeps_cwd_and_persisted_home_manages_mcp_config() {
    use extensions::mcp::{Server, Transport};
    let text = |pairs: &[(&str, &str)]| {
        (pairs.iter())
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    };
    let servers = vec![
        Server {
            name: "notes".to_owned(),
            by_name: Default::default(),
            transport: Transport::Stdio {
                command: "${BIN_DIR}/server.sh".to_owned(),
                args: vec![
                    "--root".to_owned(),
                    "${NOTES_ROOT}".to_owned(),
                    "--mode".to_owned(),
                    "${MODE_OPT:-strict}".to_owned(),
                    "--empty".to_owned(),
                    "${EMPTY_OPT:-fallback}".to_owned(),
                    "--unset".to_owned(),
                    "${MISSING}".to_owned(),
                    "--raw".to_owned(),
                    "${RAW}".to_owned(),
                    "${RAW:-fallback}".to_owned(),
                    "--literal".to_owned(),
                    "${not-a-var}".to_owned(),
                    "${NOTES_ROOT:+x}".to_owned(),
                ],
                env: text(&[("TOKEN", "${NOTES_TOKEN}"), ("CHAIN", "${CONTAINS_VAR}")]),
                cwd: Some("${WORK_DIR}/sub".to_owned()),
            },
        },
        Server {
            name: "docs".to_owned(),
            by_name: Default::default(),
            transport: Transport::Http {
                url: "https://${DOCS_HOST}/mcp".to_owned(),
                headers: text(&[("Authorization", "Bearer ${DOCS_TOKEN}")]),
            },
        },
    ];
    let rendered = ap::adapter::extension_files(
        agentfile::Harness::Antigravity,
        (agentfile::Os::Minimal, true),
        Some(&servers),
        &[],
    );
    assert_eq!(rendered.len(), 1);
    assert_eq!(rendered[0].0, antigravity::MCP_CONFIG);

    let env: Vec<(Vec<u8>, Vec<u8>)> = [
        ("BIN_DIR", "/usr/local/lib/ap/mcp/1"),
        ("NOTES_ROOT", "/home/agent/notes"),
        ("EMPTY_OPT", ""),
        ("NOTES_TOKEN", "placeholder-hex-0123"),
        ("CONTAINS_VAR", "${NOTES_TOKEN}"),
        ("WORK_DIR", "/home/agent/work"),
        ("DOCS_HOST", "mcp.example.com"),
        ("DOCS_TOKEN", "placeholder-docs-4567"),
    ]
    .into_iter()
    .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
    .chain([(b"RAW".to_vec(), b"r\xff".to_vec())])
    .collect();

    let expanded =
        antigravity::expand_mcp(&rendered[0].1, &env, &[]).expect("variables should expand");
    let parsed = extensions::json::parse(std::str::from_utf8(&expanded).unwrap()).unwrap();
    let mcp = parsed.get("mcpServers").unwrap();

    let notes = mcp.get("notes").unwrap();
    assert_eq!(
        notes
            .get("command")
            .and_then(extensions::json::Value::as_str),
        Some("/usr/local/lib/ap/mcp/1/server.sh")
    );
    assert_eq!(
        notes.get("cwd").and_then(extensions::json::Value::as_str),
        Some("/home/agent/work/sub")
    );
    let args: Vec<&str> = notes
        .get("args")
        .and_then(extensions::json::Value::as_array)
        .unwrap()
        .iter()
        .filter_map(extensions::json::Value::as_str)
        .collect();
    assert_eq!(
        args,
        [
            "--root",
            "/home/agent/notes",
            "--mode",
            "strict",
            "--empty",
            "fallback",
            "--unset",
            "",
            "--raw",
            "",
            "fallback",
            "--literal",
            "${not-a-var}",
            "${NOTES_ROOT:+x}",
        ]
    );
    let notes_env = notes.get("env").unwrap();
    assert_eq!(
        notes_env
            .get("TOKEN")
            .and_then(extensions::json::Value::as_str),
        Some("placeholder-hex-0123")
    );
    // Single-pass expansion: a variable value containing `${...}` isn't re-expanded.
    assert_eq!(
        notes_env
            .get("CHAIN")
            .and_then(extensions::json::Value::as_str),
        Some("${NOTES_TOKEN}")
    );

    let docs = mcp.get("docs").unwrap();
    assert_eq!(
        docs.get("serverUrl")
            .and_then(extensions::json::Value::as_str),
        Some("https://mcp.example.com/mcp")
    );
    assert_eq!(
        docs.get("headers")
            .and_then(|h| h.get("Authorization"))
            .and_then(extensions::json::Value::as_str),
        Some("Bearer placeholder-docs-4567")
    );

    // `ap`'s own server keeps its `serverUrl` and `timeoutSeconds`.
    let ap_server = mcp.get("ap").unwrap();
    assert_eq!(
        ap_server
            .get("serverUrl")
            .and_then(extensions::json::Value::as_str),
        Some("http://127.0.0.1:999/mcp")
    );
    assert_eq!(
        ap_server.get("timeoutSeconds"),
        Some(&extensions::json::Value::Number("86400".to_owned()))
    );

    // Expanding a file with no variable references or malformed JSON returns None.
    assert_eq!(
        antigravity::expand_mcp(&antigravity::mcp(&[]), &env, &[]),
        None
    );
    assert_eq!(antigravity::expand_mcp(b"not json", &env, &[]), None);

    // In a plugin's file, the references Antigravity expands stay, whatever
    // the guest sets, and a server's URL may be its `url`.
    let left = ap::adapter::plugin::AGENT_PLUGINS_VARIABLES;
    let plugin = br#"{"mcpServers": {"a": {"command": "${BIN_DIR}/a", "args": ["${PLUGIN_ROOT}/b", "${DOCS_HOST}"],
        "env": {"D": "${PLUGIN_DATA}/${DOCS_HOST}"}}, "b": {"url": "https://${DOCS_HOST}/mcp"}}}"#;
    let env = [&env[..], &[(b"PLUGIN_DATA".to_vec(), b"/guest".to_vec())]].concat();
    let expanded = antigravity::expand_mcp(plugin, &env, &left).expect("variables should expand");
    let expanded = extensions::json::parse(std::str::from_utf8(&expanded).unwrap()).unwrap();
    assert_eq!(
        extensions::json::text(&expanded, extensions::json::Layout::Compact),
        "{\"mcpServers\":{\"a\":{\"command\":\"/usr/local/lib/ap/mcp/1/a\",\
         \"args\":[\"${PLUGIN_ROOT}/b\",\"mcp.example.com\"],\
         \"env\":{\"D\":\"${PLUGIN_DATA}/mcp.example.com\"}},\
         \"b\":{\"url\":\"https://mcp.example.com/mcp\"}}}"
    );
    // With no other reference, nothing changes.
    let plugin = br#"{"mcpServers": {"a": {"command": "a", "args": ["${PLUGIN_ROOT}"]}}}"#;
    assert_eq!(antigravity::expand_mcp(plugin, &env, &left), None);

    // `PERSIST home` keeps `mcp_config.json` from the image so rebuilds reach it.
    let (kept_home, _) =
        ap::adapter::persisted(agentfile::Harness::Antigravity, false, false, true);
    assert!(
        kept_home
            .iter()
            .any(|k| k.from_image.contains(&".gemini/config/mcp_config.json")),
        "{kept_home:?}"
    );

    // No mode adds a permission allow rule for `ap`'s own MCP server.
    for mode in MODES {
        let settings = antigravity::mode_settings("1.5.30", mode, None, "/home/agent/work", &[]);
        let text = String::from_utf8(settings).unwrap();
        assert!(!text.contains("call_mcp_tool"), "{mode:?}: {text}");
        assert!(!text.contains("list_agents"), "{mode:?}: {text}");
    }
}

#[test]
fn each_adapter_reports_its_system_limit_loading_and_accepted_components() {
    use adapter::{ContextPart, Loading, SystemLimit};
    use agentfile::Harness;

    // `SYSTEM` read limits, including OpenCode's version boundary at 2.4.4.
    assert_eq!(
        adapter::system_limit(Harness::Claude, None),
        SystemLimit::Bytes(claude::SYSTEM_MAX_BYTES)
    );
    assert_eq!(
        adapter::system_limit(Harness::Claude, Some("2.1.323")),
        SystemLimit::Bytes(4 * 1024 * 1024)
    );
    assert_eq!(
        adapter::system_limit(Harness::Codex, None),
        SystemLimit::None
    );
    assert_eq!(
        adapter::system_limit(Harness::Codex, Some("0.137.0")),
        SystemLimit::None
    );
    assert_eq!(
        adapter::system_limit(Harness::Codex, Some("0.171.0")),
        SystemLimit::None
    );
    assert_eq!(
        adapter::system_limit(Harness::Antigravity, None),
        SystemLimit::Bytes(antigravity::SYSTEM_MAX_BYTES)
    );
    assert_eq!(
        adapter::system_limit(Harness::Antigravity, Some("1.5.30")),
        SystemLimit::Bytes(24_000)
    );
    assert_eq!(
        adapter::system_limit(Harness::OpenCode, None),
        SystemLimit::NeedsVersion
    );
    assert_eq!(
        adapter::system_limit(Harness::OpenCode, Some("2.4.3")),
        SystemLimit::None
    );
    assert_eq!(
        adapter::system_limit(Harness::OpenCode, Some("2.4.4")),
        SystemLimit::Bytes(opencode::SYSTEM_MAX_BYTES)
    );
    assert_eq!(
        adapter::system_limit(Harness::OpenCode, Some("2.5.1")),
        SystemLimit::Bytes(512 * 1024)
    );

    // Loading behavior and accepted components for every harness and part.
    let expected = [
        (
            Harness::Claude,
            [
                Some(Loading::Start),
                Some(Loading::Start),
                Some(Loading::SummaryAtStart),
                Some(Loading::SummaryAtStart),
                Some(Loading::SummaryAtStart),
                Some(Loading::Runtime),
            ],
        ),
        (
            Harness::Codex,
            [
                Some(Loading::Start),
                Some(Loading::Start),
                Some(Loading::SummaryAtStart),
                None,
                None,
                Some(Loading::Runtime),
            ],
        ),
        (
            Harness::Antigravity,
            [
                Some(Loading::Start),
                Some(Loading::Start),
                Some(Loading::SummaryAtStart),
                None,
                Some(Loading::SummaryAtStart),
                Some(Loading::Runtime),
            ],
        ),
        (
            Harness::OpenCode,
            [
                Some(Loading::Start),
                Some(Loading::Start),
                Some(Loading::SummaryAtStart),
                Some(Loading::OnUse),
                Some(Loading::SummaryAtStart),
                Some(Loading::Runtime),
            ],
        ),
    ];
    for (harness, parts) in expected {
        for (part, want) in ContextPart::ALL.into_iter().zip(parts) {
            assert_eq!(
                adapter::loading(harness, part),
                want,
                "{harness:?} {part:?}"
            );
            assert_eq!(
                adapter::takes_part(harness, part),
                want.is_some(),
                "{harness:?} {part:?}"
            );
        }
    }
}
